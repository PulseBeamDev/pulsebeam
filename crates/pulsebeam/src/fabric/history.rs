mod transit;

use pulsebeam_core::{
    dd::{
        evidence::{FrameStatus, Frames, Qualified, SourceContext},
        publication::Structures,
    },
    fabric::{ExtensionKind, Profile},
    rtp_window::Receipts,
};

use super::{Dd, Frontier, Origin, Packet, RefreshSignal};
use pulsebeam_runtime::time::Instant;
use std::{collections::BTreeMap, ops::Range};

fn observe_descriptor(
    context: &mut SourceContext,
    assignments: &mut Structures,
    frames: &mut Frames,
    packet: &Packet,
    raw: Option<&[u8]>,
) -> Result<Option<(Qualified, FrameStatus)>, ()> {
    let position = packet.position;
    let observed = if packet.remote()
        && !(packet.image.header().profile == Profile::Opaque
            && packet.image.dependencies().is_err())
    {
        let targets = packet.image.dependencies().map_err(|_| ())?.count();
        context.observe_normalized(position, raw, targets, assignments)
    } else {
        context.observe(position, raw)
    };
    let Ok(qualified) = observed else {
        // Malformed metadata cannot establish or preserve context.
        let _ = context.observe(position, None);
        return Err(());
    };
    Ok(qualified.map(|dd| {
        let status = frames.observe(position, &dd);
        (dd, status)
    }))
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
            active_targets: qualified.active_targets.unwrap_or(0),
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
            if (qualified.active_targets.unwrap_or(0) & (1 << target)) != 0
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
    frontier: Frontier,
    expires: pulsebeam_runtime::time::Instant,
}

#[derive(Default)]
pub(super) struct History {
    input: Input,
    assignments: Structures,
    padding: BTreeMap<u64, Instant>,
}

impl History {
    pub(super) fn expected(&self, packet: &Packet, origin: &Origin) -> Option<u64> {
        self.input
            .seen
            .highest()
            .map(|high| high.saturating_add(1))
            .or_else(|| {
                // Only infer a cold hole within the reorder window. A first
                // observation far from the seed establishes its own origin.
                origin.initial_sequence.map(u64::from).filter(|first| {
                    packet.position.saturating_sub(*first) <= origin.reorder_packets() as u64
                })
            })
    }

    pub(super) fn record_padding(&mut self, position: u64, arrival: Instant) {
        if self
            .input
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
        origin: &Origin,
        now: Instant,
    ) -> Option<Range<u64>> {
        let start = self.expected(packet, origin)?;
        let range = start..packet.position;
        (!range.is_empty() && (packet.remote() || !Self::covers(&self.padding, range.clone(), now)))
            .then_some(range)
    }

