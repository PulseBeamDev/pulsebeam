use pulsebeam_core::{
    dd::evidence::{FrameStatus, Frames, Qualified, SourceContext},
    fabric::{ExtensionKind, Profile},
    rtp_window::Receipts,
};

use super::{Dd, Packet, RefreshSignal};
use crate::route::fabric::local::{dd_structure, spatial_filtered_marker};

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecodeTargetRateContext {
    pub(crate) structure_origin: u64,
    pub(crate) active_targets: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum DecodeTargetSample {
    #[default]
    None,
    Unknown {
        through: u64,
    },
    Measured {
        context: DecodeTargetRateContext,
        through: u64,
        bytes: [u64; crate::rtp::monitor::MAX_LADDER_TARGETS],
        pictures: [u64; crate::rtp::monitor::MAX_LADDER_TARGETS],
    },
}

impl DecodeTargetSample {
    fn record(
        &mut self,
        position: u64,
        qualified: Option<&Qualified>,
        source: &SourceContext,
        profile: Profile,
        payload_bytes: usize,
    ) {
        if let Self::Unknown { through } = self {
            *through = (*through).max(position);
            return;
        }
        let Some(qualified) = qualified else {
            let through = match *self {
                Self::Measured { through, .. } => through.max(position),
                _ => position,
            };
            *self = Self::Unknown { through };
            return;
        };
        let structure = (matches!(profile, Profile::Vp9 | Profile::Av1 | Profile::Opaque)
            && qualified.descriptor.end_of_frame)
            .then(|| source.structure_for(qualified))
            .flatten();
        let payload_bytes = u64::try_from(payload_bytes).unwrap_or(u64::MAX);
        let context = DecodeTargetRateContext {
            structure_origin: qualified.structure_origin,
            active_targets: qualified.active_targets,
        };
        use crate::rtp::monitor::MAX_LADDER_TARGETS;
        let (mut bytes, mut pictures) = match *self {
            Self::Measured {
                context: previous,
                bytes,
                pictures,
                ..
            } if previous == context => (bytes, pictures),
            _ => ([0; MAX_LADDER_TARGETS], [0; MAX_LADDER_TARGETS]),
        };
        for (target, (total, pictures)) in bytes.iter_mut().zip(&mut pictures).enumerate() {
            if (qualified.active_targets & (1 << target)) != 0
                && qualified.descriptor.is_in_decode_target(target)
            {
                *total = total.saturating_add(payload_bytes);
                if let Ok(target) = u8::try_from(target)
                    && spatial_filtered_marker(qualified, structure, target) == Some(true)
                {
                    *pictures = pictures.saturating_add(1);
                }
            }
        }
        *self = Self::Measured {
            context,
            through: position,
            bytes,
            pictures,
        };
    }
}

#[derive(Default)]
pub(crate) struct Measurement {
    pub(crate) structure: Option<crate::rtp::normalize::StreamFacts>,
    pub(crate) sample: DecodeTargetSample,
}

struct RepairRange {
    missing: std::ops::Range<u64>,
    frontier: u64,
    parent: pulsebeam_link::BindingId,
    expires: pulsebeam_runtime::time::Instant,
}

/// The forwarding frontier never rewinds. The bounded ledger distinguishes
/// new late observations from same-position replays without retaining images.
#[derive(Default)]
pub(super) struct History {
    seen: Receipts<64>,
    repairs: std::collections::VecDeque<RepairRange>,
    context: SourceContext,
    frames: Frames,
    pending: Measurement,
}

impl History {
    pub(super) fn has_gap_before(&self, position: u64) -> bool {
        self.seen
            .highest()
            .is_some_and(|high| position.saturating_sub(high) > 1)
    }

    /// Err means no forwarding, including evidence-only late observations.
    pub(super) fn observe(
        &mut self,
        packet: &Packet,
        frontier: &mut u64,
        export_proof: bool,
        feedback: Option<&RefreshSignal>,
    ) -> Result<Option<Dd>, ()> {
        let position = packet.position;
        let high = self.seen.highest();
        let late = high.is_some_and(|high| position <= high);
        let raw = packet
            .image
            .extensions()
            .find(|ext| ext.kind == ExtensionKind::DependencyDescriptor)
            .map(|ext| ext.value);
        // A whole-stream repair may fill an already projected hole, never rewind
        // descriptor evidence or make a replacement eligible for old media.
        if let Some(parent) = packet.parent()
            && raw.is_none()
        {
            if late && parent.ingress.purpose == pulsebeam_link::FabricPurpose::RepairOnly {
                let range = self
                    .repairs
                    .iter()
                    .find(|range| {
                        range.missing.contains(&position)
                            && range.parent == parent.cutoff.id()
                            && parent.expires <= range.expires
                    })
                    .ok_or(())?;
                *frontier = (*frontier).min(range.frontier);
                return self.seen.record(position).then_some(None).ok_or(());
            }
            if let Some(start) = high.and_then(|high| high.checked_add(1))
                && start < position
                && parent.omitted.is_none()
                && parent.window.contains(start)
            {
                if self.repairs.len() == super::REORDER_PACKETS {
                    self.repairs.pop_front();
                }
                self.repairs.push_back(RepairRange {
                    missing: start..position,
                    frontier: *frontier,
                    parent: parent.cutoff.id(),
                    expires: parent.expires,
                });
            }
        }
        if !self.seen.record(position) {
            return Err(());
        }
        if late {
            if let Ok(Some(qualified)) = self.context.qualify(position, raw) {
                self.frames.observe_late(position, &qualified);
            }
            return Err(());
        }
        let Ok(qualified) = self.context.observe(position, raw) else {
            // Malformed metadata cannot establish or preserve context.
            let _ = self.context.observe(position, None);
            return Err(());
        };
        let frame = qualified.as_ref().map_or(FrameStatus::Unresolved, |dd| {
            self.frames.observe(position, dd)
        });
        if let Some(RefreshSignal::Endpoint(feedback)) = feedback
            && let Some(out) = &feedback.measurements
        {
            let resolved = qualified
                .as_ref()
                .filter(|_| matches!(frame, FrameStatus::Resolved(_)));
            let profile = packet.image.header().profile;
            if let Some(structure) = resolved.and_then(|dd| dd_structure(profile, dd)) {
                self.pending.structure = Some(structure);
            }
            self.pending.sample.record(
                position,
                resolved,
                &self.context,
                profile,
                packet.image.payload().len(),
            );
            // A slow owner coalesces counters, never packet images or a backlog of observations.
            match out.try_send(std::mem::take(&mut self.pending)) {
                Ok(()) => feedback.wake.wake_by_ref(),
                Err(pulsebeam_queue::TrySendError::Full(pending)) => self.pending = pending,
                Err(pulsebeam_queue::TrySendError::Closed(_)) => (),
            }
        }
        let Some(qualified) = qualified else {
            return Ok(None);
        };
        match frame {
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
