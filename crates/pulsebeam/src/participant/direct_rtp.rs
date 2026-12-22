use std::{
    collections::BTreeMap,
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
    rtp::fabric_egress::{AdmissionError, OutputEvidence, Projection, timeline},
};

use super::downstream::VideoOutput;

mod selected;
pub(super) use selected::Selector;

pub(super) struct Inbox {
    pub(super) sink: Sink,
    subscriber: Subscriber,
    bindings: BTreeMap<NonZeroU64, Binding>,
    sweep: Option<(Bound<NonZeroU64>, NonZeroU64)>,
    held: Option<Delivery>,
    pictures: BTreeMap<VideoOutput, selected::Picture>,
    wake: Waker,
}

pub(super) struct Binding {
    pub(super) authority: Match,
    pub(super) output: Output,
    pub(super) reported: bool,
    pub(super) dependency_descriptors: bool,
    pub(super) selected: Option<Selector>,
    pub(super) whole_entry: Option<(u64, u64)>,
}

impl Binding {
    // Whole streams are never filtered. Only a contiguous independent frame
    // admitted on this binding can settle the allocator's refresh request.
    fn admitted_entry(&mut self, delivery: &Delivery) -> bool {
        let pending = self.whole_entry.take();
        let Some(dd) = delivery
            .dd
            .as_ref()
            .filter(|dd| !dd.proof.is_contradicted())
        else {
            return false;
        };
        let descriptor = &dd.qualified.descriptor;
        let position = delivery.packet.position;
        let contiguous = if descriptor.start_of_frame {
            descriptor.attached_structure.is_some()
        } else {
            pending == Some((dd.frame, position))
        };
        if !contiguous || !descriptor.frame_dependencies.frame_diffs.is_empty() {
            return false;
        }
        if descriptor.end_of_frame {
            return delivery.packet.image.header().marker;
        }
        self.whole_entry = position.checked_add(1).map(|next| (dd.frame, next));
        false
    }
}

#[derive(Default)]
pub(super) struct Parents {
    last: u64,
    live: Vec<Receive>,
}

struct Receive {
    tag: NonZeroU64,
    path: crate::link::wan_host::ReturnPath,
    media_binding: pulsebeam_core::fabric::wan::MediaBinding,
}

impl Parents {
    fn qualify(
        &mut self,
        packet: &crate::fabric::Packet,
        evidence: &mut OutputEvidence,
    ) -> Option<()> {
        let Some(parent) = packet.parent() else {
            return Some(());
        };
        let expires = packet.live_deadline()?;
        let tag = if let Some(receive) = self
            .live
            .iter()
            .find(|old| old.path.cutoff.id() == parent.path.cutoff.id())
        {
            (receive.media_binding == parent.media_binding).then_some(receive.tag)?
        } else {
            self.live.retain(|receive| receive.path.cutoff.is_live());
            if self.live.len() >= crate::fabric::MAX_BRANCHES {
                return None;
            }
            let tag = NonZeroU64::new(self.last.checked_add(1)?)?;
            self.last = tag.get();
            self.live.push(Receive {
                tag,
                path: parent.path.clone(),
                media_binding: parent.media_binding,
            });
            tag
        };
        evidence.ingress = Some((tag, expires.into_std()));
        evidence.capture = parent.capture;
        Some(())
    }

    fn get(&self, tag: NonZeroU64) -> Option<&Receive> {
        self.live
            .iter()
            .find(|receive| receive.tag == tag && receive.path.cutoff.is_live())
    }
}

pub(super) enum Output {
    Media {
        mid: Mid,
        sender: pulsebeam_rtc::SenderId,
        parents: Parents,
    },
    Sctp {
        writer: pulsebeam_rtc::RtpDataChannel,
        projection: Box<Projection>,
    },
}

