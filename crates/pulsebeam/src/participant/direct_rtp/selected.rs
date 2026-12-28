use pulsebeam_core::dd::{
    DecodeTargetIndication::NotPresent,
    evidence::{
        Decision, DecodeTarget, Enqueue, FilteredBranch, FrameStatus, Qualified, TargetSet,
    },
    output::Mode,
};
use pulsebeam_rtc::RtcConnection;
use pulsebeam_runtime::time::Instant;

use crate::{
    fabric::{Dd, Delivery, final_spatial},
    participant::Connection,
};
use pulsebeam_endpoint::client::egress::{AdmissionError, OutputEvidence};
use pulsebeam_endpoint::client::ingress::RtpSourceEncoding;

use super::{Match, Output, VideoOutput, admit_channel, scope};

mod whole_av1;
pub(in crate::participant) use whole_av1::WholeAv1;

pub(in crate::participant) struct Selector {
    // A Link source already identifies one encoding across its SSRC windows.
    pub(in crate::participant) encoding: Option<RtpSourceEncoding>,
    active: Option<Selection>,
    mapping: Option<TargetSet>,
}

struct Selection {
    branch: FilteredBranch,
    origin: u64,
    final_spatial: Option<u8>,
    next_output: Option<u64>,
    complete: pulsebeam_core::rtp_window::Receipts<64>,
    next_fragment: Option<(u64, u64)>,
}

#[derive(Debug, PartialEq, Eq)]
enum Continuation {
    Done,
    Retry,
    Loss,
}

impl Selection {
    fn superseded(&self, frame: u64) -> bool {
        self.complete.highest().is_some_and(|high| frame <= high)
    }

    fn continue_packet(
        &mut self,
        sequence: u64,
        frame: u64,
        source: &Qualified,
        enqueue: impl FnOnce(u64, &Qualified) -> Result<(), AdmissionError>,
    ) -> Continuation {
        let mut blocked = false;
        let result = self.offer(sequence, frame, source, |kind, position, evidence| {
            if kind != Enqueue::Continue {
                return false;
            }
            let admission = enqueue(position, evidence);
            blocked = matches!(
                admission,
                Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::WouldBlock))
            );
            admission.is_ok()
        });
        match result {
            Some((Decision::Refused, _)) if blocked => Continuation::Retry,
            Some((Decision::Refused, _)) => Continuation::Loss,
            None if !self.superseded(frame) => Continuation::Loss,
            _ => Continuation::Done,
        }
    }

    fn offer(
        &mut self,
        sequence: u64,
        frame: u64,
        source: &Qualified,
        enqueue: impl FnOnce(Enqueue, u64, &Qualified) -> bool,
    ) -> Option<(Decision, u64)> {
        use pulsebeam_core::rtp_window::Repeated;

        // A parent may have filtered any number of unrelated originals.
        // Keep N for reference proofs, not for client transmission numbering.
        let position = self.next_output.unwrap_or(sequence);
        let next_output = position.checked_add(1)?;
        let target = self.branch.selected_target().index();
        let descriptor = &source.descriptor;
        // Let the branch observe an explicit suspension even if the same
        // packet has an unavailable reference or a missing fragment.
        if source
            .active_targets
            .is_none_or(|mask| mask & (1_u32 << target) != 0)
            && descriptor.is_in_decode_target(usize::from(target))
        {
            if descriptor.start_of_frame {
                if self.superseded(frame)
                    || !descriptor
                        .frame_dependencies
                        .frame_diffs
                        .iter()
                        .all(|&diff| {
                            diff != 0
                                && frame.checked_sub(u64::from(diff)).is_some_and(|parent| {
                                    self.complete.check(parent) == Err(Repeated::Duplicate)
                                })
                        })
                {
                    return None;
                }
            } else if self.next_fragment != Some((frame, sequence)) {
                return None;
            }
        }

        // A known row can sustain the established target after a lost activity
        // update. This is output evidence only, never an entry or an upgrade.
        let mut continuation;
        let evidence = if source.active_targets.is_none() {
            if self.branch.awaiting_entry() {
                return None;
            }
            continuation = source.clone();
            continuation.active_targets = Some(1_u32 << target);
            &continuation
        } else {
            source
        };
        let decision = self.branch.offer(
            sequence,
            FrameStatus::Resolved(frame),
            Some(evidence),
            |kind| enqueue(kind, position, evidence),
        );
        match decision {
            Decision::Admitted | Decision::Entered => {
                self.next_output = Some(next_output);
                self.next_fragment = if descriptor.end_of_frame {
                    self.complete.record(frame);
                    None
                } else {
                    sequence.checked_add(1).map(|next| (frame, next))
                };
            }
            _ => {}
        }
        Some((decision, position))
    }
}

impl Selector {
    pub(in crate::participant) fn new(encoding: Option<RtpSourceEncoding>) -> Self {
        Self {
            encoding,
            active: None,
            mapping: None,
        }
    }

    pub(super) fn lose_context(&mut self) {
        if let Some(active) = &mut self.active {
            active.branch.lose_context();
        }
    }

    fn observe<'a>(&mut self, delivery: &'a Delivery) -> Option<&'a Dd> {
        let dd = proved_dd(delivery)?;
        if let Some(structure) = &dd.qualified.descriptor.attached_structure
            && dd.qualified.structure_sequence == delivery.packet.position
            && (!delivery.fills_hole || self.mapping.is_none())
        {
            // Filtering can hide activity changes, but not change the meaning of
            // an index within P. This mapping authorizes requests, not decoding.
            self.mapping = TargetSet::new(structure.all_decode_targets_bitmask());
        }
        Some(dd)
    }

    pub(in crate::participant) fn demand(
        &self,
        desired: DecodeTarget,
        allowed: Option<u32>,
        can_continue: impl FnOnce(u8) -> bool,
    ) -> crate::fabric::target_demand::Viewer {
        use crate::fabric::target_demand::{Projection, Viewer};
        let Some(mapped) = self.mapping else {
            return Viewer::WHOLE;
        };
        let incumbent = self
            .active
            .as_ref()
            .filter(|active| !active.branch.awaiting_entry())
            .map(|active| active.branch.selected_target())
            .filter(|active| *active != desired && can_continue(active.index()));
        Viewer {
            projection: Projection::viewer(mapped, desired, incumbent, allowed),
            chain: None,
        }
    }
}

pub(super) struct Picture {
    pub(super) authority: std::num::NonZeroU64,
    pub(super) expires: Instant,
    budget: std::time::Duration,
    continuation: Option<DecodeTarget>,
    remaining: usize,
    packets: Vec<Delivery>,
}

fn proved_dd(delivery: &Delivery) -> Option<&Dd> {
    delivery
        .dd
        .as_deref()
        .filter(|dd| !dd.proof.is_contradicted())
}

enum Submission {
    Accepted,
    Blocked,
    Partial,
    Rejected,
}

