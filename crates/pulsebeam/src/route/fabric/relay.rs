use pulsebeam_core::{dd::evidence::FrameProof, fabric::wan::OmissionRun};
use pulsebeam_runtime::time::Instant;

use super::target_demand::Projection;
use crate::fabric::{PeerProof, SharedPacket};
use crate::link::wan_host::WanTx;

#[derive(Default)]
pub(crate) struct BaseProjection {
    through: Option<u64>,
    omitted: std::collections::VecDeque<FrameProof>,
}

impl BaseProjection {
    pub(super) fn observe(&mut self, position: u64, proof: &PeerProof) -> Option<OmissionRun> {
        if self.through.is_some_and(|through| position <= through) {
            return None;
        }
        if self.through.and_then(|through| through.checked_add(1)) != Some(position) {
            self.omitted.clear();
        }
        self.through = Some(position);
        if let PeerProof::Enhancement(frame) = proof {
            if self.omitted.len() == usize::from(OmissionRun::MAX) {
                self.omitted.pop_front();
            }
            self.omitted.push_back(frame.clone());
            return None;
        }
        let run = self
            .omitted
            .iter()
            .rev()
            .take_while(|frame| !frame.is_contradicted())
            .count();
        self.omitted.clear();
        proof
            .is_base()
            .then_some(run)
            .and_then(|len| OmissionRun::new(u8::try_from(len).ok()?))
    }

    pub(crate) fn send(
        &mut self,
        now: Instant,
        tx: &WanTx,
        packet: &SharedPacket,
        proof: &PeerProof,
    ) {
        if !tx.accepts_live(now, packet) {
            return;
        }
        let position = packet.position;
        let omitted = self.observe(position, proof);
        if !proof.is_base() {
            return;
        }
        let image = &packet.image;
        #[cfg(feature = "sim")]
        if image.header().marker {
            crate::sim_metrics::wan_repair::select_protected_base(
                position,
                image.header().timestamp,
            );
        }
        let omitted = omitted.filter(|&run| tx.accommodates_omission(position, image, run));
        tx.send_live(now, packet, position, omitted);
    }
}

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
        let translated = requested.and_then(|request| {
            let Projection::Targets {
                mut context,
                targets,
            } = request
            else {
                return None;
            };
            let &(input, _) = self
                .attachments
                .iter()
                .rev()
                .find(|&&(_, output)| context.attachment == output)?;
            context.attachment = input;
            Some((context, targets))
        });
        let excludes = |proof: &PeerProof| {
            matches!((translated, proof),
                (Some((context, targets)), PeerProof::Targets(evidence, frame))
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
