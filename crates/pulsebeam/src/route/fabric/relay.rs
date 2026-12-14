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
        tx.send_live(now, packet, omitted);
    }
}

/// One outbound window's tentative exclusions. Keep originals until the
/// carrier can take the proof, so a gap, update or oversized packet can fall
/// back to ordinary forwarding without turning an omission into false loss.
#[derive(Default)]
pub(crate) struct SendProjection {
    through: Option<u64>,
    pending: Vec<PendingExclusion>,
}

struct PendingExclusion {
    packet: SharedPacket,
    proof: PeerProof,
}

fn excludes(requested: Option<Projection>, proof: &PeerProof) -> bool {
    matches!((requested,proof),
        (Some(Projection::Targets {context,targets}), PeerProof::Targets(evidence,frame))
            if !frame.is_contradicted() && evidence.excludes(context, targets))
}

impl SendProjection {
    pub(crate) fn project(
        &mut self,
        now: Instant,
        tx: &WanTx,
        requested: Option<Projection>,
        packet: &SharedPacket,
        proof: &PeerProof,
        mut emit: impl FnMut(&SharedPacket, Option<OmissionRun>) -> bool,
    ) -> usize {
        let position = packet.position;
        if !tx.accepts_live(now, packet) {
            return 0;
        }
        let fresh = self.through.is_none_or(|previous| position > previous);
        if !fresh
            && self
                .pending
                .iter()
                .any(|pending| pending.packet.position == position)
        {
            return 0;
        }
        let continues = fresh
            && self.through.and_then(|last| last.checked_add(1)) == Some(position)
            && self
                .pending
                .iter()
                .all(|pending| pending.packet.live(now) && excludes(requested, &pending.proof));
        if !continues && fresh {
            self.flush(&mut emit);
        }
        if fresh {
            self.through = Some(position);
        }

        // An omission must be proved by a later packet in this same window.
        if fresh
            && excludes(requested, proof)
            && position.checked_add(1).is_some_and(|next| tx.covers(next))
            && self.pending.len() < usize::from(OmissionRun::MAX)
        {
            self.pending.push(PendingExclusion {
                packet: packet.clone(),
                proof: proof.clone(),
            });
            return 0;
        }
        if continues
            && let Some(run) = u8::try_from(self.pending.len())
                .ok()
                .and_then(OmissionRun::new)
            && tx.accommodates_omission(position, &packet.image, run)
            && emit(packet, Some(run))
        {
            let omitted = self.pending.len();
            self.pending.clear();
            return omitted;
        }
        if fresh {
            self.flush(&mut emit);
        }
        emit(packet, None);
        0
    }

    fn flush(&mut self, emit: &mut impl FnMut(&SharedPacket, Option<OmissionRun>) -> bool) {
        for pending in self.pending.drain(..) {
            emit(&pending.packet, None);
        }
    }
}