impl Picture {
    fn submit(
        &self,
        owner: &mut Connection,
        output: &mut Output,
        projected: &[(usize, u64)],
        now: Instant,
        unix_now: u64,
        mut project: impl FnMut(&Delivery, u64, bool, bool) -> Option<OutputEvidence>,
    ) -> Option<Submission> {
        if !self.live(now, unix_now)
            || self
                .packets
                .iter()
                .any(|delivery| !delivery.packet.usable(now))
        {
            return None;
        }
        let authority = &self.packets.first()?.authority;
        let scope = scope(authority.id());
        let last = projected.last()?.0;
        let candidates = projected.iter().enumerate().map(|(i, &(index, position))| {
            let delivery = self.packets.get(index)?;
            Some((
                delivery,
                project(delivery, position, i == 0, index == last)?,
            ))
        });
        match output {
            Output::Media { mid, sender, .. } => {
                owner.direct_sender(*mid, *sender)?;
                let views = candidates
                    .map(|candidate| {
                        let (delivery, evidence) = candidate?;
                        let packet = &delivery.packet;
                        Some((packet.position, &packet.image, evidence))
                    })
                    .collect::<Option<Vec<_>>>()?;
                if let Err(error) =
                    owner.queue_direct_video_batch(*mid, scope, views.into_iter(), now)
                {
                    return Some(
                        if matches!(
                            error,
                            AdmissionError::Rtc(pulsebeam_rtc::WriteError::WouldBlock)
                        ) {
                            Submission::Blocked
                        } else {
                            Submission::Rejected
                        },
                    );
                }
                #[cfg(feature = "sim")]
                for (index, _) in projected {
                    if let Some(delivery) = self.packets.get(*index) {
                        crate::sim_metrics::wan_repair::rtc_enqueued(&delivery.packet);
                    }
                }
            }
            Output::Sctp { writer, projection } => {
                let mut staged = projection.clone();
                let mut batch = writer.batch();
                for candidate in candidates {
                    let (delivery, evidence) = candidate?;
                    admit_channel(&mut staged, delivery, evidence, now, unix_now, |packet| {
                        batch.push(packet)
                    })
                    .ok()?;
                }
                let parents = projected
                    .iter()
                    .map_while(|(index, _)| self.packets.get(*index))
                    .map(|delivery| delivery.packet.as_ref());
                let result = owner.submit_channel_entry(authority, batch, parents, now);
                if projected.len() > 1 {
                    tracing::debug!(
                        publication = ?authority.grant().publication(),
                        packets = projected.len(), ?result,
                        "SCTP batch at receiver edge"
                    );
                }
                match result {
                    Ok(()) => *projection = staged,
                    Err((0, pulsebeam_rtc::WriteError::WouldBlock)) => {
                        return Some(Submission::Blocked);
                    }
                    Err((0, _)) => return None,
                    Err(_) => {
                        // A committed prefix cannot be recalled. Burn the remaining
                        // positions and require a new independent entry.
                        *projection = staged;
                        return Some(Submission::Partial);
                    }
                }
            }
        }

        Some(Submission::Accepted)
    }

    #[cfg(feature = "sim")]
    fn note_whole_admission(&self, owner: &Connection) {
        if let Some(fabric) = &owner.fabric {
            for delivery in &self.packets {
                crate::sim_metrics::direct_admission(
                    delivery,
                    owner.participant_id,
                    fabric.worker(),
                );
            }
        }
    }

    pub(super) fn can_repair(&self, delivery: &Delivery) -> bool {
        delivery.fills_hole
            && self.authority == delivery.authority.id()
            && self
                .packets
                .first()
                .is_some_and(|p| p.packet.position < delivery.packet.position)
            && self
                .packets
                .last()
                .is_some_and(|p| delivery.packet.position < p.packet.position)
    }

    pub(super) fn has_end(&self) -> bool {
        self.packets
            .last()
            .is_some_and(|last| last.packet.image.header().marker)
    }

    pub(super) fn retry_unit(
        &self,
        owner: &mut Connection,
        output: &mut Output,
        units: &mut super::CommittedUnits,
        now: Instant,
        unix_now: u64,
    ) -> bool {
        let Some(first) = self.packets.first() else {
            return false;
        };
        let Some(dd) = proved_dd(first) else {
            return false;
        };
        if self.packets.iter().any(|packet| {
            proved_dd(packet).is_none_or(|next| {
                next.frame != dd.frame
                    || next.qualified.descriptor.end_of_frame != packet.packet.image.header().marker
            })
        }) {
            return false;
        }
        let permitted = units.permits(first);
        if !self.has_end() || !self.contiguous() {
            return permitted;
        }
        let Some(last) = self.packets.last() else {
            return false;
        };
        let mut activity = units.activity;
        if !permitted {
            // Missing references prevent presentation, not observation of a mask.
            if self.live(now, unix_now) && self.packets.iter().all(|d| d.packet.usable(now)) {
                for packet in &self.packets {
                    let Some(dd) = proved_dd(packet) else {
                        return false;
                    };
                    activity.observe(packet.packet.position, &dd.qualified);
                }
                units.activity = activity;
            }
            return false;
        }
        let positions: Vec<_> = self
            .packets
            .iter()
            .enumerate()
            .map(|(i, item)| (i, item.packet.position))
            .collect();
        match self.submit(
            owner,
            output,
            &positions,
            now,
            unix_now,
            |delivery, _, _, _| activity.project(delivery, true),
        ) {
            Some(Submission::Accepted) => {
                #[cfg(feature = "sim")]
                self.note_whole_admission(owner);
                units.activity = activity;
                units.record(
                    output,
                    dd.frame,
                    first.packet.position,
                    last.packet.position,
                );
                false
            }
            Some(Submission::Blocked) => true,
            _ => false,
        }
    }

    pub(super) fn start_unit(delivery: Delivery, limit: usize) -> Option<Self> {
        let budget = delivery.packet.assembly_budget();
        Self::with_budget(delivery, limit, budget)
    }

    fn start(delivery: Delivery, limit: usize) -> Option<Self> {
        Self::with_budget(delivery, limit, crate::fabric::MAX_AGE)
    }

    fn with_budget(delivery: Delivery, limit: usize, budget: std::time::Duration) -> Option<Self> {
        // The staged images are shared. Reserve their canonical byte lengths
        // per output, independently of RTC's final projected batch admission.
        let bytes = limit.checked_mul(RtcConnection::MAX_RTP_ADMISSION_BATCH)?;
        Some(Self {
            continuation: None,
            authority: delivery.authority.id(),
            expires: delivery.packet.deadline(budget)?,
            budget,
            remaining: bytes.checked_sub(delivery.packet.image.rtp_plaintext_len())?,
            packets: vec![delivery],
        })
    }

    pub(super) fn live(&self, now: Instant, unix_now: u64) -> bool {
        now < self.expires
            && self
                .packets
                .first()
                .is_some_and(|first| first.authority.is_live_at(unix_now))
    }

    fn follows(previous: &Delivery, packet: &Delivery) -> bool {
        if previous.packet.image.header().timestamp != packet.packet.image.header().timestamp
            || previous.packet.image.header().profile == pulsebeam_core::fabric::Profile::Av1
                && previous.packet.image.header().marker
        {
            return false;
        }
        if previous.dd.is_none() && packet.dd.is_none() {
            return packet.packet.image.header().profile == pulsebeam_core::fabric::Profile::Av1;
        }
        let (Some(prior), Some(next)) = (proved_dd(previous), proved_dd(packet)) else {
            return false;
        };
        let contiguous = packet.packet.position.checked_sub(1) == Some(previous.packet.position);
        prior.qualified.structure_origin == next.qualified.structure_origin
            && if prior.frame == next.frame {
                !prior.qualified.descriptor.end_of_frame
                    && !next.qualified.descriptor.start_of_frame
                    && (contiguous || (previous.packet.remote() && packet.packet.remote()))
            } else {
                contiguous
                    && prior.qualified.descriptor.end_of_frame
                    && next.qualified.descriptor.start_of_frame
            }
    }

    pub(super) fn push(&mut self, packet: Delivery) -> bool {
        let Some(first) = self.packets.first() else {
            return false;
        };
        let position = packet.packet.position;
        let Ok(limit) = u64::try_from(RtcConnection::MAX_RTP_ADMISSION_BATCH) else {
            return false;
        };
        if self.authority != packet.authority.id()
            || position.saturating_sub(first.packet.position) >= limit
        {
            return false;
        }
        // Hold only observed fragments. Repairs can fill a bounded interior
        // hole, never append to a frame or start one behind the frontier.
        let Err(index) = self
            .packets
            .binary_search_by_key(&position, |item| item.packet.position)
        else {
            return false;
        };
        let Some(previous) = index.checked_sub(1).and_then(|i| self.packets.get(i)) else {
            return false;
        };
        if packet.fills_hole != (index < self.packets.len())
            || !Self::follows(previous, &packet)
            || self
                .packets
                .get(index)
                .is_some_and(|next| !Self::follows(&packet, next))
        {
            return false;
        }
        let Some(expires) = packet.packet.deadline(self.budget) else {
            return false;
        };
        let Some(remaining) = self
            .remaining
            .checked_sub(packet.packet.image.rtp_plaintext_len())
        else {
            return false;
        };
        self.remaining = remaining;
        self.expires = self.expires.min(expires);
        self.packets.insert(index, packet);
        true
    }

