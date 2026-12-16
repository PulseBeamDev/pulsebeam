use pulsebeam_core::{
    dd::evidence::{FrameProof, FrameStatus, Frames, ProjectionEvidence, Qualified, SourceContext},
    fabric::{ExtensionKind, Profile, wan::Window},
    rtp_window::Receipts,
};

use super::{Dd, InputDomain, Packet, RefreshSignal};
use pulsebeam_runtime::time::Instant;
use std::{collections::BTreeMap, ops::Range};

pub(crate) fn observe_descriptor(
    context: &mut SourceContext,
    frames: &mut Frames,
    position: u64,
    raw: Option<&[u8]>,
) -> Result<Option<(Qualified, FrameStatus)>, ()> {
    let Ok(qualified) = context.observe(position, raw) else {
        // Malformed metadata cannot establish or preserve context.
        let _ = context.observe(position, None);
        return Err(());
    };
    Ok(qualified.map(|dd| {
        let status = frames.observe(position, &dd);
        (dd, status)
    }))
}

#[derive(Clone, Debug, Default)]
pub(crate) enum PeerProof {
    #[default]
    Unknown,
    Base(FrameProof, u64),
    Enhancement(FrameProof),
    Attachment,
    Targets(ProjectionEvidence, FrameProof),
}

impl PeerProof {
    fn classify(
        profile: Profile,
        context: &SourceContext,
        dd: &Qualified,
        number: u64,
        position: u64,
        proof: impl FnOnce() -> Option<FrameProof>,
    ) -> Self {
        if profile == Profile::H264 {
            let descriptor = &dd.descriptor;
            if descriptor.spatial_id() != 0 {
                return Self::Unknown;
            }
            if descriptor.temporal_id() == 0 {
                return proof().map_or(Self::Unknown, |frame| Self::Base(frame, position));
            }
            if descriptor.attached_structure.is_none()
                && descriptor.active_decode_targets.is_none()
                && excludes_temporal_base(context, dd)
            {
                return proof().map_or(Self::Unknown, Self::Enhancement);
            }
        } else if dd.descriptor.attached_structure.is_some() {
            return Self::Attachment;
        } else if let Some(targets) = ProjectionEvidence::new(dd, FrameStatus::Resolved(number))
            && let Some(proof) = proof()
        {
            return Self::Targets(targets, proof);
        }
        Self::Unknown
    }
}

#[derive(Default)]
struct BaseProjection {
    through: Option<u64>,
    positions: crate::rtp::fabric_egress::Compaction,
    pending: std::collections::VecDeque<FrameProof>,
}

impl BaseProjection {
    // Both protection arms must agree even if one is installed mid-run or
    // refuses an earlier packet. Never project across a gap or SSRC window.
    fn observe(&mut self, position: u64, proof: &mut PeerProof) {
        let new_window = self
            .through
            .is_none_or(|last| Window::start_for(last) != Window::start_for(position));
        if new_window {
            self.positions = Default::default();
        }
        if new_window || self.through.and_then(|last| last.checked_add(1)) != Some(position) {
            self.pending.clear();
        }
        self.through = Some(position);
        if let PeerProof::Enhancement(frame) = proof {
            if self.pending.len() == super::REORDER_PACKETS {
                self.pending.pop_front();
            }
            self.pending.push_back(frame.clone());
            return;
        }
        if let PeerProof::Base(_, output) = proof {
            let run = self
                .pending
                .iter()
                .rev()
                .take_while(|frame| !frame.is_contradicted())
                .count();
            if let Some(next) = self.positions.skip(run)
                && let Some(projected) = next.project(position)
            {
                self.positions = next;
                *output = projected;
            } else {
                *proof = PeerProof::Unknown;
            }
        }
        self.pending.clear();
    }
}

