use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    num::NonZeroU64,
    ops::Bound::{self, Excluded, Included, Unbounded},
    task::{Context, Waker},
};

use pulsebeam_core::dd::output::Mode;
use pulsebeam_rtc::MediaScope;
use pulsebeam_runtime::time::Instant;

use crate::{
    entity::PublicationKey,
    fabric::{Delivery, InstallState, Match, Sink, Subscriber},
    media::Mid,
};
use pulsebeam_endpoint::client::egress::{AdmissionError, OutputEvidence, Projection};

use super::downstream::VideoOutput;

mod base;
mod selected;

use base::BaseTimeline;
pub(super) use selected::{Selector, WholeAv1};

// Retry at most one batch alongside the next fresh batch, across all outputs.
pub(in crate::participant) const DELIVERY_BATCH: usize = 8;

pub(super) struct Inbox {
    pub(super) sink: Sink,
    subscriber: Subscriber,
    bindings: BTreeMap<NonZeroU64, Binding>,
    // A grant can outlive every source installation, including an imported actor.
    contexts: BTreeMap<(PublicationKey, Option<u64>), Reception>,
    independent: BTreeSet<NonZeroU64>,
    sweep: Option<(Bound<NonZeroU64>, NonZeroU64)>,
    held: VecDeque<Deferred>,
    pictures: BTreeMap<VideoOutput, selected::Picture>,
    wake: Waker,
}

struct Deferred {
    output: VideoOutput,
    delivery: Delivery,
    until: Instant,
}

fn ready_for_admission(
    delivery: &Delivery,
    binding: Option<&Binding>,
    held: &VecDeque<Deferred>,
    pictures: &BTreeMap<VideoOutput, selected::Picture>,
) -> bool {
    if delivery.authority.grant().imported() && binding.is_none_or(|b| !b.reported) {
        return false;
    }
    // Keep fragments behind a blocked record in the bounded input queue,
    // not the short writer retry list. An interior repair can unblock it.
    !matches!(binding.map(|b| &b.output), Some(Output::Sctp { .. }))
        || !held.iter().any(|h| {
            h.delivery.authority.id() == delivery.authority.id()
                && (delivery.dd.is_some() || h.delivery.dd.is_some())
                && !pictures
                    .get(&h.output)
                    .is_some_and(|p| p.can_repair(delivery))
        })
}

struct Reception {
    grant: crate::fabric::subscriber::Subscriber,
    // WHEP's grant is its receiving instance. Native references can instead
    // be disabled and re-enabled without releasing the receiver.
    whep: Option<Box<Admission>>,
    pictures: Option<Box<super::transport::PictureOutput>>,
}

#[derive(Default)]
pub(super) struct Admission {
    originals: pulsebeam_core::rtp_window::Receipts<64>,
    h264: pulsebeam_core::h264::ReceiverConfiguration,
}

impl Admission {
    pub(super) fn stopped(&self) -> bool {
        self.h264.stopped()
    }
}

#[derive(Default)]
pub(super) struct WholeEntry {
    descriptor: Option<(u64, u64)>,
    h264: pulsebeam_core::h264::RefreshEntry,
}

pub(super) struct Binding {
    pub(super) authority: Match,
    pub(super) output: Output,
    pub(super) reported: bool,
    pub(super) dependency_descriptors: bool,
    pub(super) selected: Option<Selector>,
    pub(super) whole_entry: WholeEntry,
    pub(super) whole_av1: Option<Box<WholeAv1>>,
    pub(super) base: Option<BaseTimeline>,
    pub(super) units: Option<Box<CommittedUnits>>,
}

// A queued RTP unit may be used by later writes in the same FIFO, but
// a refused handoff invalidates it and the unsent suffix, not the prefix.
#[derive(Default)]
pub(super) struct CommittedUnits {
    older: pulsebeam_core::rtp_window::Receipts<64>,
    recent: VecDeque<UnitRange>,
    activity: UnitActivity,
}

// Only a contiguous prefix of one structure can restore the inherited mask
// lost at a gap. Stage this alongside the client projection until admission.
#[derive(Clone, Copy, Default)]
struct UnitActivity {
    next: Option<u64>,
    origin: u64,
    attachment: u64,
    mask: Option<u32>,
}

impl UnitActivity {
    fn observe(&mut self, position: u64, evidence: &pulsebeam_core::dd::evidence::Qualified) {
        if self.next != Some(position) || self.origin != evidence.structure_origin {
            self.mask = None;
            self.attachment = evidence.structure_sequence;
        }
        self.next = position.checked_add(1);
        self.origin = evidence.structure_origin;
        // A late normalized fragment can name an earlier identical announcement.
        self.attachment = self.attachment.max(evidence.structure_sequence);
        self.mask = evidence.active_targets.or(self.mask);
    }