    fn contiguous(&self) -> bool {
        self.packets
            .first()
            .zip(self.packets.last())
            .is_some_and(|(first, last)| {
                last.packet
                    .position
                    .checked_sub(first.packet.position)
                    .and_then(|span| usize::try_from(span).ok())
                    == self.packets.len().checked_sub(1)
            })
    }

    fn complete(&self, target: DecodeTarget) -> bool {
        let Some(last) = self.packets.last() else {
            return false;
        };
        let Some(dd) = proved_dd(last) else {
            return false;
        };
        if !dd.qualified.descriptor.end_of_frame || !self.contiguous() {
            return false;
        }
        if self.continuation.is_some() {
            return true;
        }
        // Only a projected hop can omit the layer carrying the source marker.
        // Local publishers must finish the entire picture before a switch.
        if last.packet.image.header().marker || !last.packet.remote() {
            return last.packet.image.header().marker;
        }
        self.packets
            .first()
            .and_then(proved_dd)
            .and_then(|first| first.qualified.descriptor.attached_structure.as_deref())
            .and_then(|structure| final_spatial(structure, target.index()))
            == Some(dd.qualified.descriptor.frame_dependencies.spatial_id)
    }

    fn resume(
        &self,
        active: &mut Selection,
        target: DecodeTarget,
        submit: impl FnOnce(&[(usize, u64)], bool) -> Option<()>,
    ) -> Option<()> {
        let first = self.packets.first()?;
        let head = proved_dd(first)?;
        if self.continuation != Some(target)
            || !self.complete(target)
            || active.branch.awaiting_entry()
            || active.branch.selected_target() != target
            || head.qualified.structure_origin != active.origin
        {
            return None;
        }
        // Like a single-packet continuation, finish stale work silently.
        // In particular, don't turn a late repair into a new loss report.
        if active.superseded(head.frame) {
            return Some(());
        }
        // Frame proofs freeze dependencies across fragments. Preflight activity
        // and positions before letting the head commit the entire batch.
        let projected = self
            .packets
            .iter()
            .enumerate()
            .map(|(index, delivery)| {
                let dd = proved_dd(delivery)?;
                if dd.frame != head.frame {
                    return None;
                }
                if dd
                    .qualified
                    .active_targets
                    .is_some_and(|mask| mask & (1 << target.index()) == 0)
                {
                    active.branch.lose_context();
                    return None;
                }
                let position = active
                    .next_output?
                    .checked_add(u64::try_from(index).ok()?)?;
                position.checked_add(1)?;
                Some((index, position))
            })
            .collect::<Option<Vec<_>>>()?;
        let marker = active.final_spatial.map_or(
            self.packets.last()?.packet.image.header().marker,
            |spatial| head.qualified.descriptor.frame_dependencies.spatial_id == spatial,
        );
        let (decision, _) = active.offer(
            first.packet.position,
            head.frame,
            &head.qualified,
            |kind, _, _| kind == Enqueue::Continue && submit(&projected, marker).is_some(),
        )?;
        if decision != Decision::Admitted {
            return None;
        }
        for packet in self.packets.iter().skip(1) {
            let dd = packet.dd.as_ref()?;
            active.offer(
                packet.packet.position,
                dd.frame,
                &dd.qualified,
                |_, _, _| true,
            )?;
        }
        Some(())
    }

    fn project(
        &self,
        target: DecodeTarget,
        next_output: Option<u64>,
    ) -> Option<(Selection, Vec<(usize, u64)>)> {
        let first = proved_dd(self.packets.first()?)?;
        let structure = first.qualified.descriptor.attached_structure.as_deref()?;
        let mut selection = Selection {
            branch: FilteredBranch::new(target, true),
            origin: first.qualified.structure_origin,
            final_spatial: final_spatial(structure, target.index()),
            next_output,
            complete: Default::default(),
            next_fragment: None,
        };
        let mut projected = Vec::with_capacity(self.packets.len());
        for (index, packet) in self.packets.iter().enumerate() {
            let dd = proved_dd(packet)?;
            match selection.offer(
                packet.packet.position,
                dd.frame,
                &dd.qualified,
                |_, _, _| true,
            )? {
                (Decision::Entered, position) if index == 0 => projected.push((index, position)),
                (Decision::Admitted, position) if index > 0 => projected.push((index, position)),
                (Decision::Omitted, _) if index > 0 => {}
                _ => return None,
            }
        }
        let (last, _) = *projected.last()?;
        let last = proved_dd(self.packets.get(last)?)?;
        if !last.qualified.descriptor.end_of_frame
            || selection.final_spatial.is_some_and(|spatial| {
                last.qualified.descriptor.frame_dependencies.spatial_id != spatial
            })
        {
            return None;
        }
        Some((selection, projected))
    }
}

// The native profile can carry multiple spatial frames and arbitrary OBU
// layouts. Check the selected receiver's framing, not the PT 110 subset.
fn verify_av1_frames<'a>(
    packets: impl Iterator<Item = Option<(&'a [u8], &'a pulsebeam_core::dd::DependencyDescriptor)>>,
    entering: bool,
    limits: pulsebeam_core::media::av1::Configuration,
) -> Option<()> {
    use pulsebeam_core::media::av1::{Aggregation, Layer, Reconstruction};
    let limit = RtcConnection::MAX_RTP_ADMISSION_BATCH
        .checked_mul(pulsebeam_core::fabric::MAX_GCM_RTP_BYTES)?;
    let mut current = None;
    let mut complete = false;
    let mut new_sequence = false;
    for (index, packet) in packets.enumerate() {
        let (payload, dd) = packet?;
        let header = Aggregation::parse(payload).ok()?;
        if index == 0 {
            new_sequence = header.new_sequence;
            if entering && !new_sequence || new_sequence && dd.attached_structure.is_none() {
                return None;
            }
        } else if header.new_sequence {
            return None;
        }
        if dd.start_of_frame != current.is_none() {
            return None;
        }
        current
            .get_or_insert_with(|| Reconstruction::new(limit))
            .append_packet(header)
            .ok()?;
        if dd.end_of_frame {
            let frame = current.take()?.finish().ok()?;
            if !frame.compatible(limits, !complete && new_sequence)
                || frame.layer.is_some_and(|layer| {
                    layer
                        != Layer {
                            spatial_id: dd.spatial_id(),
                            temporal_id: dd.temporal_id(),
                        }
                })
            {
                return None;
            }
            complete = true;
        }
    }
    (complete && current.is_none()).then_some(())
}

#[cfg(test)]
const MAIN: pulsebeam_core::media::av1::Configuration = pulsebeam_core::media::av1::Configuration {
    profile: 0,
    level_idx: 5,
    tier: 0,
};

#[cfg(test)]
const MAIN_SEQUENCE: &[u8] = &[8, 0, 0, 0, 44, 196, 255, 103, 0, 96, 2];
#[cfg(test)]
const HIGH_SEQUENCE: &[u8] = &[8, 32, 0, 0, 44, 196, 255, 103, 0, 96, 16];