fn excludes_temporal_base(context: &SourceContext, qualified: &Qualified) -> bool {
    let descriptor = &qualified.descriptor;
    let Some(structure) = context.structure_for(qualified) else {
        return false;
    };
    if structure.spatial_layer_count() != 1 {
        return false;
    }
    use pulsebeam_core::dd::DecodeTargetIndication::NotPresent;
    // Use template membership, not the numeric target index, to identify a base target.
    (0..usize::from(structure.decode_target_count)).any(|target| {
        qualified.active_targets & (1 << target) != 0
            && descriptor.frame_dependencies.dtis.get(target) == Some(&NotPresent)
            && structure.templates.iter().any(|template| {
                template.temporal_id == 0
                    && template
                        .dtis
                        .get(target)
                        .is_some_and(|dti| *dti != NotPresent)
            })
            && structure.templates.iter().all(|template| {
                template.temporal_id == 0 || template.dtis.get(target) == Some(&NotPresent)
            })
    })
}

pub(crate) fn dd_structure(
    profile: Profile,
    qualified: &Qualified,
) -> Option<crate::rtp::monitor::StreamFacts> {
    use crate::rtp::monitor::{MAX_LADDER_TARGETS, StreamFacts};
    let descriptor = &qualified.descriptor;
    let structure = descriptor.attached_structure.as_ref()?;
    if !descriptor.start_of_frame
        || !descriptor.frame_dependencies.frame_diffs.is_empty()
        || (matches!(profile, Profile::H264 | Profile::Vp8) && structure.spatial_layer_count() != 1)
    {
        return None;
    }
    let facts = StreamFacts::from_structure(structure);
    if structure.spatial_layer_count() > 1 {
        let count = usize::from(structure.decode_target_count);
        let heights = facts.decode_target_heights?;
        if !(2..=MAX_LADDER_TARGETS).contains(&count)
            || structure
                .templates
                .iter()
                .any(|template| template.temporal_id != 0)
            || heights.get(..count)?.contains(&0)
        {
            return Some(StreamFacts {
                decode_targets: Some(1),
                decode_target_heights: Some([0; MAX_LADDER_TARGETS]),
                temporal_only: Some(false),
            });
        }
    }
    Some(facts)
}

pub(crate) fn final_spatial(
    structure: &pulsebeam_core::dd::TemplateDependencyStructure,
    target: u8,
) -> Option<u8> {
    use pulsebeam_core::dd::DecodeTargetIndication::NotPresent;
    if structure
        .templates
        .iter()
        .any(|template| template.temporal_id != 0)
    {
        return None;
    }
    structure
        .templates
        .iter()
        .filter(|template| {
            template
                .dtis
                .get(usize::from(target))
                .is_some_and(|&dti| dti != NotPresent)
        })
        .map(|template| template.spatial_id)
        .max()
}

// For spatial-only structures the source marker may be on an omitted layer.
pub(crate) fn spatial_filtered_marker(
    qualified: &Qualified,
    structure: Option<&pulsebeam_core::dd::TemplateDependencyStructure>,
    target: u8,
) -> Option<bool> {
    let spatial = final_spatial(structure?, target)?;
    let descriptor = &qualified.descriptor;
    Some(descriptor.end_of_frame && descriptor.frame_dependencies.spatial_id == spatial)
}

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
    pub(crate) structure: Option<crate::rtp::monitor::StreamFacts>,
    pub(crate) sample: DecodeTargetSample,
}

struct RepairRange {
    missing: std::ops::Range<u64>,
    frontier: u64,
    parent: Option<super::ParentWindow>,
    expires: pulsebeam_runtime::time::Instant,
}

mod playout;

#[derive(Default)]
pub(super) struct History {
    full: Input,
    padding: BTreeMap<u64, Instant>,
    protected: Option<Box<Input>>,
    playout: Option<Box<playout::Playout>>,
}

impl History {
    pub(super) fn expected(&self, packet: &Packet, initial: Option<u16>) -> Option<u64> {
        let input = match packet.domain() {
            InputDomain::Full => &self.full,
            InputDomain::Protected => self.protected.as_deref()?,
        };
        input.expected(packet, initial)
    }