    fn project(&mut self, delivery: &Delivery, descriptors: bool) -> Option<OutputEvidence> {
        let mut output = whole(delivery, descriptors)?;
        if let Some((_, evidence)) = &mut output.dd {
            self.observe(delivery.packet.position, evidence);
            evidence.structure_sequence = self.attachment;
            evidence.active_targets = self.mask;
        }
        Some(output)
    }
}

struct UnitRange {
    frame: u64,
    first: u64,
    last: u64,
}

impl CommittedUnits {
    fn highest(&self) -> Option<u64> {
        self.recent
            .back()
            .map(|unit| unit.frame)
            .or_else(|| self.older.highest())
    }

    fn record(&mut self, output: &Output, frame: u64, first: u64, last: u64) {
        match output {
            Output::Sctp { .. } => {
                self.older.record(frame);
            }
            Output::Media { .. } => self.queue(UnitRange { frame, first, last }),
        }
    }

    fn queue(&mut self, range: UnitRange) {
        // Bound rollback metadata even if the client queue holds more
        // than one full batch. Older failures require reacquisition.
        if self.recent.len() == pulsebeam_rtc::RtcConnection::MAX_RTP_ADMISSION_BATCH
            && let Some(unit) = self.recent.pop_front()
        {
            self.older.record(unit.frame);
        }
        self.recent.push_back(range);
    }

    fn abandon(&mut self, position: Option<u64>) {
        self.activity = UnitActivity::default();
        let high = self.highest();
        if let Some(index) = position.and_then(|n| {
            self.recent
                .iter()
                .position(|unit| (unit.first..=unit.last).contains(&n))
        }) {
            for unit in self.recent.drain(..index) {
                self.older.record(unit.frame);
            }
        } else {
            self.older = Default::default();
        }
        self.recent.clear();
        // A refusal cannot reopen earlier frame numbers.
        if let Some(high) = high {
            self.older.advance(high);
        }
    }

    fn contains(&self, frame: u64) -> bool {
        use pulsebeam_core::rtp_window::Repeated;
        self.recent
            .binary_search_by_key(&frame, |unit| unit.frame)
            .is_ok()
            || self.older.check(frame) == Err(Repeated::Duplicate)
    }

    fn permits(&self, delivery: &Delivery) -> bool {
        let Some(dd) = &delivery.dd else {
            return !delivery.packet.image.extensions().any(|ext| {
                ext.kind == pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor
            });
        };
        if dd.proof.is_contradicted() || self.highest().is_some_and(|high| dd.frame <= high) {
            return false;
        }
        references_present(dd, |frame| self.contains(frame))
    }
}

fn references_present(dd: &crate::fabric::Dd, has: impl Fn(u64) -> bool) -> bool {
    use pulsebeam_core::dd::{DecodeTargetIndication, evidence::dependencies_satisfied};
    let deps = &dd.qualified.descriptor.frame_dependencies;
    deps.dtis.iter().enumerate().all(|(target, dti)| {
        *dti == DecodeTargetIndication::NotPresent
            || dependencies_satisfied(deps, &dd.qualified.target_chains, target, |diff| {
                dd.frame.checked_sub(u64::from(diff)).is_some_and(&has)
            })
    })
}

#[test]
fn refused_fragment_cuts_at_its_unit_and_unknown_ranges_fail_closed() {
    let mut units = CommittedUnits::default();
    let limit = pulsebeam_rtc::RtcConnection::MAX_RTP_ADMISSION_BATCH;
    for i in 0..=limit {
        let frame = u64::try_from(i).unwrap();
        units.queue(UnitRange {
            frame,
            first: frame * 3,
            last: frame * 3 + 2,
        });
    }
    assert_eq!(units.recent.len(), limit);
    let high = u64::try_from(limit).unwrap();
    units.abandon(Some(7));
    assert_eq!(units.highest(), Some(high));
    assert!(units.contains(0) && units.contains(1));
    assert!(!units.contains(2) && !units.contains(high));
    units.abandon(None);
    assert_eq!(units.highest(), Some(high));
    assert!(!units.contains(0) && !units.contains(1));
}