#[test]
fn native_av1_entry_requires_agreement_between_dd_aggregation_and_bitstream() {
    let dd = pulsebeam_core::dd::DependencyDescriptor {
        attached_structure: Some(Box::default()),
        start_of_frame: true,
        end_of_frame: true,
        ..Default::default()
    };
    let compatible = |payload: &[u8], limits| {
        verify_av1_frames(std::iter::once(Some((payload, &dd))), true, limits).is_some()
    };
    let accepted = |payload: &[u8]| compatible(payload, MAIN);
    // Native spatial frames can use a separate frame header and tile group.
    let high = [&[0x38, 11][..], HIGH_SEQUENCE, &[2, 0x18, 0x10, 0x20, 1]].concat();
    assert!(compatible(
        &high,
        pulsebeam_core::media::av1::Configuration { profile: 1, ..MAIN }
    ));
    assert!(!accepted(&high));
    assert!(accepted(&[
        0x28, 8, 8, 25, 102, 39, 251, 56, 0, 16, 0x30, 0x80
    ]));
    let packet = |header, frame: &[u8]| [&[header, 11][..], MAIN_SEQUENCE, frame].concat();
    assert!(accepted(&packet(0x28, &[0x30, 0x10])));
    for invalid in [
        packet(0x20, &[0x30, 0x10]),                          // no N
        vec![0x18, 0x30, 0x10],                               // no configuration
        vec![0x28, 2, 8, 0, 0x30, 0x10],                      // truncated sequence
        [&[0x28, 2, 0x30, 0x10][..], MAIN_SEQUENCE].concat(), // late sequence
        packet(0x28, &[0x30, 0x80]),                          // existing frame
        packet(0x28, &[0x30, 0x30]),                          // inter
        packet(0x28, &[0x30, 0]),                             // hidden
        packet(0x28, &[0x34, 8, 0x10]),                       // wrong spatial layer
        packet(0x68, &[0x30, 0x10]),                          // unfinished OBU
    ] {
        assert!(!accepted(&invalid), "{invalid:?}");
    }
}

#[test]
fn native_av1_continuations_validate_the_complete_obu_chain_before_commit() {
    let mut first = pulsebeam_core::dd::DependencyDescriptor {
        start_of_frame: true,
        ..Default::default()
    };
    first.frame_dependencies.spatial_id = 1;
    let mut last = first.clone();
    last.start_of_frame = false;
    last.end_of_frame = true;
    let valid = |head: &[u8], tail: &[u8]| {
        verify_av1_frames(
            [Some((head, &first)), Some((tail, &last))].into_iter(),
            false,
            MAIN,
        )
        .is_some()
    };
    assert!(valid(&[0x50, 0x34, 8], &[0x90, 0x30]));
    assert!(!valid(&[0x50, 0x34, 8], &[0x10, 0x30]));
    assert!(!valid(&[0x50, 0x34, 8], &[0xd0, 0x30]));
    assert!(!valid(&[0x50, 0x34, 16], &[0x90, 0x30]));
    assert!(!valid(&[0x50, 0x34, 8], &[0xa0, 4, 0x30]));
    first.end_of_frame = true;
    let single = |bytes: &[u8]| {
        verify_av1_frames(std::iter::once(Some((bytes, &first))), false, MAIN).is_some()
    };
    assert!(single(&[0x10, 0x34, 8, 0x30]));
    assert!(!single(&[0x90, 0x34, 8, 0x30]));
    let repeat = |seq: &[u8]| [&[0x20, 11][..], seq, &[0x30, 0x30]].concat();
    assert!(!single(
        &[&[0x28, 11][..], MAIN_SEQUENCE, &[0x30, 0x10]].concat()
    ));
    assert!(single(&repeat(MAIN_SEQUENCE)));
    assert!(!single(&repeat(HIGH_SEQUENCE)));
    assert!(!single(
        &[&[0x30, 11][..], HIGH_SEQUENCE, &repeat(MAIN_SEQUENCE)[1..]].concat()
    ));
}

pub(super) fn deliver(
    owner: &mut Connection,
    (output, authority): (&mut Output, &Match),
    selector: &mut Selector,
    pictures: &mut std::collections::BTreeMap<VideoOutput, Picture>,
    delivery: Delivery,
    now: Instant,
    unix_now: u64,
) -> Option<Delivery> {
    let sender = output.key();
    let scope = scope(authority.id());
    let publication = authority.grant().publication();
    let encoding = selector.encoding;
    let desired = owner
        .direct_selected_target(sender, publication, encoding)
        .and_then(DecodeTarget::new);
    let (source_active, limit) = match output {
        Output::Media { mid, sender, .. } => {
            let leg = owner.direct_sender(*mid, *sender)?;
            (
                owner.direct_selected_active(*mid, scope),
                leg.max_wire_bytes,
            )
        }
        Output::Sctp { writer, projection } => (projection.active(scope), writer.packet_budget()),
    };
    // Selected opaque RTP can carry live layered video. Keep its short
    // picture deadline; SCTP records share the whole-message repair window.
    let start_picture = match output {
        Output::Media { .. } => Picture::start,
        Output::Sctp { .. } => Picture::start_unit,
    };
    let dd = selector.observe(&delivery);
    let starts = dd.zip(desired).is_some_and(|(dd, target)| {
        let descriptor = &dd.qualified.descriptor;
        descriptor.start_of_frame
            && descriptor.attached_structure.is_some()
            && descriptor.frame_dependencies.frame_diffs.is_empty()
            && descriptor
                .frame_dependencies
                .dtis
                .get(usize::from(target.index()))
                .is_some_and(|dti| *dti != NotPresent)
    });
    let wants_entry = desired.is_some_and(|target| {
        !source_active
            || selector.active.as_ref().is_none_or(|active| {
                active.branch.selected_target() != target
                    || active.branch.awaiting_entry()
                    || dd.is_some_and(|dd| dd.qualified.structure_origin != active.origin)
            })
    });
    // A marked picture may still be waiting on an interior repair. Keep a
    // dependent successor behind it, but let a fresh entry supersede it.
    if !starts
        && dd.is_some_and(|dd| dd.qualified.descriptor.start_of_frame)
        && pictures.get(&sender).is_some_and(|picture| {
            picture.authority == authority.id() && picture.has_end() && !picture.contiguous()
        })
    {
        return Some(delivery);
    }
    // A missing tail cannot prevent the next independently usable frame.
    if dd.is_some_and(|dd| dd.qualified.descriptor.start_of_frame)
        && pictures.get(&sender).is_some_and(|picture| {
            picture.authority == authority.id()
                && picture
                    .continuation
                    .is_some_and(|target| !picture.complete(target))
        })
    {
        pictures.remove(&sender);
    }
    let picture = pictures.get_mut(&sender);
    let belongs = picture
        .as_ref()
        .is_some_and(|entry| entry.authority == authority.id());
    if wants_entry && starts && (picture.is_none() || belongs) {
        let start = start_picture(delivery, limit)?;
        pictures.insert(sender, start);
    } else if belongs {
        let entry = picture?;
        // A complete entry is waiting for writer capacity, not another fragment.
        if entry
            .continuation
            .or(desired)
            .is_some_and(|target| entry.complete(target))
        {
            return Some(delivery);
        }
        if entry.continuation.or(desired).is_none() || !entry.push(delivery) {
            pictures.remove(&sender);
            authority.request_loss();
            return None;
        }
    } else {
        if wants_entry {
            authority.request_direct_entry();
        }
        let active = selector.active.as_mut().filter(|_| source_active)?;
        let target = active.branch.selected_target().index();
        if active.branch.awaiting_entry()
            || !owner.direct_selected_allows(sender, publication, encoding, target, true)
        {
            active.branch.lose_context();
            return None;
        }
        let Some(dd) = dd.filter(|dd| dd.qualified.structure_origin == active.origin) else {
            active.branch.lose_context();
            authority.request_loss();
            return None;
        };
        let descriptor = &dd.qualified.descriptor;
        if descriptor.start_of_frame
            && !descriptor.end_of_frame
            && descriptor.is_in_decode_target(usize::from(target))
            && dd
                .qualified
                .active_targets
                .is_none_or(|mask| mask & (1 << target) != 0)
        {
            if picture.is_none() {
                let mut frame = start_picture(delivery, limit)?;
                frame.continuation = Some(active.branch.selected_target());
                pictures.insert(sender, frame);
            }
            return None;
        }
        let image = delivery.packet.image.as_view();
        let marker = active.final_spatial.map_or_else(
            || image.header().marker,
            |spatial| {
                dd.qualified.descriptor.end_of_frame
                    && dd.qualified.descriptor.frame_dependencies.spatial_id == spatial
            },
        );
        let mut invalid = false;
        let result = active.continue_packet(
            delivery.packet.position,
            dd.frame,
            &dd.qualified,
            |position, qualified| {
                if let Some(limits) = output.av1_limits()
                    && verify_av1_frames(
                        std::iter::once(Some((
                            delivery.packet.image.payload(),
                            &qualified.descriptor,
                        ))),
                        false,
                        limits,
                    )
                    .is_none()
                {
                    invalid = true;
                    return Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::InvalidRtp));
                }
                output.admit(
                    owner,
                    &delivery,
                    evidence(
                        &delivery,
                        (dd.frame, qualified),
                        target,
                        position,
                        marker,
                        false,
                    ),
                    now,
                    unix_now,
                )
            },
        );
        if invalid {
            active.branch.lose_context();
        }
        return match result {
            Continuation::Retry => Some(delivery),
            Continuation::Loss => {
                authority.request_loss();
                None
            }
            Continuation::Done => None,
        };
    }

    if let Some(entry) = pictures.get(&sender)
        && !retry_picture(owner, output, selector, entry, now, unix_now)
    {
        pictures.remove(&sender);
    }
    None
}