impl Output {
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
        mut output: OutputEvidence,
        now: Instant,
        unix_now: u64,
    ) -> Result<(), AdmissionError> {
        let position = delivery.packet.position;
        match self {
            Output::Media {
                mid,
                sender,
                parents,
            } => {
                if owner.direct_sender(*mid, *sender).is_none()
                    || parents.qualify(&delivery.packet, &mut output).is_none()
                {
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
            (Self::Media { sender: a, .. }, Self::Media { sender: b, .. }) => a == b,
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
        output_position: delivery.projected,
        marker: image.header().marker,
        ingress: None,
        capture: None,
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
        timeline::Progress::Sctp,
        image.header().timestamp,
        evidence,
        |layout| {
            if !delivery.authority.is_live_at(unix_now) || !delivery.packet.live(now) {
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
            sweep: None,
            held: None,
            pictures: BTreeMap::new(),
            wake,
        }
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
        encoding: Option<crate::fabric::RtpSourceEncoding>,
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

    pub(super) fn publish_viewers(&self, owner: &super::Connection, now: Instant, unix_now: u64) {
        for binding in self
            .bindings
            .values()
            .filter(|binding| binding.authority.samples_viewer())
        {
            binding
                .authority
                .publish_viewer(owner.viewer_projection(binding, now, unix_now));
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

    pub(super) fn install(&mut self, binding: Binding) {
        if binding.authority.grant().imported() {
            self.sink.changed();
        }
        self.bindings.insert(binding.authority.id(), binding);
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

    pub(super) fn reset_selection(&mut self, id: NonZeroU64) -> Option<MediaScope> {
        let binding = self.bindings.get_mut(&id)?;
        binding.selected.as_mut()?.lose_context();
        let key = binding.output.key();
        self.remove_picture(key, id);
        Some(scope(id))
    }

    pub(super) fn revoke(&mut self, id: NonZeroU64) -> Option<(MediaScope, Output)> {
        let binding = self.bindings.remove(&id)?;
        binding.authority.revoke();
        self.held.take_if(|held| held.authority.id() == id);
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

    fn resolve(&self, scope: MediaScope) -> Option<(&Match, Option<&Receive>)> {
        let binding = self.bindings.get(&direct_id(scope)?)?;
        let parent = if let Some(tag) = scope.provenance() {
            let Output::Media { parents, .. } = &binding.output else {
                return None;
            };
            Some(parents.get(tag)?)
        } else {
            None
        };
        Some((&binding.authority, parent))
    }

    pub(super) fn authority(&self, scope: MediaScope) -> Option<&Match> {
        let (authority, parent) = self.resolve(scope)?;
        parent
            .is_none_or(|receive| receive.path.cutoff.is_live())
            .then_some(authority)
    }

    pub(super) fn request_repair(&self, miss: pulsebeam_rtc::RepairMiss) {
        let Some((authority, parent)) = self.resolve(miss.scope()) else {
            return;
        };
        let repair = crate::fabric::ViewerRepair {
            miss,
            authority: authority.clone(),
            sink: self.sink.clone(),
        };
        if let Some(parent) = parent {
            parent.path.request(parent.media_binding, repair);
        } else if let Some(position) = miss.scope().source_position() {
            authority.source().request_repair(position, repair);
        }
    }

    pub(super) fn permit(&self, scope: MediaScope) -> Option<crate::fabric::WritePermit> {
        let (authority, parent) = self.resolve(scope)?;
        Some(crate::fabric::WritePermit {
            authority: authority.clone(),
            parent: parent.map(|receive| receive.path.cutoff.clone()),
            expires: scope.expires(),
        })
    }

    pub(super) fn drain(
        &mut self,
        now: Instant,
        unix_now: u64,
        owner: &mut super::Connection,
    ) -> Option<Instant> {
        self.pictures.retain(|key, picture| {
            if !picture.live(now, unix_now) {
                return false;
            }
            let Some(binding) = self.bindings.get_mut(&picture.authority) else {
                return false;
            };
            let Some(selector) = &mut binding.selected else {
                return false;
            };
            binding.output.key() == *key
                && owner.direct_native_rtp_active(&binding.authority)
                && selected::retry_entry(
                    owner,
                    &mut binding.output,
                    selector,
                    picture,
                    now,
                    unix_now,
                )
        });
        for _ in 0..8 {
            let Some(delivery) = self.held.take().or_else(|| self.subscriber.try_receive()) else {
                break;
            };
            let Some(expires) = delivery.packet.live_deadline() else {
                continue;
            };
            if now >= expires || !delivery.authority.is_live_at(unix_now) {
                continue;
            }
            let binding = self.bindings.get_mut(&delivery.authority.id());
            // A worker may publish after this turn drained lifecycle changes.
            // The import was queued first, but media travels in another FIFO.
            if delivery.authority.grant().imported() && binding.as_ref().is_none_or(|b| !b.reported)
            {
                self.wake.wake_by_ref();
                return Some(self.hold(delivery, expires));
            }
            let Some(binding) = binding else {
                continue;
            };
            if !owner.direct_native_rtp_active(&delivery.authority) {
                continue;
            }
            // Another worker can publish after this endpoint turn sampled its clock.
            if now < delivery.packet.arrival {
                let arrival = delivery.packet.arrival;
                return Some(self.hold(delivery, arrival));
            }
            if let Some(miss) = delivery.repair {
                if let Some((authority, parent)) = self.resolve(miss.scope())
                    && authority.id() == delivery.authority.id()
                    && match (parent, delivery.packet.parent()) {
                        (None, None) => true,
                        (Some(parent), Some(input)) => {
                            input.path.cutoff.id() == parent.path.cutoff.id()
                                && input.media_binding == parent.media_binding
                        }
                        _ => false,
                    }
                {
                    let emission = authority.source().emission();
                    if parent.is_some() && emission.datagram_limit().is_some() {
                        if let Some(image) = emission.client_image(&delivery.packet.image) {
                            owner.restore_repair(now, *miss, image.payload());
                        }
                    } else {
                        owner.restore_repair(now, *miss, delivery.packet.image.payload());
                    }
                }
                continue;
            }
            // An old primary may fill a whole-stream hole, but cannot
            // re-enter selection against today's dependency context.
            if delivery.fills_hole && (binding.selected.is_some() || binding.dependency_descriptors)
            {
                continue;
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
                    return Some(self.hold(pending, expires));
                }
                continue;
            }
            let Some(output) = whole(&delivery, binding.dependency_descriptors) else {
                continue;
            };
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
            if result.is_ok() && binding.admitted_entry(&delivery) {
                let output = binding.output.key();
                let publication = binding.authority.grant().publication();
                if let Some(target) = owner.direct_selected_target(output, publication, None) {
                    owner.note_direct_video_entry(output, publication, None, target);
                }
            }
            if matches!(
                result,
                Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::WouldBlock))
            ) {
                return Some(self.hold(delivery, expires));
            }
        }
        let deadline = self.picture_deadline();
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

    fn hold(&mut self, delivery: Delivery, until: Instant) -> Instant {
        self.held = Some(delivery);
        self.picture_deadline().map_or(until, |due| until.min(due))
    }

    fn picture_deadline(&self) -> Option<Instant> {
        self.pictures.values().map(|picture| picture.expires).min()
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