impl WholeEntry {
    // This only settles refresh retries after admission. Never hold direct
    // packets waiting for the marker or for a dependency descriptor.
    fn observe(&mut self, delivery: &Delivery) -> bool {
        use pulsebeam_core::fabric::{ExtensionKind, Profile};
        let packet = &delivery.packet;
        let image = &packet.image;
        let header = image.header();
        let pending = self.descriptor.take();
        if let Some(dd) = &delivery.dd {
            let descriptor = &dd.qualified.descriptor;
            let contiguous = if descriptor.start_of_frame {
                self.h264 = Default::default();
                descriptor.attached_structure.is_some()
            } else {
                pending == Some((dd.frame, packet.position))
            };
            if !contiguous
                || dd.proof.is_contradicted()
                || !descriptor.frame_dependencies.frame_diffs.is_empty()
                || descriptor.end_of_frame != header.marker
            {
                self.h264 = Default::default();
                return false;
            }
            if !header.marker {
                self.descriptor = packet.position.checked_add(1).map(|next| (dd.frame, next));
            }
            if header.profile != Profile::H264 {
                return header.marker;
            }
        } else {
            if header.profile != Profile::H264 {
                return false;
            }
            if pending.is_some() {
                self.h264 = Default::default();
            }
            if image
                .extensions()
                .any(|ext| ext.kind == ExtensionKind::DependencyDescriptor)
            {
                self.h264 = Default::default();
                return false;
            }
        }
        self.h264.observe(
            packet.position,
            header.timestamp,
            header.marker,
            image.payload(),
        )
    }
}

pub(super) enum Output {
    Media {
        mid: Mid,
        sender: pulsebeam_rtc::SenderId,
        codec: pulsebeam_rtc::CodecProfile,
    },
    Sctp {
        writer: pulsebeam_rtc::RtpDataChannel,
        projection: Box<Projection>,
    },
}

impl Output {
    fn av1_limits(&self) -> Option<pulsebeam_core::media::av1::Configuration> {
        match self {
            Self::Media {
                codec:
                    pulsebeam_rtc::CodecProfile::Av1 {
                        profile,
                        level_idx,
                        tier,
                    },
                ..
            } => Some(pulsebeam_core::media::av1::Configuration {
                profile: *profile,
                level_idx: *level_idx,
                tier: *tier,
            }),
            _ => None,
        }
    }

    pub(super) fn key(&self) -> VideoOutput {
        match self {
            Self::Media { mid, .. } => VideoOutput::Rtp(*mid),
            Self::Sctp { writer, .. } => VideoOutput::Sctp(writer.installation().channel()),
        }
    }

    fn admit(
        &mut self,
        owner: &mut super::Connection,
        delivery: &Delivery,
        output: OutputEvidence,
        now: Instant,
        unix_now: u64,
    ) -> Result<(), AdmissionError> {
        let position = delivery.packet.position;
        match self {
            Output::Media { mid, sender, .. } => {
                if owner.direct_sender(*mid, *sender).is_none() {
                    return Err(AdmissionError::Rtc(
                        pulsebeam_rtc::WriteError::UnknownStream,
                    ));
                }
                owner.queue_bound_fabric_rtp(
                    *mid,
                    scope(delivery.authority.id()),
                    (position, &delivery.packet.image, output),
                    now,
                )?;
                #[cfg(feature = "sim")]
                crate::sim_metrics::wan_repair::rtc_enqueued(&delivery.packet);
                Ok(())
            }
            Output::Sctp { writer, projection } => {
                admit_channel(projection, delivery, output, now, unix_now, |packet| {
                    owner.submit_direct_channel(*writer, packet, now)
                })
            }
        }
    }

    pub(super) fn same_installation(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Media {
                    sender: a,
                    codec: c,
                    ..
                },
                Self::Media {
                    sender: b,
                    codec: d,
                    ..
                },
            ) => a == b && c == d,
            (Self::Sctp { writer: a, .. }, Self::Sctp { writer: b, .. }) => a == b,
            _ => false,
        }
    }
}

pub(super) fn whole(delivery: &Delivery, dependency_descriptors: bool) -> Option<OutputEvidence> {
    let dd = if dependency_descriptors {
        if delivery
            .dd
            .as_ref()
            .is_some_and(|dd| dd.proof.is_contradicted())
        {
            return None;
        }
        delivery
            .dd
            .as_ref()
            .map(|dd| (dd.frame, dd.qualified.clone()))
    } else {
        None
    };
    let image = delivery.packet.image.as_view();
    Some(OutputEvidence {
        mode: Mode::Whole,
        entry: false,
        reset_after: None,
        dd,
        output_position: delivery.packet.position,
        marker: image.header().marker,
    })
}