// Keep only the original images while blocked. Recheck the target and rebuild
// the proposal on progress, since the incumbent can advance in the meantime.
pub(super) fn retry_picture(
    owner: &mut Connection,
    output: &mut Output,
    selector: &mut Selector,
    entry: &Picture,
    now: Instant,
    unix_now: u64,
) -> bool {
    let Some(first) = entry.packets.first() else {
        return false;
    };
    let authority = &first.authority;
    let sender = output.key();
    let encoding = selector.encoding;
    let publication = authority.grant().publication();
    let scope = scope(authority.id());
    let desired = owner
        .direct_selected_target(sender, publication, encoding)
        .and_then(DecodeTarget::new);
    let Some(target) = entry.continuation.or(desired) else {
        return false;
    };
    if entry.continuation.is_some() {
        let current = match output {
            Output::Media { mid, .. } => owner.direct_selected_active(*mid, scope),
            Output::Sctp { projection, .. } => projection.active(scope),
        };
        if !current
            || !owner.direct_selected_allows(sender, publication, encoding, target.index(), true)
        {
            return false;
        }
    }
    if !entry.complete(target) {
        return true;
    }
    let mut blocked = false;
    let mut partial = false;
    let mut invalid = false;
    let entering = entry.continuation.is_none();
    let mut settles = entering;
    let mut submit = |projected: &[(usize, u64)], marker: bool| {
        let mut h264 = (entering
            && first.packet.image.header().profile == pulsebeam_core::fabric::Profile::H264)
            .then(pulsebeam_core::h264::RefreshEntry::default);
        if let Some(limits) = output.av1_limits() {
            let packets = projected.iter().map(|&(index, _)| {
                let delivery = entry.packets.get(index)?;
                Some((
                    delivery.packet.image.payload(),
                    &proved_dd(delivery)?.qualified.descriptor,
                ))
            });
            if verify_av1_frames(packets, entering, limits).is_none() {
                invalid = true;
                return None;
            }
        }
        let target = target.index();
        match entry.submit(
            owner,
            output,
            projected,
            now,
            unix_now,
            |delivery, position, first, last| {
                let dd = proved_dd(delivery)?;
                if let Some(refresh) = &mut h264 {
                    let image = &delivery.packet.image;
                    settles = refresh.observe(
                        position,
                        image.header().timestamp,
                        last && marker,
                        image.payload(),
                    );
                }
                Some(evidence(
                    delivery,
                    (dd.frame, &dd.qualified),
                    target,
                    position,
                    last && marker,
                    entering && first,
                ))
            },
        )? {
            Submission::Accepted => (),
            Submission::Blocked => {
                blocked = true;
                return None;
            }
            Submission::Partial => {
                // The channel projection has consumed the full range. Advance
                // the cursor with it, but fence further dependent frames below.
                partial = true;
            }
            Submission::Rejected => return None,
        }
        Some(())
    };
    let finished = if entering {
        let next_output = selector
            .active
            .as_ref()
            .and_then(|active| active.next_output);
        entry
            .project(target, next_output)
            .and_then(|(next, projected)| {
                submit(&projected, true)?;
                selector.active = Some(next);
                Some(())
            })
    } else {
        selector
            .active
            .as_mut()
            .and_then(|active| entry.resume(active, target, submit))
    };
    if blocked {
        return true;
    }
    if partial || invalid {
        selector.lose_context();
    }
    if partial || (!entering && finished.is_none()) {
        authority.request_loss();
    } else if finished.is_none() {
        authority.request_refresh();
    } else if settles {
        owner.note_direct_video_entry(sender, authority, encoding, target.index());
    }
    false
}

