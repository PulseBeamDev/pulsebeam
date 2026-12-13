use pulsebeam_core::{
    dd::evidence::{FrameStatus, Frames, SourceContext},
    fabric::ExtensionKind,
};

use crate::route::fabric::{LiveAdmissions, LiveOffer};

use super::{Dd, Packet};

/// The forwarding frontier never rewinds. The bounded ledger distinguishes
/// new late observations from same-position replays without retaining images.
#[derive(Default)]
pub(super) struct History {
    high: Option<u64>,
    seen: LiveAdmissions,
    context: SourceContext,
    frames: Frames,
}

impl History {
    pub(super) fn has_gap_before(&self, position: u64) -> bool {
        self.high
            .is_some_and(|high| position.saturating_sub(high) > 1)
    }

    /// Err means no forwarding, including evidence-only late observations.
    pub(super) fn observe(
        &mut self,
        packet: &Packet,
        export_proof: bool,
    ) -> Result<Option<Dd>, ()> {
        let position = packet.position;
        let high = self.high.map_or(position, |high| high.max(position));
        let late = self.high.is_some_and(|high| position <= high);
        // Consume the first observation, never a sink's successful handoff.
        if self.seen.offer(high, position, || true) != LiveOffer::Enqueued {
            return Err(());
        }
        let raw = packet
            .image
            .extensions()
            .find(|ext| ext.kind == ExtensionKind::DependencyDescriptor)
            .map(|ext| ext.value);
        if late {
            if let Ok(Some(qualified)) = self.context.qualify(position, raw) {
                self.frames.observe_late(position, &qualified);
            }
            return Err(());
        }
        self.high = Some(high);
        let Ok(qualified) = self.context.observe(position, raw) else {
            // Malformed metadata cannot establish or preserve context.
            let _ = self.context.observe(position, None);
            return Err(());
        };
        let Some(qualified) = qualified else {
            return Ok(None);
        };
        match self.frames.observe(position, &qualified) {
            FrameStatus::Contradictory(_) => Err(()),
            FrameStatus::Unresolved => Ok(None),
            FrameStatus::Resolved(frame) => Ok(if export_proof {
                self.frames
                    .proof(frame, qualified.structure_origin)
                    .map(|proof| Dd {
                        frame,
                        qualified,
                        proof,
                    })
            } else {
                None
            }),
        }
    }
}