    pub(super) fn record_padding(&mut self, position: u64, arrival: Instant) {
        if self
            .full
            .seen
            .highest()
            .is_some_and(|high| position <= high)
        {
            return;
        }
        let high = self
            .padding
            .last_key_value()
            .map_or(position, |(&last, _)| last.max(position));
        let floor = high.saturating_sub(u64::from(super::LOCAL_POSITIONS - 1));
        if position < floor {
            return;
        }
        self.padding.entry(position).or_insert(arrival);
        while self
            .padding
            .first_key_value()
            .is_some_and(|(&low, _)| low < floor)
        {
            self.padding.pop_first();
        }
    }

    fn covers(padding: &BTreeMap<u64, Instant>, range: Range<u64>, now: Instant) -> bool {
        let count = range.end.saturating_sub(range.start);
        count != 0
            && count < u64::from(super::LOCAL_POSITIONS)
            && padding
                .range(range)
                .take_while(|(_, arrival)| {
                    now.saturating_duration_since(**arrival) < super::MAX_AGE
                })
                .count() as u64
                == count
    }

    pub(super) fn gap_before(
        &self,
        packet: &Packet,
        initial: Option<u16>,
        now: Instant,
    ) -> Option<Range<u64>> {
        let start = self.expected(packet, initial)?;
        let range = start..packet.position;
        (!range.is_empty()
            && (packet.parent().is_some() || !Self::covers(&self.padding, range.clone(), now)))
        .then_some(range)
    }

    fn input(&mut self, domain: InputDomain) -> &mut Input {
        match domain {
            InputDomain::Full => &mut self.full,
            InputDomain::Protected => self.protected.get_or_insert_default(),
        }
    }

    pub(super) fn peer_proof(&mut self, packet: &Packet, dd: Option<&Dd>) -> PeerProof {
        self.input(packet.domain())
            .peer_proof(packet.image.header().profile, packet.position, dd)
    }

    pub(super) fn observe(
        &mut self,
        packet: &mut super::SharedPacket,
        frontier: &mut u64,
        export_proof: bool,
        origin: &super::Origin,
        now: Instant,
    ) -> Result<(u64, Option<Dd>, bool), ()> {
        // The first protected observation can open a cold repair range even
        // though no protected input existed when the reorder check ran.
        if packet.domain() == InputDomain::Protected {
            self.protected.get_or_insert_default();
        }
        let missing = self.gap_before(packet, origin.initial_sequence, now);
        if packet.parent().is_none() && !self.padding.is_empty() {
            if missing.is_none() {
                let padding = &self.padding;
                self.full
                    .context
                    .bridge_context_neutral_before(packet.position, |range| {
                        Self::covers(padding, range, now)
                    });
            }
            while self
                .padding
                .first_key_value()
                .is_some_and(|(&low, _)| low <= packet.position)
            {
                self.padding.pop_first();
            }
        }
        let (dd, fills_hole) =
            self.input(packet.domain())
                .observe(packet, frontier, export_proof, origin, missing)?;
        let projected =
            if packet.parent().is_some() && packet.image.header().profile == Profile::H264 {
                self.playout
                    .get_or_insert_default()
                    .admit(packet, dd.as_ref(), frontier, fills_hole)
                    .ok_or(())?
            } else {
                packet.position
            };
        Ok((projected, dd, fills_hole))
    }
}

/// Receipts and dependency evidence belong to a single input sequence space.
/// Multiple parents can protect the same base, but never a full-stream gap.
#[derive(Default)]
struct Input {
    seen: Receipts<64>,
    repairs: std::collections::VecDeque<RepairRange>,
    context: SourceContext,
    frames: Frames,
    pending: Measurement,
    base: BaseProjection,
}

impl Input {
    fn peer_proof(&mut self, profile: Profile, position: u64, dd: Option<&Dd>) -> PeerProof {
        let mut proof = dd.map_or(PeerProof::Unknown, |dd| {
            PeerProof::classify(
                profile,
                &self.context,
                &dd.qualified,
                dd.frame,
                position,
                || Some(dd.proof.clone()),
            )
        });
        if profile == Profile::H264 {
            self.base.observe(position, &mut proof);
        }
        proof
    }