fn evidence(
    delivery: &Delivery,
    (frame, qualified): (u64, &Qualified),
    target: u8,
    position: u64,
    marker: bool,
    entry: bool,
) -> OutputEvidence {
    // Selection has proved this target at the entry head. A repaired
    // suffix can continue it, but cannot supply an entry mask itself.
    let mut qualified = qualified.clone();
    if !entry {
        qualified.active_targets.get_or_insert(1_u32 << target);
    }
    OutputEvidence {
        mode: Mode::Filtered(target),
        entry,
        reset_after: entry.then_some(delivery.packet.position),
        dd: Some((frame, qualified)),
        output_position: position,
        marker,
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn one_publication_projects_independent_targets_across_wrap() {
    use crate::{
        entity::ConnectionId,
        fabric::Emission,
        fabric::subscriber::Subscriber,
        fabric::{self, Packet},
    };
    use pulsebeam_core::{
        dd::{
            DecodeTargetIndication::{NotPresent, Switch},
            DependencyDescriptor, DependencyDescriptorWriter, FrameDependencyTemplate, MAX_DD_LEN,
            TemplateDependencyStructure,
        },
        fabric::{Extension, ExtensionKind, Header, OwnedPacket, Profile},
        identity::TrackKind,
    };
    for profile in [
        Profile::H264,
        Profile::Vp8,
        Profile::Vp9,
        Profile::Av1,
        Profile::Opaque,
    ] {
        let spatial = matches!(profile, Profile::Vp9 | Profile::Av1);
        let timestamp = |seq: u32| {
            let picture = if seq == 105 {
                4
            } else if spatial && seq == 102 {
                1
            } else {
                seq.saturating_sub(100)
            };
            9000_u32.saturating_add(picture.saturating_mul(3000))
        };
        let (emission, kind) = if profile == Profile::Opaque {
            (
                pulsebeam_endpoint::client::datagram::emission(pulsebeam_proto::state::DataTrack {
                    clock_rate: 90_000,
                    dependency_descriptor: true,
                    require_descriptor: true,
                    ..Default::default()
                })
                .unwrap(),
                TrackKind::Data,
            )
        } else {
            (
                Emission::new(profile, &[ExtensionKind::DependencyDescriptor]).unwrap(),
                TrackKind::Video,
            )
        };
        let publication = crate::entity::fixture_publication(ConnectionId::new(), kind, "targets");
        let (control, actor, driver) = fabric::Control::fixture(publication);
        let mut service = pulsebeam_runtime::rt::ManagedService::without_socket(driver);
        let publisher = actor.publisher(emission, None).unwrap();
        let [mut whole, mut low, mut high] = [(); 3].map(|()| {
            let receiver = ConnectionId::new();
            let (sink, sub) = control.subscriber(receiver, None).unwrap();
            control
                .try_install(
                    &publisher.source(),
                    &sink,
                    Subscriber::new(receiver, publication),
                )
                .unwrap();
            sub
        });
        let templates = [[Switch, Switch], [Switch, NotPresent], [NotPresent, Switch]]
            .into_iter()
            .enumerate()
            .map(|(index, dtis)| FrameDependencyTemplate {
                spatial_id: u8::from(spatial && index == 2),
                temporal_id: if spatial {
                    u8::from(index == 1)
                } else {
                    u8::try_from(index).unwrap()
                },
                dtis: dtis.into_iter().collect(),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let now = Instant::now();
        let reorder = std::time::Duration::from_millis(10);
        let mut writer = DependencyDescriptorWriter::new();
        let mut images = Vec::new();
        for (seq, index) in (100_u32..).zip([0, 1, 2, 0, 0, 0]) {
            let dd = DependencyDescriptor {
                start_of_frame: seq != 105,
                end_of_frame: seq != 104,
                template_id: u8::try_from(index).unwrap(),
                frame_number: (u16::MAX - 1)
                    .wrapping_add(u16::try_from(seq.min(104).saturating_sub(100)).unwrap()),
                frame_dependencies: templates[index].clone(),
                attached_structure: (seq == 100 || (profile == Profile::H264 && seq == 104)).then(
                    || {
                        Box::new(TemplateDependencyStructure {
                            decode_target_count: 2,
                            templates: templates.iter().cloned().collect(),
                            ..Default::default()
                        })
                    },
                ),
                ..Default::default()
            };
            let mut raw = [0; MAX_DD_LEN];
            let len = writer.write(&dd, &mut raw).unwrap();
            let image = OwnedPacket::new(
                Header {
                    profile,
                    marker: seq != 104 && (!spatial || seq != 101),
                    position: seq.into(),
                    timestamp: timestamp(seq),
                },
                &[Extension {
                    kind: ExtensionKind::DependencyDescriptor,
                    value: &raw[..len],
                }],
                bytes::Bytes::from_static(match (profile, seq) {
                    (Profile::H264, 100) => &[0x61, 1],
                    (Profile::H264, 104) => &[0x78, 0, 4, 0x67, 66, 0xc0, 31, 0, 2, 0x68, 1],
                    (Profile::H264, 105) => &[0x65, 1],
                    (Profile::Av1, 100) => &[0x28, 2, 0x08, 0, 0x30, 0x10],
                    (Profile::Av1, 101) => &[0x10, 0x34, 0x20, 0x30],
                    (Profile::Av1, 102) => &[0x10, 0x34, 8, 0x30],
                    (Profile::Av1, 104) => &[0x50, 0x30, 0x30],
                    (Profile::Av1, 105) => &[0x90, 0],
                    (Profile::Av1, _) => &[0x10, 0x30, 0x30],
                    _ => b"opaque",
                }),
            )
            .unwrap();
            let arrival = if seq == 104 { now + reorder } else { now };
            images.push(std::sync::Arc::new(Packet::local(
                image,
                seq.into(),
                arrival,
            )));
        }
        for index in [0, 2, 2, 1, 3, 5, 4] {
            if index == 4 {
                pulsebeam_runtime::time::sleep(reorder).await;
            }
            publisher.publish_rtp(images[index].clone(), 501);
            fabric::turn(&mut service);
        }
        let mut normalized = Vec::new();
        let mut recovery = super::WholeEntry::default();
        for image in &images {
            let delivery = whole.try_receive().unwrap();
            assert_eq!(delivery.packet.position, image.position);
            if profile == Profile::H264 {
                assert_eq!(
                    recovery.observe(&delivery),
                    image.position == 105,
                    "only the complete described SPS/PPS/IDR settles refresh"
                );
            }
            if profile == Profile::Opaque {
                assert_eq!(delivery.packet.image.payload(), image.image.payload());
                let dd = proved_dd(&delivery).unwrap();
                assert_eq!(dd.qualified.descriptor.frame_dependencies.dtis.len(), 2);
            } else {
                assert!(std::ptr::eq(
                    delivery.packet.image.payload(),
                    image.image.payload()
                ));
                let dependencies = delivery.packet.image.dependencies().unwrap();
                assert_eq!(dependencies.count(), 2);
                if image.position == 100 || (profile == Profile::H264 && image.position == 104) {
                    assert!(
                        proved_dd(&delivery)
                            .unwrap()
                            .qualified
                            .descriptor
                            .attached_structure
                            .is_some()
                    );
                } else {
                    assert_ne!(
                        dependencies.bytes()[3] & 0x20,
                        0,
                        "{profile:?} at {}",
                        image.position
                    );
                }
            }
            normalized.push(delivery.packet);
        }
        assert!(whole.try_receive().is_none());

        for (sub, target, expected) in [
            (&mut low, 0, [100, 101, 103]),
            (&mut high, 1, [100, 102, 103]),
        ] {
            let first = sub.try_receive().unwrap();
            assert!(std::sync::Arc::ptr_eq(&first.packet, &normalized[0]));
            let start = Picture::start(first, 1200).unwrap();
            let (mut selected, entry) = start
                .project(DecodeTarget::new(target).unwrap(), None)
                .unwrap();
            assert_eq!(entry, [(0, 100)]);
            let mut emitted = vec![(100, 100)];
            for _ in 0..3 {
                let delivery = sub.try_receive().unwrap();
                let dd = proved_dd(&delivery).unwrap();
                let sequence = delivery.packet.position;
                let index = usize::try_from(sequence - 100).unwrap();
                assert!(std::sync::Arc::ptr_eq(&delivery.packet, &normalized[index]));
                assert_eq!(
                    dd.frame,
                    u64::from(u16::MAX - 1).saturating_add(sequence.saturating_sub(100))
                );
                assert_eq!(
                    dd.qualified.descriptor.frame_dependencies.spatial_id,
                    u8::from(spatial && sequence == 102)
                );
                selected
                    .offer(sequence, dd.frame, &dd.qualified, |kind, position, _| {
                        assert_eq!(kind, Enqueue::Continue);
                        emitted.push((sequence, position));
                        true
                    })
                    .unwrap();
            }
            assert_eq!(emitted, expected.into_iter().zip(100..).collect::<Vec<_>>());
            let channel = profile == Profile::Opaque && target == 1;
            let target = DecodeTarget::new(target).unwrap();
            let first = sub.try_receive().unwrap();
            let mut frame = if channel {
                Picture::start_unit(first, 1200)
            } else {
                Picture::start(first, 1200)
            }
            .unwrap();
            frame.continuation = Some(target);
            assert!(!frame.complete(target));
            assert!(
                frame
                    .resume(&mut selected, target, |_, _| panic!(
                        "partial frame admitted"
                    ))
                    .is_none()
            );
            let tail = sub.try_receive().unwrap();
            let expires = now
                + if channel {
                    fabric::MAX_REPAIR_LIFETIME
                } else {
                    fabric::MAX_AGE
                };
            assert!(frame.push(tail));
            assert_eq!(frame.expires, expires, "{profile:?}, channel={channel}");
            assert!(!frame.live(expires, crate::clock::unix_now()));
            assert!(frame.complete(target));
            let prior = selected.complete.highest();
            for accepted in [false, true] {
                let mut offered = false;
                let result = frame.resume(&mut selected, target, |batch, marker| {
                    assert_eq!(batch, [(0, 103), (1, 104)]);
                    assert!(marker);
                    offered = true;
                    accepted.then_some(())
                });
                assert!(offered);
                assert_eq!(result.is_some(), accepted);
                assert_eq!(selected.next_fragment, None);
                assert_eq!(
                    selected.complete.highest(),
                    if accepted { Some(65538) } else { prior }
                );
            }
            let cursor = selected.next_output;
            assert!(
                frame
                    .resume(&mut selected, target, |_, _| panic!(
                        "stale frame sent twice"
                    ))
                    .is_some(),
                "a superseded continuation must finish without requesting recovery"
            );
            assert_eq!(selected.next_output, cursor);
        }
    }
}

#[test]
fn selected_continuation_needs_the_actual_complete_reference_not_intervening_frames() {
    use pulsebeam_core::dd::{
        DecodeTargetIndication::Switch, DependencyDescriptor, FrameDependencyTemplate,
    };
    let target = DecodeTarget::new(0).unwrap();
    let selection = || Selection {
        branch: FilteredBranch::new(target, true),
        origin: 100,
        final_spatial: None,
        next_output: None,
        complete: Default::default(),
        next_fragment: None,
    };
    let mut q = Qualified {
        descriptor: DependencyDescriptor {
            start_of_frame: true,
            end_of_frame: true,
            frame_dependencies: FrameDependencyTemplate {
                dtis: [Switch, Switch].into_iter().collect(),
                ..Default::default()
            },
            ..Default::default()
        },
        active_targets: Some(3),
        structure_sequence: 100,
        structure_origin: 100,
        target_chains: Default::default(),
    };
    let mut active = selection();
    let mut incomplete = selection();
    assert_eq!(
        active.offer(100, 7, &q, |_, _, _| true).unwrap().0,
        Decision::Entered
    );
    q.descriptor.end_of_frame = false;
    incomplete.offer(100, 7, &q, |_, _, _| true).unwrap();
    q.descriptor.start_of_frame = false;
    q.descriptor.end_of_frame = true;
    let never = |_, _, _: &Qualified| panic!("unproved frame reached output");
    assert!(incomplete.offer(102, 7, &q, never).is_none());
    q.descriptor.start_of_frame = true;
    let mut retry = selection();
    retry.offer(100, 7, &q, |_, _, _| true).unwrap();
    q.descriptor.frame_dependencies.frame_diffs.push(1);
    assert_eq!(
        retry.continue_packet(101, 8, &q, |position, _| {
            assert_eq!(position, 101);
            Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::WouldBlock))
        }),
        Continuation::Retry
    );
    assert_eq!(retry.complete.highest(), Some(7));
    assert_eq!(
        retry.continue_packet(101, 8, &q, |position, _| {
            assert_eq!(position, 101);
            Ok(())
        }),
        Continuation::Done
    );
    assert_eq!(retry.complete.highest(), Some(8));
    assert_eq!(
        retry.continue_packet(101, 8, &q, |_, _| panic!("duplicate")),
        Continuation::Done
    );
    assert_eq!(
        active.continue_packet(101, 8, &q, |_, _| Err(AdmissionError::Rtc(
            pulsebeam_rtc::WriteError::InvalidRtp
        ))),
        Continuation::Loss
    );
    assert_eq!(
        active.continue_packet(102, 9, &q, |_, _| panic!("missing reference")),
        Continuation::Loss
    );
    q.descriptor.frame_dependencies.frame_diffs[0] = 2;
    q.active_targets = None;
    assert!(incomplete.offer(103, 9, &q, never).is_none());
    assert!(selection().offer(103, 9, &q, never).is_none());
    let (decision, position) = active
        .offer(103, 9, &q, |kind, _, evidence| {
            assert_eq!(kind, Enqueue::Continue);
            assert_eq!(evidence.active_targets, Some(1));
            true
        })
        .unwrap();
    assert_eq!(decision, Decision::Admitted);
    assert_eq!(position, 101);
    assert_eq!(q.active_targets, None);
    q.active_targets = Some(0);
    // Frame 8 is still missing, but that must not hide the suspension.
    q.descriptor.frame_dependencies.frame_diffs[0] = 2;
    assert_eq!(
        active.offer(104, 10, &q, never).unwrap().0,
        Decision::Suspended
    );
    q.active_targets = None;
    assert!(active.offer(106, 11, &q, never).is_none());
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn wan_av1_entry_waits_for_the_selected_picture_end() {
    use crate::{
        entity::ConnectionId,
        fabric::Emission,
        fabric::subscriber::Subscriber,
        fabric::{self, Packet},
    };
    use pulsebeam_core::{
        dd::{
            DecodeTargetIndication::{NotPresent, Switch},
            DependencyDescriptor, DependencyDescriptorWriter, FrameDependencyTemplate,
            TemplateDependencyStructure,
        },
        fabric::{Extension, ExtensionKind, Header, OwnedPacket, Profile},
        identity::TrackKind,
    };

    let publication =
        crate::entity::fixture_publication(ConnectionId::new(), TrackKind::Video, "layers");
    let mut control = fabric::Control::new();
    let mut spawned = control.capture_publication_actor();
    let kind = ExtensionKind::DependencyDescriptor;
    let import = fabric::Import::new(
        &control,
        publication,
        Emission::new(Profile::Av1, &[kind])
            .unwrap()
            .with_required_av1_dd()
            .unwrap(),
        std::num::NonZeroU64::MIN,
        None,
    )
    .unwrap();
    let publisher = import.publisher();
    let mut service =
        pulsebeam_runtime::rt::ManagedService::without_socket(spawned.try_recv().unwrap());
    let receiver = ConnectionId::new();
    let (sink, mut sub) = control.subscriber(receiver, None).unwrap();
    let _binding = control
        .try_install(
            &publisher.source(),
            &sink,
            Subscriber::new(receiver, publication),
        )
        .unwrap();
    let base = FrameDependencyTemplate {
        dtis: [Switch, Switch].into_iter().collect(),
        ..Default::default()
    };
    let upper = FrameDependencyTemplate {
        spatial_id: 1,
        dtis: [NotPresent, Switch].into_iter().collect(),
        frame_diffs: [1].into_iter().collect(),
        ..Default::default()
    };
    let structure = TemplateDependencyStructure {
        decode_target_count: 2,
        templates: [base.clone(), upper.clone()].into_iter().collect(),
        ..Default::default()
    };
    let mut writer = DependencyDescriptorWriter::new();
    let mut publish = |index: u8, frame_dependencies| {
        let now = Instant::now();
        let sequence = 100 + u32::from(index);
        let mut raw = [0; pulsebeam_core::dd::MAX_DD_LEN];
        let mut descriptor = DependencyDescriptor {
            start_of_frame: !matches!(index, 3 | 4),
            end_of_frame: !matches!(index, 2 | 3),
            template_id: u8::from(index == 1),
            frame_number: match index {
                0 => 10,
                1 => 11,
                2..=4 => 12,
                _ => u16::from(index) + 8,
            },
            attached_structure: matches!(index, 0 | 2).then(|| Box::new(structure.clone())),
            frame_dependencies,
            ..Default::default()
        };
        descriptor.fields.set_custom_dtis(true);
        descriptor.fields.set_custom_fdiffs(index > 4);
        let size = writer.write(&descriptor, &mut raw).unwrap();
        let packet = OwnedPacket::new(
            Header {
                profile: Profile::Av1,
                marker: index == 1 || index >= 4,
                position: sequence.into(),
                timestamp: u32::from(descriptor.frame_number.max(11) - 8) * 3000,
            },
            &[Extension {
                kind,
                value: &raw[..size],
            }],
            bytes::Bytes::from_static(match index {
                0 => &[
                    0x28, 11, 8, 0, 0, 0, 44, 196, 255, 103, 0, 96, 2, 0x30, 0x10,
                ],
                1 => &[0x10, 0x34, 0x08, 0x10],
                2 => &[0x18, 8, 0, 0, 0, 44, 196, 255, 103, 0, 96, 2],
                3 => &[0x50, 0x30, 0x10],
                4 => &[0x90, 0],
                _ => &[0x10, 0x30, 0x30],
            }),
        )
        .unwrap()
        .with_target_count(2)
        .unwrap();
        publisher.publish(Packet::member(packet, sequence.into(), now).into());
    };
    let low = DecodeTarget::new(0).unwrap();
    let high = DecodeTarget::new(1).unwrap();
    publish(0, base.clone());
    fabric::turn(&mut service);
    let mut picture = Picture::start(sub.try_receive().unwrap(), 1200).unwrap();
    assert!(picture.complete(low));
    assert_eq!(picture.project(low, None).unwrap().1, [(0, 100)]);
    assert!(!picture.complete(high));
    publish(1, upper);
    fabric::turn(&mut service);
    assert!(picture.push(sub.try_receive().unwrap()));
    assert!(picture.complete(high));
    assert_eq!(picture.project(high, None).unwrap().1, [(0, 100), (1, 101)]);
    assert_eq!(picture.project(low, None).unwrap().1, [(0, 100)]);

    let (mut active, _) = picture.project(low, None).unwrap();
    let mut selector = Selector::new(None);
    assert_eq!(
        selector.demand(high, None, |_| true).projection.mask(),
        u32::MAX
    );
    selector.observe(&picture.packets[0]).unwrap();
    let unknown = DecodeTarget::new(2).unwrap();
    assert_eq!(
        selector.demand(unknown, None, |_| true).projection.mask(),
        u32::MAX
    );
    selector.active = Some(active);
    let demand = |bridge| selector.demand(high, None, |target| bridge && target == low.index());
    assert_eq!(demand(true).projection.mask(), 0b11);
    assert_eq!(demand(false).projection.mask(), 0b10);
    active = selector.active.take().unwrap();
    publish(2, base.clone());
    fabric::turn(&mut service);
    let mut pending = Picture::start(sub.try_receive().unwrap(), 1200).unwrap();
    pending.continuation = Some(low);
    publish(4, base.clone());
    fabric::turn(&mut service);
    assert!(sub.try_receive().is_none());
    pulsebeam_runtime::time::sleep(crate::fabric::REORDER_WAIT).await;
    fabric::turn(&mut service);
    assert!(pending.push(sub.try_receive().unwrap()));
    assert!(!pending.complete(low));
    let deadline = pending.expires;
    // A marked picture with a missing interior packet still owns its turn
    // when a dependent picture reaches the whole-stream output.
    let key = VideoOutput::Rtp(crate::media::Mid::new("v").unwrap());
    let mut pictures = std::collections::BTreeMap::from([(key, pending)]);
    let mut dependent = base.clone();
    dependent.frame_diffs.push(1);
    publish(5, dependent);
    fabric::turn(&mut service);
    let successor = WholeAv1::deliver(&mut pictures, key, sub.try_receive().unwrap(), |_| {
        panic!("successor displaced repairable picture")
    })
    .unwrap();
    assert_eq!(pictures[&key].expires, deadline);
    publish(3, base.clone());
    fabric::turn(&mut service);
    let repair = sub.try_receive().unwrap();
    assert!(repair.fills_hole);
    assert!(
        WholeAv1::deliver(&mut pictures, key, repair, |head| {
            assert!(head.contiguous());
            true
        })
        .is_none()
    );
    let mut pending = pictures.remove(&key).unwrap();
    assert!(pending.expires <= deadline);
    assert!(pending.complete(low));
    pending
        .resume(&mut active, low, |batch, marker| {
            assert!(marker);
            assert_eq!(batch, [(0, 101), (1, 102), (2, 103)]);
            Some(())
        })
        .unwrap();
    // The same repaired picture can bootstrap a cold receiver. Only its
    // first packet proves the active target; a gap erased inherited activity.
    use pulsebeam_core::dd::DependencyDescriptorReader;
    use pulsebeam_endpoint::client::egress::Projection;
    use pulsebeam_endpoint::client::timeline::Timeline;
    pending.continuation = None;
    let (_, projected) = pending.project(low, None).unwrap();
    let mut projection = Projection::new(Timeline::new(500, 1500, 90_000, 64).unwrap());
    projection.require_descriptors(42);
    let mut reader = DependencyDescriptorReader::new();
    assert_eq!(projected.len(), 3);
    let mut activity = super::UnitActivity::default();
    for (index, position) in projected {
        let delivery = &pending.packets[index];
        if index == 1 {
            let mut gap = activity;
            let tail = gap.project(&pending.packets[2], true).unwrap();
            assert_eq!(tail.dd.unwrap().1.active_targets, None);
        }
        let whole = activity.project(delivery, true).unwrap().dd.unwrap().1;
        assert_eq!(whole.active_targets, Some(3));
        assert_eq!(whole.structure_sequence, 102);
        let dd = proved_dd(delivery).unwrap();
        let end = index == 2;
        if end {
            assert_eq!(dd.qualified.active_targets, None);
            selector.observe(delivery).unwrap();
            assert_eq!(
                selector.demand(low, None, |_| false).projection.mask(),
                1,
                "an activity gap must not restart whole demand"
            );
            let cold = evidence(
                delivery,
                (dd.frame, &dd.qualified),
                high.index(),
                position,
                true,
                true,
            );
            assert_eq!(cold.dd.unwrap().1.active_targets, None);
        }
        let output = evidence(
            delivery,
            (dd.frame, &dd.qualified),
            low.index(),
            position,
            end,
            index == 0,
        );
        admit_channel(
            &mut projection,
            delivery,
            output,
            Instant::now(),
            0,
            |packet| {
                let descriptor = reader.read(packet.descriptor.unwrap()).unwrap();
                assert_eq!(reader.active_decode_targets(), 1);
                assert_eq!(descriptor.frame_number, 42);
                assert_eq!(descriptor.start_of_frame, index == 0);
                assert_eq!(descriptor.end_of_frame, end);
                assert_eq!(packet.marker, end);
                Ok(())
            },
        )
        .unwrap();
    }
    publish(3, base.clone());
    fabric::turn(&mut service);
    assert!(sub.try_receive().is_none());

    let mut whole = WholeAv1::default();
    assert_eq!(whole.verify(&picture, MAIN), Some((true, vec![10, 11])));
    let (entry, frames) = whole.verify(&pending, MAIN).unwrap();
    assert_eq!(frames, [12]);
    whole.commit(104, 3, entry, frames);
    assert!(
        WholeAv1::deliver(&mut pictures, key, successor, |picture| {
            assert_eq!(whole.verify(picture, MAIN), Some((false, vec![13])));
            false
        })
        .is_none()
    );
    assert!(pictures.is_empty());
    // Frame 14 references 12, not the uncommitted 13. Frame 16 needs
    // missing 15. Withholding it must not erase 14 as a reference for 17.
    let mut next = 3;
    for (index, diff, usable) in [(6, 2, true), (8, 1, false), (9, 3, true)] {
        let mut delta = base.clone();
        delta.frame_diffs.push(diff);
        publish(index, delta);
        fabric::turn(&mut service);
        pulsebeam_runtime::time::sleep(crate::fabric::REORDER_WAIT).await;
        fabric::turn(&mut service);
        let candidate = Picture::start(sub.try_receive().unwrap(), 1200).unwrap();
        let verified = whole.verify(&candidate, MAIN);
        assert_eq!(verified.is_some(), usable);
        if let Some((entry, frames)) = verified {
            assert!(!entry);
            next += 1;
            whole.commit(100 + u64::from(index), next, entry, frames);
        }
    }
}
