use pulsebeam_runtime::time::Instant;

use super::target_demand::Projection;
use crate::fabric::{PeerProof, SharedPacket};
use crate::link::wan_host::WanTx;

/// Retain tentative exclusions until the next contiguous output is admitted.
/// A gap, demand change or contradicted proof still permits ordinary forwarding.
#[derive(Default)]
pub(crate) struct SendProjection {
    through: Option<u64>,
    positions: crate::rtp::fabric_egress::Compaction,
    // A demand can still refer to an earlier copy of the same template
    // while its refresh is in flight. Only translate actual attachments.
    attachments: std::collections::VecDeque<(u64, u64)>,
    pending: Vec<PendingExclusion>,
}

struct PendingExclusion {
    packet: SharedPacket,
    proof: PeerProof,
}

impl SendProjection {
    pub(crate) fn upstream(&self, request: Projection) -> Projection {
        let Projection::Targets {
            mut context,
            targets,
        } = request
        else {
            return Projection::Whole;
        };
        let Some(&(input, _)) = self
            .attachments
            .iter()
            .rev()
            .find(|&&(_, output)| context.attachment == output)
        else {
            return Projection::Whole;
        };
        context.attachment = input;
        Projection::Targets { context, targets }
    }

    pub(crate) fn project(
        &mut self,
        now: Instant,
        tx: &WanTx,
        requested: Option<Projection>,
        packet: &SharedPacket,
        proof: &PeerProof,
        mut emit: impl FnMut(&SharedPacket, u64) -> bool,
    ) -> usize {
        const MAX_PENDING: usize = 16;
        let position = packet.position;
        if !tx.accepts_live(now, packet) || self.through.is_some_and(|last| position <= last) {
            return 0;
        }
        let translated = requested.map(|request| self.upstream(request));
        let excludes = |proof: &PeerProof| {
            matches!((translated, proof),
                (Some(Projection::Targets { context, targets }), PeerProof::Targets(evidence, frame))
                    if !frame.is_contradicted() && evidence.excludes(context, targets))
        };
        let contiguous = self.through.and_then(|last| last.checked_add(1)) == Some(position);
        self.through = Some(position);
        if !contiguous
            || !self
                .pending
                .iter()
                .all(|item| item.packet.live(now) && excludes(&item.proof))
        {
            for item in self.pending.drain(..) {
                if let Some(output) = self.positions.project(item.packet.position) {
                    emit(&item.packet, output);
                }
            }
        }
        if excludes(proof)
            && position.checked_add(1).is_some_and(|next| tx.covers(next))
            && self.pending.len() < MAX_PENDING
        {
            self.pending.push(PendingExclusion {
                packet: packet.clone(),
                proof: proof.clone(),
            });
            return 0;
        }

        let skipped = self.pending.len();
        self.pending.clear();
        let Some(next) = self.positions.skip(skipped) else {
            return 0;
        };
        let Some(output) = next.project(position) else {
            return 0;
        };
        if !emit(packet, output) {
            return 0;
        }
        self.positions = next;
        if matches!(proof, PeerProof::Attachment) {
            if self.attachments.len() == pulsebeam_core::dd::evidence::CONTEXT_HISTORY {
                self.attachments.pop_front();
            }
            self.attachments.push_back((position, output));
        }
        skipped
    }
}