    fn expected(&self, packet: &Packet, initial: Option<u16>) -> Option<u64> {
        self.seen
            .highest()
            .map(|high| high.saturating_add(1))
            .or_else(|| {
                // Only infer a cold hole within the reorder window. A first
                // observation far from the seed establishes its own origin.
                initial.map(u64::from).filter(|first| {
                    packet.position.saturating_sub(*first) <= super::REORDER_PACKETS as u64
                })
            })
    }

    /// Err means no forwarding, including evidence-only late observations.
    fn observe(
        &mut self,
        packet: &mut super::SharedPacket,
        frontier: &mut u64,
        export_proof: bool,
        origin: &super::Origin,
        missing: Option<Range<u64>>,
    ) -> Result<(Option<Dd>, bool), ()> {
        let position = packet.position;
        let high = self.seen.highest();
        let late = high.is_some_and(|high| position < high);
        #[cfg(feature = "sim")]
        if packet.parent().is_some()
            && packet.image.header().profile == Profile::Vp9
            && self.seen.check(position).is_ok()
        {
            crate::sim_metrics::wan_repair::dd_cursor_before_first_offer(position, high);
        }
        let raw = packet
            .image
            .extensions()
            .find(|ext| ext.kind == ExtensionKind::DependencyDescriptor)
            .map(|ext| ext.value);
        // A whole-stream repair fills the original output hole. Never let a
        // later omission, replacement or new match change that reservation.
        if late {
            let range = self.repairs.iter().find(|range| {
                range.missing.contains(&position)
                    && packet.arrival < range.expires
                    && packet.parent_window() == range.parent
            });
            if packet.parent().is_some() && range.is_none() {
                return Err(());
            }
            if !self.seen.record(position) {
                return Err(());
            }
            if let Ok(Some(qualified)) = self.context.qualify(position, raw)
                && matches!(
                    self.frames.observe_late(position, &qualified),
                    FrameStatus::Contradictory(_)
                )
            {
                return Err(());
            }
            let range = range.ok_or(())?;
            Packet::limit_parent(packet, range.expires);
            *frontier = (*frontier).min(range.frontier);
            return Ok((None, true));
        }
        if let Some(missing) = missing {
            let start = missing.start;
            let expires = match packet.parent() {
                Some(parent) if parent.window.contains(start) => packet.repair_deadline(),
                None if origin.initial_sequence.is_some() => packet.live_deadline(),
                _ => None,
            };
            if let Some(expires) = expires {
                if self.repairs.len() == super::REORDER_PACKETS {
                    self.repairs.pop_front();
                }
                self.repairs.push_back(RepairRange {
                    missing,
                    frontier: *frontier,
                    parent: packet.parent_window(),
                    expires,
                });
            }
        }
        if !self.seen.record(position) {
            return Err(());
        }
        let proof = self.descriptor(packet, raw, export_proof, origin.refresh.as_ref())?;
        Ok((proof, false))
    }

    fn descriptor(
        &mut self,
        packet: &Packet,
        raw: Option<&[u8]>,
        export_proof: bool,
        feedback: Option<&RefreshSignal>,
    ) -> Result<Option<Dd>, ()> {
        let position = packet.position;
        let observed = observe_descriptor(&mut self.context, &mut self.frames, position, raw)?;
        let (qualified, frame) = match observed {
            Some((dd, status)) => (Some(dd), status),
            None => (None, FrameStatus::Unresolved),
        };
        #[cfg(feature = "sim")]
        if packet.parent().is_some() && packet.image.header().profile == Profile::Vp9 {
            crate::sim_metrics::record_routing_counter("fabric_network_vp9_receive");
            if qualified
                .as_ref()
                .is_some_and(|dd| dd.descriptor.attached_structure.is_some())
            {
                crate::sim_metrics::record_routing_counter("fabric_network_vp9_dd_structure");
            }
        }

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