pub(super) fn admit_channel(
    projection: &mut Projection,
    delivery: &Delivery,
    evidence: OutputEvidence,
    now: Instant,
    unix_now: u64,
    mut submit: impl FnMut(pulsebeam_rtc::ChannelPacket<'_>) -> Result<(), pulsebeam_rtc::WriteError>,
) -> Result<(), AdmissionError> {
    let image = &delivery.packet.image;
    let grant = delivery.authority.grant();
    // Whole DATA projects N from the same publication across route changes.
    // Only the current Match authorizes the write, not this timeline key.
    let timeline_source = if grant.imported() && matches!(evidence.mode, Mode::Whole) {
        let id = u128::from_be_bytes(*grant.publication().as_bytes());
        MediaScope::new(
            std::num::NonZeroU128::new(id)
                .ok_or(AdmissionError::Rtc(pulsebeam_rtc::WriteError::InvalidState))?,
        )
    } else {
        scope(delivery.authority.id())
    };
    projection.admit(
        now.into(),
        timeline_source,
        pulsebeam_endpoint::client::timeline::Progress::Sctp,
        image.header().timestamp,
        &evidence,
        |layout| {
            if !delivery.authority.is_live_at(unix_now) || !delivery.packet.usable(now) {
                return Err(pulsebeam_rtc::WriteError::InvalidState);
            }
            let [lo, hi, ..] = layout.output.sequence.to_le_bytes();
            submit(pulsebeam_rtc::ChannelPacket {
                sequence: u16::from_le_bytes([lo, hi]),
                timestamp: layout.output.timestamp,
                marker: layout.marker,
                payload: image.payload(),
                descriptor: layout.dd,
                capture_time: image
                    .extensions()
                    .find(|ext| {
                        ext.kind == pulsebeam_core::fabric::ExtensionKind::AbsoluteCaptureTime
                    })
                    .map(|ext| ext.value),
            })
        },
    )
}

impl Inbox {
    pub(super) fn new(sink: Sink, subscriber: Subscriber, wake: Waker) -> Self {
        Self {
            sink,
            subscriber,
            bindings: BTreeMap::new(),
            contexts: BTreeMap::new(),
            independent: BTreeSet::new(),
            sweep: None,
            held: VecDeque::new(),
            pictures: BTreeMap::new(),
            wake,
        }
    }

    pub(super) fn incompatible(&self, grant: &crate::fabric::subscriber::Subscriber) -> bool {
        self.contexts
            .get(&(grant.publication(), grant.target().receiver))
            .filter(|context| context.grant.same_grant(grant))
            .and_then(|context| context.whep.as_deref())
            .is_some_and(Admission::stopped)
    }

    pub(super) fn grant_match(
        &self,
        grant: &crate::fabric::subscriber::Subscriber,
    ) -> Option<Match> {
        self.bindings
            .values()
            .find(|binding| binding.authority.grant().belongs_to(grant))
            .map(|binding| binding.authority.clone())
    }

    pub(super) fn binding(
        &self,
        publication: PublicationKey,
        receiver: Option<u64>,
        encoding: Option<pulsebeam_endpoint::client::ingress::RtpSourceEncoding>,
    ) -> Option<&Binding> {
        self.bindings.values().find(|binding| {
            let grant = binding.authority.grant();
            grant.publication() == publication
                && grant.target().receiver == receiver
                && binding
                    .selected
                    .as_ref()
                    .and_then(|selector| selector.encoding)
                    == encoding
        })
    }

    pub(super) fn publish_viewers(&self, owner: &super::Connection, unix_now: u64) {
        for binding in self
            .bindings
            .values()
            .filter(|binding| binding.authority.samples_viewer())
        {
            binding
                .authority
                .publish_viewer(owner.viewer_projection(binding, unix_now));
        }
    }

    pub(super) fn refresh_match(
        &self,
        output: VideoOutput,
        (publication, selector): crate::track::StreamId,
        unix_now: u64,
    ) -> Option<&Match> {
        let mut matches = self.bindings.values().filter(|binding| {
            binding.output.key() == output
                && binding.authority.grant().publication() == publication
                && binding.authority.is_live_at(unix_now)
                && binding
                    .selected
                    .as_ref()
                    .and_then(|selection| selection.encoding)
                    .is_none_or(|encoding| {
                        selector == crate::track::SourceEncoding::Rid(None)
                            || selector.matches(encoding.primary, encoding.rid)
                    })
        });
        let binding = matches.next()?;
        matches.next().is_none().then_some(&binding.authority)
    }

    pub(super) fn retire_context(&mut self, grant: &crate::fabric::subscriber::Subscriber) {
        let key = (grant.publication(), grant.target().receiver);
        if !grant.is_live()
            && self
                .contexts
                .get(&key)
                .is_some_and(|c| c.grant.same_grant(grant))
        {
            self.contexts.remove(&key);
        }
    }

    pub(super) fn install(
        &mut self,
        binding: Binding,
        driver: &mut super::transport::RtcDriver,
        picture_primary: Option<u32>,
    ) -> bool {
        let grant = binding.authority.grant();
        let key = (grant.publication(), grant.target().receiver);
        if self
            .contexts
            .get(&key)
            .is_none_or(|old| !old.grant.is_live())
        {
            self.contexts.insert(
                key,
                Reception {
                    grant: grant.clone(),
                    whep: grant.target().receiver.is_none().then(Box::default),
                    pictures: None,
                },
            );
        }
        let id = binding.authority.id();
        let Some(context) = self
            .contexts
            .get_mut(&key)
            .filter(|c| c.grant.same_grant(grant))
        else {
            binding.authority.revoke();
            return false;
        };
        if let Some(primary) = picture_primary {
            let Output::Media {
                mid, sender, codec, ..
            } = &binding.output
            else {
                binding.authority.revoke();
                return false;
            };
            if let Some(output) = &mut context.pictures {
                if !output.rebind(driver, *sender, *codec, scope(id)) {
                    binding.authority.revoke();
                    return false;
                }
            } else {
                let Some(output) = super::transport::PictureOutput::bind(
                    driver,
                    *mid,
                    primary,
                    *codec,
                    scope(id),
                    grant.connection(),
                ) else {
                    binding.authority.revoke();
                    return false;
                };
                context.pictures = Some(output);
            }
            self.independent.insert(id);
        } else if context.pictures.is_some() {
            binding.authority.revoke();
            return false;
        }
        // The publication worker can activate an import before this
        // endpoint receives it. A prior sweep may have consumed that wake.
        if grant.imported() {
            self.sink.changed();
        }
        self.bindings.insert(id, binding);
        true
    }

    fn start_sweep(&mut self) {
        if self.sink.take_changes() {
            self.sweep = self
                .bindings
                .last_key_value()
                .map(|(&end, _)| (Unbounded, end));
        }
    }

    pub(super) fn settled(&mut self) -> Vec<Match> {
        const BATCH: usize = 32;
        let mut settled = Vec::new();
        if self.sweep.is_none() {
            self.start_sweep();
        }
        let Some((next, end)) = self.sweep.take() else {
            return settled;
        };
        // Freeze the frontier so continuous installs cannot starve earlier losses.
        let mut range = self.bindings.range_mut((next, Included(end)));
        for (&id, binding) in range.by_ref().take(BATCH) {
            self.sweep = Some((Excluded(id), end));
            if binding.authority.install_state() == InstallState::Pending {
                continue;
            }
            if !binding.reported || !binding.authority.is_live() {
                binding.reported = true;
                settled.push(binding.authority.clone());
            }
        }
        if range.next().is_none() {
            self.sweep = None;
            self.start_sweep();
        }
        if self.sweep.is_some() {
            self.wake.wake_by_ref();
        }
        settled
    }

    pub(super) fn reset_dependencies(
        &mut self,
        event: &pulsebeam_rtc::Event,
        now: Instant,
    ) -> Option<MediaScope> {
        use pulsebeam_rtc::Event;
        let (failed, requested) = match *event {
            Event::ScopedKeyframeRequested {
                scope,
                kind,
                last_primary,
            } => (scope, Some((kind, last_primary))),
            Event::ScopedPrimaryLost { scope, .. } => (scope, None),
            _ => return None,
        };
        let id = direct_id(failed)?;
        let binding = self.bindings.get_mut(&id)?;
        if self.independent.contains(&id) {
            let grant = binding.authority.grant();
            let pictures = self
                .contexts
                .get_mut(&(grant.publication(), grant.target().receiver))?
                .pictures
                .as_mut()?;
            // Settlement already interrupts a partial AU. Report only a live
            // writer refusal in the same chain, never interrupt its successor.
            if let Event::ScopedPrimaryLost {
                refused_continuation: Some(sequence),
                ..
            } = *event
            {
                if failed.expires().is_some_and(|end| now.into_std() < end)
                    && let Some(chain) = pictures.chain_for(sequence)
                {
                    binding
                        .authority
                        .request_picture(pulsebeam_rtc::PictureRequest::Pli, Some(chain));
                }
                return None;
            }
            let (kind, last_primary) = requested?;
            let chain = pictures.feedback(now, kind, last_primary)?;
            binding.authority.request_picture(kind, Some(chain));
            return (kind == pulsebeam_rtc::PictureRequest::Pli).then(|| scope(id));
        }
        if let Some((kind, _)) = requested {
            binding.authority.request_picture(kind, None);
            if kind == pulsebeam_rtc::PictureRequest::Fir {
                return None;
            }
        } else if binding.selected.is_some() || binding.whole_av1.is_some() {
            binding.authority.request_loss();
        }
        if let Some(selector) = &mut binding.selected {
            selector.lose_context();
        } else if let Some(av1) = &mut binding.whole_av1 {
            av1.abandon();
        } else {
            // A refused primary invalidates queued dependencies, not the
            // consumer's admission history. No DD means no such dependencies.
            let units = binding.units.as_mut()?;
            units.highest()?;
            units.abandon(failed.source_position());
        }
        let key = binding.output.key();
        self.remove_picture(key, id);
        Some(scope(id))
    }

    pub(super) fn revoke(&mut self, id: NonZeroU64) -> Option<(MediaScope, Output)> {
        let binding = self.bindings.remove(&id)?;
        self.independent.remove(&id);
        binding.authority.revoke();
        self.subscriber.discard_pending(id);
        self.held.retain(|held| held.delivery.authority.id() != id);
        self.remove_picture(binding.output.key(), id);
        Some((scope(id), binding.output))
    }

    fn remove_picture(&mut self, key: VideoOutput, id: NonZeroU64) {
        if self
            .pictures
            .get(&key)
            .is_some_and(|picture| picture.authority == id)
        {
            self.pictures.remove(&key);
        }
    }

    pub(super) fn authority(&self, scope: MediaScope) -> Option<&Match> {
        if scope.provenance().is_some() {
            return None;
        }
        Some(&self.bindings.get(&direct_id(scope)?)?.authority)
    }
    pub(super) fn request_repair(&self, miss: pulsebeam_rtc::RepairMiss) {
        let Some(authority) = self.authority(miss.scope()) else {
            return;
        };
        let repair = crate::fabric::ViewerRepair {
            miss,
            authority: authority.clone(),
            sink: self.sink.clone(),
        };
        if let Some(position) = miss.scope().source_position() {
            authority.source().request_repair(position, repair);
        }
    }

    pub(super) fn permit(&self, scope: MediaScope) -> Option<crate::fabric::WritePermit> {
        let authority = self.authority(scope)?;
        Some(crate::fabric::WritePermit {
            authority: authority.clone(),
            expires: scope.expires(),
        })
    }

    pub(super) fn drain(
        &mut self,
        now: Instant,
        unix_now: u64,
        owner: &mut super::Connection,
    ) -> Option<Instant> {
        for &id in &self.independent {
            let Some(binding) = self.bindings.get(&id) else {
                continue;
            };
            let grant = binding.authority.grant();
            if let Some(pictures) = self
                .contexts
                .get_mut(&(grant.publication(), grant.target().receiver))
                .and_then(|c| c.pictures.as_mut())
                && binding.authority.is_live_at(unix_now)
                && !owner.select_pictures(binding, pictures, now)
            {
                binding.authority.revoke();
            }
        }
        self.pictures.retain(|key, picture| {
            if !picture.live(now, unix_now) {
                return false;
            }
            let Some(binding) = self.bindings.get_mut(&picture.authority) else {
                return false;
            };
            if binding.output.key() != *key || !owner.direct_native_rtp_active(&binding.authority) {
                return false;
            }
            if let Some(av1) = &mut binding.whole_av1 {
                return av1.retry(
                    owner,
                    &mut binding.output,
                    picture,
                    binding.dependency_descriptors,
                    now,
                    unix_now,
                );
            }
            if let Some(units) = &mut binding.units {
                return picture.retry_unit(owner, &mut binding.output, units, now, unix_now);
            }
            let Some(selector) = &mut binding.selected else {
                return false;
            };
            selected::retry_picture(owner, &mut binding.output, selector, picture, now, unix_now)
        });
        // Visit admitted retries once. Pending deliveries share the fresh budget
        // and precede newer arrivals, preserving order within each binding.
        self.subscriber.expire_pending(now, unix_now);
        let mut retries = self.held.len();
        for _ in 0..retries.saturating_add(DELIVERY_BATCH) {
            let retry = retries != 0;
            let next = if retry {
                retries = retries.saturating_sub(1);
                self.held.pop_front().map(|held| held.delivery)
            } else {
                self.subscriber
                    .resume_delivery(|d| {
                        ready_for_admission(
                            d,
                            self.bindings.get(&d.authority.id()),
                            &self.held,
                            &self.pictures,
                        )
                    })
                    .or_else(|| self.subscriber.try_receive())
            };
            let Some(delivery) = next else {
                break;
            };
            let Some(expires) = delivery.packet.assembly_deadline() else {
                continue;
            };
            if now >= expires || !delivery.authority.is_live_at(unix_now) {
                continue;
            }
            let binding = self.bindings.get_mut(&delivery.authority.id());
            // Import and media travel in separate FIFOs. The lifecycle
            // change wakes us; do not spin or block another output on it.
            if !retry
                && !ready_for_admission(&delivery, binding.as_deref(), &self.held, &self.pictures)
            {
                self.subscriber.defer_delivery(delivery);
                continue;
            }
            let Some(binding) = binding else {
                continue;
            };
            if !owner.direct_native_rtp_active(&delivery.authority) {
                continue;
            }
            // Restore only an issued transmission. A cache refill must not
            // compete with unsent primaries for writer retry slots.
            if let Some(miss) = delivery.repair {
                if now >= delivery.packet.arrival
                    && !self.independent.contains(&delivery.authority.id())
                    && self
                        .authority(miss.scope())
                        .is_some_and(|a| a.id() == delivery.authority.id())
                {
                    owner.restore_repair(now, *miss, delivery.packet.image.payload());
                }
                continue;
            }
            // A local retry resumes the same admission.
            if !retry {
                let grant = delivery.authority.grant();
                let key = (grant.publication(), grant.target().receiver);
                let Some(context) = self.contexts.get_mut(&key) else {
                    continue;
                };
                if !context.grant.same_grant(grant) {
                    continue;
                }
                let Some(admission) = context
                    .whep
                    .as_deref_mut()
                    .or_else(|| owner.native_admission(grant))
                else {
                    continue;
                };
                let packet = &delivery.packet;
                if !admission.originals.record(packet.position) {
                    continue;
                }
                if context.pictures.is_none()
                    && let Output::Media {
                        codec:
                            pulsebeam_rtc::CodecProfile::H264 {
                                profile_level_id, ..
                            },
                        ..
                    } = &binding.output
                    && !admission.h264.permits(
                        packet.position,
                        packet.image.header().timestamp,
                        packet.image.payload(),
                        *profile_level_id,
                    )
                {
                    if admission.stopped() {
                        binding.authority.revoke();
                    }
                    continue;
                }
            }
            let key = binding.output.key();
            // A repair for the unit at the head must pass a queued successor.
            let repairs_head = self
                .pictures
                .get(&key)
                .is_some_and(|picture| picture.can_repair(&delivery));
            if !repairs_head
                && self
                    .held
                    .iter()
                    .skip(retries)
                    .any(|held| held.output == key)
            {
                self.hold(key, delivery, expires);
                continue;
            }
            // Another worker can publish after this endpoint turn sampled its clock.
            if now < delivery.packet.arrival {
                let arrival = delivery.packet.arrival;
                self.hold(key, delivery, arrival);
                continue;
            }
            if self.independent.contains(&delivery.authority.id()) {
                let grant = delivery.authority.grant();
                if let Some(pictures) = self
                    .contexts
                    .get_mut(&(grant.publication(), grant.target().receiver))
                    .and_then(|c| c.pictures.as_mut())
                {
                    pictures.receive(now, &delivery.packet.image, expires);
                }
                continue;
            }
            if let Some(av1) = &mut binding.whole_av1 {
                if let Some(pending) =
                    WholeAv1::deliver(&mut self.pictures, key, delivery, |picture| {
                        av1.retry(
                            owner,
                            &mut binding.output,
                            picture,
                            binding.dependency_descriptors,
                            now,
                            unix_now,
                        )
                    })
                {
                    self.hold(key, pending, expires);
                } else if repairs_head && !self.pictures.contains_key(&key) {
                    self.wake_successor(key);
                }
                continue;
            }
            // An old primary may fill a whole-stream hole, but cannot
            // re-enter selection against today's dependency context.
            if delivery.fills_hole {
                if let Some(selector) = &mut binding.selected {
                    if let Some(picture) = self.pictures.get_mut(&key)
                        && picture.push(delivery)
                        && !selected::retry_picture(
                            owner,
                            &mut binding.output,
                            selector,
                            picture,
                            now,
                            unix_now,
                        )
                    {
                        self.pictures.remove(&key);
                        self.wake_successor(key);
                    }
                    continue;
                }
                if binding.dependency_descriptors && binding.units.is_none() {
                    continue;
                }
            }
            if delivery.packet.remote()
                && let Some(dd) = &delivery.dd
                && let Some(facts) =
                    crate::fabric::dd_structure(delivery.authority.profile(), &dd.qualified)
                && (binding.authority.grant().imported() || facts.temporal_only == Some(true))
            {
                owner.observe_import_structure(delivery.authority.grant().publication(), facts);
            }
            if let Some(selector) = &mut binding.selected {
                if let Some(pending) = selected::deliver(
                    owner,
                    (&mut binding.output, &binding.authority),
                    selector,
                    &mut self.pictures,
                    delivery,
                    now,
                    unix_now,
                ) {
                    self.hold(key, pending, expires);
                }
                continue;
            }
            if let Some(units) = &mut binding.units
                && let Some(dd) = &delivery.dd
                && delivery.packet.image.header().profile == pulsebeam_core::fabric::Profile::Opaque
            {
                if !binding.dependency_descriptors {
                    continue;
                }
                if dd.qualified.descriptor.start_of_frame {
                    if delivery.fills_hole {
                        continue;
                    }
                    // A marked unit may still commit after repair or writer
                    // pressure. Check its successor's references in retry_unit
                    // only after that pending commitment has settled.
                    if self
                        .pictures
                        .get(&key)
                        .is_some_and(selected::Picture::has_end)
                    {
                        self.hold(key, delivery, expires);
                        continue;
                    }
                    if let Some(unit) = selected::Picture::start_unit(delivery, 1200) {
                        self.pictures.insert(key, unit);
                    }
                } else if !self
                    .pictures
                    .get_mut(&key)
                    .is_some_and(|unit| unit.push(delivery))
                {
                    continue;
                }
                if let Some(unit) = self.pictures.get(&key)
                    && !unit.retry_unit(owner, &mut binding.output, units, now, unix_now)
                {
                    self.pictures.remove(&key);
                    self.wake_successor(key);
                }
                continue;
            }
            if binding
                .units
                .as_ref()
                .is_some_and(|units| !units.permits(&delivery))
            {
                continue;
            }
            let Some(mut output) = whole(&delivery, binding.dependency_descriptors) else {
                continue;
            };
            let mut base = binding.base;
            if let Some(timeline) = &mut base {
                let Some(position) = timeline.project(&delivery) else {
                    continue;
                };
                output.output_position = position;
            }
            let result = binding
                .output
                .admit(owner, &delivery, output, now, unix_now);
            #[cfg(feature = "sim")]
            if result.is_ok()
                && let Some(fabric) = &owner.fabric
            {
                crate::sim_metrics::direct_admission(
                    &delivery,
                    owner.participant_id,
                    fabric.worker(),
                );
            }
            if result.is_ok() {
                binding.base = base;
            }
            if result.is_ok()
                && let Some(units) = &mut binding.units
                && let Some(dd) = &delivery.dd
            {
                let n = delivery.packet.position;
                units.record(&binding.output, dd.frame, n, n);
            }
            if result.is_ok() && binding.whole_entry.observe(&delivery) {
                let output = binding.output.key();
                let publication = binding.authority.grant().publication();
                if let Some(target) = owner.direct_selected_target(output, publication, None) {
                    owner.note_direct_video_entry(output, &binding.authority, None, target);
                }
            }
            if matches!(
                result,
                Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::WouldBlock))
            ) {
                self.hold(key, delivery, expires);
            }
        }
        // Evaluate the entire admitted batch before choosing a splice. A
        // desired entry outranks an uncommitted incumbent at equal time.
        let independent = self
            .independent
            .iter()
            .filter_map(|&id| {
                let binding = self.bindings.get(&id)?;
                let grant = binding.authority.grant();
                let pictures = self
                    .contexts
                    .get_mut(&(grant.publication(), grant.target().receiver))?
                    .pictures
                    .as_mut()?;
                if !binding.authority.is_live_at(unix_now) {
                    return None;
                }
                let before = pictures.viewer();
                if owner.direct_native_rtp_active(&binding.authority)
                    && !owner.admit_picture(binding, pictures, scope(id))
                {
                    binding.authority.revoke();
                    return None;
                }
                // A committed switch can withdraw the incumbent after this
                // turn already deferred some of its fragments.
                let after = pictures.viewer();
                if before.map(|v| v.projection) != after.map(|v| v.projection) {
                    self.held.retain(|held| {
                        held.delivery.authority.id() != id
                            || pictures.wants(&held.delivery.packet.image)
                    });
                }
                binding.authority.publish_viewer(after);
                pictures.deadline()
            })
            .min();
        let deadline = self
            .pictures
            .values()
            .map(|picture| picture.expires)
            .chain(self.subscriber.pending_deadline(now, |d| {
                ready_for_admission(
                    d,
                    self.bindings.get(&d.authority.id()),
                    &self.held,
                    &self.pictures,
                )
            }))
            .chain(self.held.iter().map(|held| held.until))
            .chain(independent)
            .min();
        let mut ready = std::pin::pin!(self.subscriber.readable());
        use std::future::Future;
        if matches!(
            ready.as_mut().poll(&mut Context::from_waker(&self.wake)),
            std::task::Poll::Ready(true)
        ) {
            self.wake.wake_by_ref();
        }
        deadline
    }

    #[cfg(test)]
    pub(in crate::participant) fn deferred_outputs(
        &self,
    ) -> impl Iterator<Item = VideoOutput> + '_ {
        self.held.iter().map(|held| held.output)
    }

    fn wake_successor(&self, output: VideoOutput) {
        if self.held.iter().any(|held| held.output == output) {
            self.wake.wake_by_ref();
        }
    }

    fn hold(&mut self, output: VideoOutput, delivery: Delivery, until: Instant) {
        // Retries pass here again even if the other worker's arrival is
        // still in the future. Never park a withdrawn rank across resume.
        if self.independent.contains(&delivery.authority.id()) {
            let grant = delivery.authority.grant();
            if !self
                .contexts
                .get(&(grant.publication(), grant.target().receiver))
                .and_then(|context| context.pictures.as_deref())
                .is_some_and(|pictures| pictures.wants(&delivery.packet.image))
            {
                return;
            }
        }
        if self.held.len() < DELIVERY_BATCH {
            self.held.push_back(Deferred {
                output,
                delivery,
                until,
            });
        }
    }
}

fn scope(id: NonZeroU64) -> MediaScope {
    MediaScope::new(std::num::NonZeroU128::from(id))
}

fn direct_id(scope: MediaScope) -> Option<NonZeroU64> {
    u64::try_from(scope.owner().get())
        .ok()
        .and_then(NonZeroU64::new)
}