    pub(super) fn observe(
        &mut self,
        packet: &mut super::SharedPacket,
        frontier: &mut Frontier,
        export_proof: bool,
        origin: &Origin,
        now: Instant,
    ) -> Result<(Option<Dd>, bool), ()> {
        let missing = self.gap_before(packet, origin, now);
        if !packet.remote() && !self.padding.is_empty() {
            if missing.is_none() {
                let padding = &self.padding;
                self.input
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
        let (dd, fills_hole) = self.input.observe(
            packet,
            frontier,
            export_proof,
            origin,
            missing,
            &mut self.assignments,
        )?;
        Ok((dd, fills_hole))
    }
}
#[derive(Default)]
struct Input {
    seen: Receipts<64>,
    repairs: std::collections::VecDeque<RepairRange>,
    context: SourceContext,
    frames: Frames,
    pending: Measurement,
    imported: Option<Box<crate::rtp::monitor::StreamMonitor>>,
    transit: Option<Box<transit::Transit>>,
}

impl Input {
    /// Err means no forwarding, including evidence-only late observations.
    fn observe(
        &mut self,
        packet: &mut super::SharedPacket,
        frontier: &mut Frontier,
        export_proof: bool,
        origin: &Origin,
        missing: Option<Range<u64>>,
        assignments: &mut Structures,
    ) -> Result<(Option<Dd>, bool), ()> {
        let position = packet.position;
        let high = self.seen.highest();
        let late = high.is_some_and(|high| position < high);
        #[cfg(feature = "sim")]
        if packet.remote()
            && packet.image.header().profile == Profile::Av1
            && self.seen.check(position).is_ok()
        {
            crate::sim_metrics::wan_repair::dd_cursor_before_first_offer(position, high);
        }
        let raw = packet
            .image
            .extensions()
            .find(|ext| ext.kind == ExtensionKind::DependencyDescriptor)
            .map(|ext| ext.value);
        let single_unit = packet.image.header().profile == Profile::Opus;
        if single_unit && let Some(raw) = raw {
            // An Opus marker signals a talkspurt, not a dependency boundary.
            let unit = pulsebeam_core::dd::read_mandatory(raw).map_err(|_| ())?;
            if !unit.start_of_frame || !unit.end_of_frame {
                return Err(());
            }
        }
        // A whole-stream repair fills the original output hole. Never let a
        // later omission, replacement or new match change that reservation.
        if late {
            let range = self
                .repairs
                .iter()
                .find(|range| range.missing.contains(&position) && packet.arrival < range.expires);
            if packet.remote() && range.is_none() {
                return Err(());
            }
            if !self.seen.record(position) {
                return Err(());
            }
            let qualified = if packet.remote()
                && !(packet.image.header().profile == Profile::Opaque
                    && packet.image.dependencies().is_err())
            {
                let targets = packet.image.dependencies().map_err(|_| ())?.count();
                self.context
                    .observe_normalized(position, raw, targets, assignments)
            } else {
                self.context.qualify(position, raw)
            };
            // Only a normalized interior fragment may finish an already
            // observed frame. A late arrival never establishes a new entry.
            let mut repair = None;
            if let Some(qualified) = qualified.map_err(|_| ())? {
                match self.frames.observe_late(position, &qualified) {
                    FrameStatus::Contradictory(_) => return Err(()),
                    FrameStatus::Resolved(frame)
                        if export_proof
                            && packet.remote()
                            && !qualified.descriptor.start_of_frame
                            && !qualified.descriptor.end_of_frame
                            && qualified.descriptor.attached_structure.is_none() =>
                    {
                        repair =
                            self.frames
                                .proof(frame, qualified.structure_origin)
                                .map(|proof| Dd {
                                    frame,
                                    qualified,
                                    proof,
                                });
                    }
                    _ => {}
                }
            }
            let range = range.ok_or(())?;
            *frontier = (*frontier).min(range.frontier);
            return Ok((repair, true));
        }
        // An imported SDK record can start with its suffix. Reserve the same
        // bounded prefix as the SCTP timeline, without guessing the first N,
        // delaying the first arrival or inferring any hop loss.
        let missing = missing.or_else(|| {
            (high.is_none()
                && packet.remote()
                && packet.image.header().profile == Profile::Opaque
                && position != 0)
                .then(|| position.saturating_sub(origin.reorder_packets() as u64)..position)
        });
        if let Some(missing) = missing {
            // Authenticated hop repair may arrive after the packet exposing the hole expires.
            let expires = if packet.remote() && high.is_some() {
                packet.repair_deadline()
            } else if packet.remote() || origin.initial_sequence.is_some() {
                packet.live_deadline()
            } else {
                None
            };
            if let Some(expires) = expires {
                if self.repairs.len() == origin.reorder_packets() {
                    self.repairs.pop_front();
                }
                self.repairs.push_back(RepairRange {
                    missing,
                    frontier: *frontier,
                    expires,
                });
            }
        }
        if !self.seen.record(position) {
            return Err(());
        }
        let proof = self.descriptor(
            packet,
            raw,
            export_proof,
            origin.refresh.as_ref(),
            assignments,
        )?;
        Ok((proof, false))
    }

    fn descriptor(
        &mut self,
        packet: &Packet,
        raw: Option<&[u8]>,
        export_proof: bool,
        feedback: Option<&RefreshSignal>,
        assignments: &mut Structures,
    ) -> Result<Option<Dd>, ()> {
        let position = packet.position;
        let observed = observe_descriptor(
            &mut self.context,
            assignments,
            &mut self.frames,
            packet,
            raw,
        )?;
        let (qualified, frame) = match observed {
            Some((dd, status)) => (Some(dd), status),
            None => (None, FrameStatus::Unresolved),
        };

        let endpoint = match feedback {
            Some(RefreshSignal::Endpoint(feedback)) => {
                feedback.measurements.as_ref().map(|out| (feedback, out))
            }
            _ => None,
        };
        if endpoint.is_some() || matches!(feedback, Some(RefreshSignal::Import(_))) {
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

            if let Some(RefreshSignal::Import(stats)) = feedback {
                // Price the authenticated import once, before local fanout.
                // Declare carries no layer prices.
                let monitor = self.imported.get_or_insert_with(|| {
                    Box::new(crate::rtp::monitor::StreamMonitor::new(
                        if profile == Profile::Opaque {
                            crate::entity::TrackKind::Data
                        } else {
                            crate::entity::TrackKind::Video
                        },
                        String::new(),
                        crate::rtp::monitor::StreamStats::new(false, 0, 0),
                    ))
                });
                let measurement = std::mem::take(&mut self.pending);
                if let Some(facts) = measurement.structure {
                    monitor.apply_stream_facts(facts);
                }
                if profile == Profile::Av1
                    && let Some(facts) = measurement.structure
                {
                    if facts.temporal_only == Some(false)
                        && facts.decode_targets.is_some_and(|count| count > 1)
                    {
                        self.transit.get_or_insert_with(Default::default);
                    } else {
                        self.transit = None;
                    }
                }
                monitor.measure_fabric_targets(packet.arrival, measurement.sample);
                let ladder = monitor.measured_spatial_ladder().filter(|ladder| {
                    self.transit.is_none()
                        || ladder.fps.iter().enumerate().all(|(i, fps)| {
                            ladder.context.active_targets & (1 << i) == 0 || *fps > 0
                        })
                });
                let window = self.transit.as_mut().map(|path| {
                    path.observe(
                        packet.arrival,
                        position,
                        packet.image.header().timestamp,
                        packet.image.payload().len(),
                        ladder.is_some(),
                    )
                });
                #[cfg(feature = "sim")]
                if profile == Profile::Av1 && ladder.is_some() {
                    crate::sim_metrics::record_routing_counter("fabric_import_av1_ladder");
                }
                stats.observe_import_ladder(ladder, window);
            }
            if let Some((feedback, out)) = endpoint {
                // A slow owner coalesces counters, never packet images or a backlog of observations.
                match out.try_send(std::mem::take(&mut self.pending)) {
                    Ok(()) => feedback.wake.wake_by_ref(),
                    Err(pulsebeam_queue::TrySendError::Full(pending)) => self.pending = pending,
                    Err(pulsebeam_queue::TrySendError::Closed(_)) => (),
                }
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
