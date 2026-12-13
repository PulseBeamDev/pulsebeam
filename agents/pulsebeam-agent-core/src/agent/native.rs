use super::*;

pub(super) mod rtp;
mod source_failure;
#[cfg(test)]
mod tests;
use crate::native_state::{Change, Offer, ParticipantKey, Resource};
use pulsebeam_proto::state;

pub(super) const STATE_MEMORY_BYTES: usize = 64 * 1024 * 1024;

impl LegacySession {
    pub(super) fn reliable_subscriber_control_deadline(&self) -> Option<Duration> {
        if !self.reliable_data_enabled || self.signaling_terminal {
            return None;
        }
        self.payloads
            .values()
            .filter(|physical| current_reliable_source(&self.state, physical).is_some())
            .filter_map(|physical| {
                let receiver = physical.data_v1_receiver.as_ref()?;
                receiver
                    .receipt_deadline()
                    .into_iter()
                    .chain(receiver.repair_deadline())
                    .min()
            })
            .min()
    }

    pub(super) fn next_reliable_subscriber_control(
        &mut self,
        now: Duration,
    ) -> Option<crate::data_v1::ReceiverReceipt> {
        if !self.reliable_data_enabled || self.signaling_terminal {
            return None;
        }
        for physical in self.payloads.values_mut() {
            if current_reliable_source(&self.state, physical).is_some()
                && let Some(receiver) = &mut physical.data_v1_receiver
            {
                if let Ok(Some(control)) = receiver.next_receipt_control(now) {
                    return Some(control);
                }
                if let Ok(Some(control)) = receiver.next_repair_control(now) {
                    return Some(crate::data_v1::ReceiverReceipt::Send(control));
                }
            }
        }
        None
    }
}

fn native_capture_epoch(active: &LegacySession, owned: u64) -> Option<u64> {
    let resource = active.state.resource_for_reference(owned)?;
    let physical = active
        .payloads
        .get(active.payload_resources.get(resource)?)?;
    let live = active.state.eligible(resource)?;
    if !matches!(physical.sender, Some(PayloadSender::Quic(_)))
        || !physical.current_data_publisher(active.generation, live)
    {
        return None;
    }
    let state::track::Kind::Data(track) = live.track.as_ref()?.kind.as_ref()? else {
        return None;
    };
    let clock = track.capture_clock.as_ref()?;
    (clock.id == state::codec::NATIVE_CAPTURE_CLOCK_ID).then_some(clock.epoch)
}

fn current_reliable_source<'a>(
    state: &'a NativeState,
    physical: &PayloadChannel,
) -> Option<&'a state::Track> {
    if physical.state != PayloadState::Active
        || !matches!(physical.data_v1, state::DataV1Binding::Quic(_))
        || physical.data_v1.delivery() != state::DataV1Delivery::Reliable as i32
    {
        return None;
    }
    let (offer, current) = state.logical_offer(&physical.resource)?;
    if physical.offer != Some(offer) || !installed_payload(physical, current) {
        return None;
    }
    current.source.as_ref()
}

pub(super) struct PayloadChannel {
    pub resource: Resource,
    pub registration: crate::TopicChannel,
    pub stream: u16,
    pub state: PayloadState,
    pub restart: bool,
    pub offer: Option<Offer>,
    pub(super) data_v1: state::DataV1Binding,
    pub(super) data_v1_receiver: Option<Box<crate::data_v1::ReceiveChannel>>,
    pub(super) rtp_receiver: Option<Box<crate::message::Receiver>>,
    pub(super) sender: Option<PayloadSender>,
}

pub(super) enum PreparedPayload {
    Sctp(rtp::Channel),
    Quic(
        crate::data_v1::Channel,
        pulsebeam_proto::data_endpoint::Delivery,
    ),
}

pub(super) enum PayloadSender {
    Rtp(Box<rtp::Sender>),
    Quic(Box<crate::data_v1::SendChannel>),
}

impl PayloadSender {
    pub(super) fn wake_deadline(&self, now: Duration) -> Option<Duration> {
        match self {
            Self::Rtp(sender) => sender.deadline(),
            Self::Quic(sender) => sender.wake_deadline(now),
        }
    }
}

impl PayloadChannel {
    pub(super) fn clear_receiver(&mut self) {
        self.data_v1_receiver = None;
        self.rtp_receiver = None;
    }

    fn install_data_receiver(
        &mut self,
        generation: Generation,
        channel_id: ChannelId,
        logical: &state::LogicalSubscriptionState,
        prepared: Option<&crate::PreparedDataChannel>,
        control: Option<(u64, ChannelId)>,
    ) {
        use core::num::NonZeroU64;
        use pulsebeam_proto::data_endpoint::{Binding, Delivery, Endpoint};

        if !installed_payload(self, logical) {
            self.clear_receiver();
            return;
        }
        if self.data_v1_receiver.is_some() || self.rtp_receiver.is_some() {
            return;
        }
        if let state::DataV1Binding::Sctp(parameters) = self.data_v1 {
            self.rtp_receiver = prepared
                .and_then(|prepared| {
                    rtp::Channel::prepare(channel_id, generation, parameters, prepared)
                })
                .and_then(|channel| rtp::receiver(channel, &self.registration))
                .map(Box::new);
            return;
        }
        let confirmed = || {
            let parameters = self.data_v1;
            let offer = logical.data_v1.as_ref()?;
            let state::logical_subscription_state::Execution::Installed(accepted) =
                logical.execution.as_ref()?
            else {
                return None;
            };
            let binding = Binding {
                channel: parameters.payload_channel(generation)?,
                format: parameters.format()?,
                endpoint: Endpoint::Subscriber(offer.endpoint()?),
            };
            Some((binding, accepted, offer))
        };
        let Some((binding, accepted, offer)) = confirmed() else {
            return;
        };
        let Ok(channel) =
            crate::data_v1::Channel::from_confirmed(channel_id, binding, prepared, accepted)
        else {
            return;
        };
        let receiver = || {
            let clock = offer
                .capture_clock
                .as_ref()
                .map(|clock| crate::ffi::CaptureClock {
                    id: clock.id.clone(),
                    epoch: clock.epoch,
                });
            if binding.format.delivery() == Delivery::Reliable {
                let (owned, signaling) = control?;
                crate::data_v1::ReceiveChannel::new_reliable(
                    channel,
                    clock,
                    NonZeroU64::new(owned)?,
                    signaling,
                )
                .ok()
            } else {
                crate::data_v1::ReceiveChannel::new(channel, clock).ok()
            }
        };
        self.data_v1_receiver = receiver().map(Box::new);
    }

    pub(super) fn data_publisher(
        &mut self,
        generation: Generation,
        channel_id: ChannelId,
        live: &state::LiveResource,
        prepared: Option<&crate::PreparedDataChannel>,
        control: Option<(core::num::NonZeroU64, ChannelId)>,
    ) -> Option<&mut PayloadSender> {
        use pulsebeam_proto::data_endpoint::Delivery;
        let channel =
            self.prepared_publisher(generation, channel_id, live, prepared, control.is_some())?;
        if self.sender.is_none() {
            self.sender = Some(match channel {
                PreparedPayload::Sctp(channel) => {
                    PayloadSender::Rtp(Box::new(rtp::Sender::new(channel)))
                }
                PreparedPayload::Quic(channel, delivery) => {
                    let state::track::Kind::Data(track) = live.track.as_ref()?.kind.as_ref()?
                    else {
                        return None;
                    };
                    let clock =
                        track
                            .capture_clock
                            .as_ref()
                            .map(|clock| crate::ffi::CaptureClock {
                                id: clock.id.clone(),
                                epoch: clock.epoch,
                            });
                    let sender = if delivery == Delivery::Reliable {
                        let (owned, signaling) = control?;
                        crate::data_v1::SendChannel::new_reliable(
                            channel, clock, 0, owned, signaling,
                        )
                    } else {
                        crate::data_v1::SendChannel::new(channel, clock, 0)
                    }
                    .ok()?;
                    PayloadSender::Quic(Box::new(sender))
                }
            });
        }
        self.sender.as_mut()
    }

    pub(super) fn prepared_publisher(
        &self,
        generation: Generation,
        channel: ChannelId,
        live: &state::LiveResource,
        prepared: Option<&crate::PreparedDataChannel>,
        has_control: bool,
    ) -> Option<PreparedPayload> {
        use pulsebeam_proto::data_endpoint::Delivery;
        let accepted = self.accepted_publisher(live)?;
        if self.sender.is_some() && !self.current_data_publisher(generation, live) {
            return None;
        }
        match self.data_v1 {
            state::DataV1Binding::Sctp(parameters) => Some(PreparedPayload::Sctp(
                rtp::Channel::prepare(channel, generation, parameters, prepared?)?,
            )),
            state::DataV1Binding::Quic(_) => {
                let binding = self.quic_publisher_binding(generation, live)?;
                let delivery = binding.format.delivery();
                if delivery == Delivery::Reliable && !has_control {
                    return None;
                }
                Some(PreparedPayload::Quic(
                    crate::data_v1::Channel::from_confirmed(channel, binding, prepared, accepted)
                        .ok()?,
                    delivery,
                ))
            }
        }
    }

    pub(super) fn current_data_publisher(
        &self,
        generation: Generation,
        live: &state::LiveResource,
    ) -> bool {
        if self.accepted_publisher(live).is_none() {
            return false;
        }
        match (&self.sender, self.data_v1) {
            (Some(PayloadSender::Rtp(sender)), state::DataV1Binding::Sctp(parameters)) => {
                sender.channel.matches_binding(generation, parameters)
            }
            (Some(PayloadSender::Quic(sender)), state::DataV1Binding::Quic(_)) => self
                .quic_publisher_binding(generation, live)
                .is_some_and(|binding| sender.matches_binding(binding)),
            _ => false,
        }
    }

    pub(super) fn settle_data_sender(
        &mut self,
        generation: Generation,
        now: core::time::Duration,
        retiring: bool,
        notifications: &mut VecDeque<Notification>,
    ) {
        let Some(sender) = &mut self.sender else {
            return;
        };
        let sender = match sender {
            PayloadSender::Rtp(sender) => {
                sender.expire(now, retiring);
                return;
            }
            PayloadSender::Quic(sender) => sender,
        };
        let crate::TopicChannel::Publisher(publisher) = &self.registration else {
            return;
        };
        sender.expire(now);
        if let Some(source) = sender.reliable_source() {
            while let Some(unit_seq) = sender.take_unconfirmed(now, retiring) {
                notifications.push_back(Notification::ReliableData {
                    track_id: publisher.topic.clone(),
                    generation,
                    source: source.get(),
                    event: crate::ffi::ReliablePublishEvent::AdmissionUnknown { unit_seq },
                });
            }
        }
        if retiring {
            sender.discard_unit();
        }
    }

    fn accepted_publisher<'a>(
        &self,
        live: &'a state::LiveResource,
    ) -> Option<&'a state::TrackBinding> {
        if self.state != PayloadState::Active {
            return None;
        }
        let state::resource_spec::Declaration::Publication(publication) =
            live.spec.as_ref()?.declaration.as_ref()?
        else {
            return None;
        };
        let state::publication_spec::Kind::Data(data) = publication.kind.as_ref()? else {
            return None;
        };
        let accepted = data.binding.as_ref()?;
        (*accepted == self.binding()).then_some(accepted)
    }

    fn quic_publisher_binding(
        &self,
        generation: Generation,
        live: &state::LiveResource,
    ) -> Option<pulsebeam_proto::data_endpoint::Binding<Generation>> {
        use core::num::NonZeroU64;
        use pulsebeam_proto::{
            data_control::PublisherBinding,
            data_endpoint::{Binding, Endpoint},
        };
        let state::DataV1Binding::Quic(parameters) = self.data_v1 else {
            return None;
        };
        let parameters = state::DataV1Binding::Quic(parameters);
        Some(Binding {
            channel: parameters.payload_channel(generation)?,
            format: parameters.format()?,
            endpoint: Endpoint::Publisher(PublisherBinding {
                source: NonZeroU64::new(live.data_v1_source?)?,
            }),
        })
    }

    fn binding(&self) -> state::TrackBinding {
        self.data_v1.track_binding()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PayloadState {
    Active,
    Closing,
    Closed { reset_complete: bool },
}

pub(super) struct MediaLease {
    resource: Resource,
    mid: String,
    identity_pending: bool,
    retired: bool,
    retirement_failed: bool,
    wire_retired: bool,
    source: Option<String>,
    offer: Option<Offer>,
}

struct RetiringMedia {
    slot: MediaSlot,
    resource: Resource,
    mid: String,
}

pub(super) struct MediaRetirement {
    pub operation: OperationId,
    leases: Vec<RetiringMedia>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct MediaWant {
    resource: Resource,
    source: Option<String>,
    offer: Option<Offer>,
    allocation: crate::client_sdp::Allocation,
}

pub(super) struct MediaBlocked {
    want: MediaWant,
    error: crate::ffi::ErrorInfo,
}

fn matching_block<'a>(
    session: &'a LegacySession,
    slot: &MediaSlot,
    want: &MediaWant,
) -> Option<&'a MediaBlocked> {
    session
        .media_blocked
        .get(slot)
        .filter(|blocked| blocked.want == *want)
}

fn block_media(
    session: &mut LegacySession,
    slot: MediaSlot,
    want: MediaWant,
    code: state::FailureCode,
    message: &'static str,
) {
    use crate::ffi::{ErrorCode, ErrorInfo};
    let error = ErrorInfo::new(
        match code {
            state::FailureCode::Incompatible => ErrorCode::Unsupported,
            state::FailureCode::CapacityExceeded => ErrorCode::CapacityExceeded,
            _ => ErrorCode::Internal,
        },
        message,
    );
    if let Some(offer) = want.offer {
        let _ = session.state.report_logical_receiver(
            &want.resource,
            offer,
            state::logical_receiver_report::Outcome::Failure(state::Failure {
                code: code as i32,
                diagnostic: message.into(),
            }),
        );
    }
    session
        .media_blocked
        .insert(slot, MediaBlocked { want, error });
}

pub(super) fn receiver_preparation_error<'a>(
    session: &'a LegacySession,
    resource: &Resource,
) -> Option<&'a crate::ffi::ErrorInfo> {
    let Resource::LogicalReception(slot) = resource else {
        return None;
    };
    let want = session.media_wanted.get(slot)?;
    let blocked = matching_block(session, slot, want)?;
    let (current, logical) = session.state.logical_source_offer(resource)?;
    // A Web lookup and its physical receiver have separate resource keys.
    let matches = if session.web_resource_channel.is_some() {
        matches!(&want.resource, Resource::Reception(receiver) if receiver == slot)
            && want.source.as_ref() == Some(&logical.source.as_ref()?.publication_id)
    } else {
        want.resource == *resource && want.offer == Some(current)
    };
    if !matches {
        return None;
    }
    let spec = logical.spec.as_ref()?;
    let desired = session.state.target_spec(resource)?;
    state::validation::declarations_equivalent(spec, desired).then_some(&blocked.error)
}

#[derive(Default)]
pub(super) struct MediaCapacity {
    waiting: VecDeque<(MediaSlot, MediaWant)>,
    released: usize,
}

impl MediaCapacity {
    fn retain(&mut self, wanted: &BTreeMap<MediaSlot, MediaWant>) {
        self.waiting
            .retain(|(slot, want)| wanted.get(slot) == Some(want));
        self.released = self.released.min(self.waiting.len());
    }

    fn wait(&mut self, slot: MediaSlot, want: MediaWant) {
        self.waiting.push_back((slot, want));
    }

    fn release(&mut self) {
        self.released = self.released.saturating_add(1).min(self.waiting.len());
    }

    fn retry(&mut self) -> Option<(MediaSlot, MediaWant)> {
        if self.released == 0 {
            return None;
        }
        let next = self.waiting.pop_front()?;
        self.released = self.released.saturating_sub(1);
        Some(next)
    }

    fn contains(&self, slot: &MediaSlot) -> bool {
        self.waiting.iter().any(|(waiting, _)| waiting == slot)
    }

    pub(super) fn limits(&self, state: &NativeState, matches: &[super::SelectorMatch]) -> bool {
        self.waiting.iter().any(|(_, want)| {
            let Some(state::resource_spec::Declaration::LogicalSubscription(spec)) = state
                .target_spec(&want.resource)
                .and_then(|spec| spec.declaration.as_ref())
            else {
                return false;
            };
            spec.source.as_ref().is_some_and(|source| {
                matches.iter().any(|matched| {
                    matched.room == source.room
                        && matched.participant_id == source.participant_id
                        && matched.track_id == source.track_id
                        && matched.kind.wire() == source.kind()
                })
            })
        })
    }
}

pub(super) struct MediaAllocation {
    pub operation: OperationId,
    reserved: Option<SlotBinding>,
    wanted: BTreeMap<MediaSlot, MediaWant>,
}

fn media_want(
    session: &LegacySession,
    resource: Resource,
    slot: &MediaSlot,
    source: Option<&str>,
) -> Option<MediaWant> {
    let format = match source {
        Some(source) => Some(source_format(session, source)?.clone()),
        None => None,
    };
    Some(MediaWant {
        resource,
        source: source.map(str::to_owned),
        offer: None,
        allocation: crate::client_sdp::Allocation {
            slot: slot.clone(),
            format,
            video_codec: None,
        },
    })
}

pub(super) fn kind(track: &state::Track) -> state::TrackKind {
    match track.kind {
        Some(state::track::Kind::Audio(_)) => state::TrackKind::Audio,
        Some(state::track::Kind::Video(_)) => state::TrackKind::Video,
        Some(state::track::Kind::Data(_)) => state::TrackKind::Data,
        None => state::TrackKind::Unspecified,
    }
}

fn selected<'a>(
    session: &'a LegacySession,
    selector: &crate::TrackSelector,
    expected: state::TrackKind,
) -> Option<&'a str> {
    let resource = logical_resource(session, selector, expected)?;
    session
        .state
        .logical_offer(resource)?
        .1
        .source
        .as_ref()
        .map(|track| track.publication_id.as_str())
}

fn source_format<'a>(session: &'a LegacySession, source: &str) -> Option<&'a state::CodecFormat> {
    match session.state.source(source)?.kind.as_ref()? {
        state::track::Kind::Audio(track) => track.format.as_ref(),
        state::track::Kind::Video(track) => track.format.as_ref(),
        _ => None,
    }
}

fn binding_matches_format(
    binding: &state::TrackBinding,
    expected: Option<&state::CodecFormat>,
    video_codec: Option<crate::VideoCodecRequirement>,
) -> bool {
    let Some(state::track_binding::Transport::Rtp(rtp)) = binding.transport.as_ref() else {
        return false;
    };
    rtp.codec
        .as_ref()
        .and_then(|codec| codec.format.as_ref())
        .is_some_and(|format| {
            expected.is_none_or(|expected| state::validation::formats_equivalent(expected, format))
                && video_codec.is_none_or(|codec| codec.matches(format))
        })
}

fn rtp(
    session: &mut LegacySession,
    logs: &mut crate::logging::LogBuffer,
    resource: &Resource,
    slot: &MediaSlot,
    source: Option<&str>,
    video_codec: Option<crate::VideoCodecRequirement>,
) -> Option<state::TrackBinding> {
    if let Some(lease) = session.media_leases.get_mut(slot)
        && (lease.resource != *resource || lease.source.as_deref() != source)
    {
        if lease.resource != *resource || slot.direction() != crate::MediaDirection::ReceiveOnly {
            lease.retired = true;
        }
        return None;
    }
    let prepared = session
        .media_preparation
        .as_ref()
        .and_then(|cache| cache.as_ref().ok())
        .and_then(|cache| cache.get(slot));
    let pending = matches!(
        prepared,
        Some(Err(crate::client_sdp::Error::IdentityPending))
    );
    let prepared = prepared.and_then(|prepared| prepared.as_ref().ok());
    let expected = match source {
        Some(source) => Some(source_format(session, source)?),
        None => None,
    };
    let incompatible = prepared
        .is_some_and(|prepared| !binding_matches_format(&prepared.binding, expected, video_codec));
    let Some(prepared) = prepared.filter(|_| !incompatible) else {
        if incompatible && let Some(lease) = session.media_leases.get_mut(slot) {
            lease.retired = true;
        }
        if media_want(session, resource.clone(), slot, source).is_some()
            && let Some(coordinate) = session.coordinates.get(slot).and_then(Option::as_ref)
        {
            session
                .media_leases
                .entry(slot.clone())
                .or_insert_with(|| {
                    logs.write(log::Level::Debug, module_path!(), format_args!(
                        "Native bootstrap media lease awaits preparation: kind={} pending={pending}",
                        resource.diagnostic_kind()
                    ));
                    MediaLease {
                        resource: resource.clone(),
                        mid: coordinate.mid.clone(),
                        source: source.map(str::to_owned),
                        identity_pending: pending,
                        retired: !pending,
                        retirement_failed: false,
                        wire_retired: false,
                        offer: None,
                    }
                });
        }
        return None;
    };
    let Some(state::track_binding::Transport::Rtp(parameters)) =
        prepared.binding.transport.as_ref()
    else {
        return None;
    };
    if let Some(lease) = session.media_leases.get_mut(slot) {
        if lease.retired || lease.resource != *resource || lease.mid != parameters.mid {
            return None;
        }
        lease.identity_pending = false;
    } else {
        session.media_leases.insert(
            slot.clone(),
            MediaLease {
                resource: resource.clone(),
                mid: parameters.mid.clone(),
                identity_pending: false,
                retired: false,
                retirement_failed: false,
                wire_retired: false,
                source: source.map(str::to_owned),
                offer: None,
            },
        );
    }
    Some(prepared.binding.clone())
}

fn receive_rtp(
    session: &mut LegacySession,
    logs: &mut crate::logging::LogBuffer,
    resource: &Resource,
    slot: &MediaSlot,
    source: &str,
) -> Option<state::TrackBinding> {
    if session.state.target_spec(resource).and_then(|spec| spec.declaration.as_ref()).is_some_and(|declaration| matches!(declaration, state::resource_spec::Declaration::Subscription(value) if value.publication_id != source)) {
        return None;
    }
    rtp(session, logs, resource, slot, Some(source), None)
}

fn receiver_spec_available(
    session: &LegacySession,
    slot: &MediaSlot,
    resource: &Resource,
    spec: &state::ResourceSpec,
) -> bool {
    !session.media_leases.get(slot).is_some_and(|lease| lease.wire_retired)
        || session.state.target_spec(resource).is_some_and(|target| {
            state::validation::declarations_equivalent(target, spec)
                && matches!((&target.settings, &spec.settings), (Some(left), Some(right)) if state::validation::settings_equivalent(left, right))
        })
}

fn settings(enabled: bool) -> state::ResourceSettings {
    state::ResourceSettings {
        enabled: Some(enabled),
        receive: None,
    }
}

pub(super) fn audio_options() -> Option<state::resource_settings::Receive> {
    Some(state::resource_settings::Receive::Audio(
        state::AudioReceiveOptions {},
    ))
}

impl crate::TrackSelector {
    pub(crate) fn address(&self, kind: state::TrackKind) -> state::LogicalSourceAddress {
        state::LogicalSourceAddress {
            room: self.room.clone(),
            participant_id: self.participant_id.clone(),
            kind: kind as i32,
            track_id: self.track_id.clone(),
        }
    }
}

fn logical_subscription(
    selector: &crate::TrackSelector,
    kind: state::TrackKind,
    receive: Option<state::resource_settings::Receive>,
) -> state::ResourceSpec {
    state::ResourceSpec {
        settings: Some(state::ResourceSettings {
            enabled: Some(true),
            receive,
        }),
        declaration: Some(state::resource_spec::Declaration::LogicalSubscription(
            state::LogicalSubscriptionSpec {
                source: Some(selector.address(kind)),
            },
        )),
    }
}

fn matches_logical_spec(
    spec: &state::ResourceSpec,
    selector: &crate::TrackSelector,
    kind: state::TrackKind,
) -> bool {
    matches!(&spec.declaration, Some(state::resource_spec::Declaration::LogicalSubscription(subscription))
    if subscription.source.as_ref().is_some_and(|source| {
        source.kind == kind as i32 && source.room == selector.room
            && source.participant_id == selector.participant_id && source.track_id == selector.track_id
    }))
}

pub(super) fn logical_resource<'a>(
    session: &'a LegacySession,
    selector: &crate::TrackSelector,
    kind: state::TrackKind,
) -> Option<&'a Resource> {
    session.state.resources().find(|resource| {
        session
            .state
            .target_spec(resource)
            .is_some_and(|spec| matches_logical_spec(spec, selector, kind))
    })
}

fn prepared_binding<'a>(
    session: &'a LegacySession,
    slot: &MediaSlot,
) -> Option<&'a state::TrackBinding> {
    Some(
        &session
            .media_preparation
            .as_ref()?
            .as_ref()
            .ok()?
            .get(slot)?
            .as_ref()
            .ok()?
            .binding,
    )
}

fn reconcile_logical_media(
    session: &mut LegacySession,
    media: &mut BTreeMap<MediaSlot, MediaWant>,
    slot: &MediaSlot,
    resource: &Resource,
    desired: &state::ResourceSpec,
    ids: &mut IdGenerator,
) -> Result<(), SignalingError> {
    let Some((offer, logical)) = session.state.logical_source_offer(resource) else {
        return Ok(());
    };
    if !logical
        .spec
        .as_ref()
        .is_some_and(|spec| state::validation::declarations_equivalent(spec, desired))
    {
        return Ok(());
    }
    let Some(source) = &logical.source else {
        return Ok(());
    };
    let Some(mut want) = media_want(
        session,
        resource.clone(),
        slot,
        Some(&source.publication_id),
    ) else {
        return Ok(());
    };
    want.offer = Some(offer);
    if matching_block(session, slot, &want).is_some() {
        // Echoing or rejecting a report does not change the matching local outcome.
        media.insert(slot.clone(), want);
        return Ok(());
    }
    if matches!(
        logical.execution,
        Some(state::logical_subscription_state::Execution::Failure(_))
    ) {
        return Ok(());
    }
    session.media_blocked.remove(slot);
    if session.state.binding_profile() == state::validation::BindingProfile::Quic {
        if logical.execution.is_some() || session.state.logical_receiver_reported(offer) {
            return Ok(());
        }
        let format = want
            .allocation
            .format
            .as_ref()
            .filter(|format| {
                session.capabilities.rtp.codecs.iter().any(|codec| {
                    codec.format.as_ref().is_some_and(|supported| {
                        state::validation::formats_equivalent(supported, format)
                    })
                })
            })
            .cloned();
        let video = slot.kind() == crate::MediaKind::Video;
        if let Some(binding) = format
            .and_then(|format| build_quic_rtp_binding(session, format, video, true, None, ids))
        {
            return session.state.report_logical_receiver(
                resource,
                offer,
                state::logical_receiver_report::Outcome::Prepared(binding),
            );
        }
        block_media(
            session,
            slot.clone(),
            want.clone(),
            state::FailureCode::Incompatible,
            "QUIC RTP receiver cannot bind the selected format",
        );
        media.insert(slot.clone(), want);
        return Ok(());
    }
    if !session.media_leases.contains_key(slot)
        && !session
            .media_allocation
            .as_ref()
            .is_some_and(|pending| pending.wanted.contains_key(slot))
        && let Some(coordinate) = session.coordinates.get(slot).and_then(Option::as_ref)
    {
        // A never-leased bootstrap receiver can serve its first offer. Any
        // subsequent offer must wait for retirement and fresh preparation.
        let compatible = prepared_binding(session, slot).is_some_and(|binding| {
            matches!(binding.transport.as_ref(), Some(state::track_binding::Transport::Rtp(rtp))
                if rtp.mid == coordinate.mid)
                && binding_matches_format(binding, want.allocation.format.as_ref(), None)
        });
        session.media_leases.insert(
            slot.clone(),
            MediaLease {
                resource: resource.clone(),
                mid: coordinate.mid.clone(),
                identity_pending: false,
                retired: !compatible,
                retirement_failed: false,
                wire_retired: false,
                source: want.source.clone(),
                offer: Some(offer),
            },
        );
    }
    media.insert(slot.clone(), want);
    if session.media_leases.get(slot).is_some_and(|lease| {
        !lease.retired && lease.resource == *resource && lease.offer == Some(offer)
    }) && let Some(binding) = prepared_binding(session, slot).cloned()
    {
        session.state.report_logical_receiver(
            resource,
            offer,
            state::logical_receiver_report::Outcome::Prepared(binding),
        )?;
    }
    Ok(())
}

fn publication(
    track_id: &str,
    enabled: bool,
    kind: state::publication_spec::Kind,
) -> state::ResourceSpec {
    state::ResourceSpec {
        settings: Some(settings(enabled)),
        declaration: Some(state::resource_spec::Declaration::Publication(
            state::PublicationSpec {
                track_id: track_id.into(),
                kind: Some(kind),
            },
        )),
    }
}

fn subscription(
    track: String,
    source_room: String,
    kind: state::TrackKind,
    binding: state::TrackBinding,
    receive: Option<state::resource_settings::Receive>,
) -> state::ResourceSpec {
    state::ResourceSpec {
        settings: Some(state::ResourceSettings {
            enabled: Some(true),
            receive,
        }),
        declaration: Some(state::resource_spec::Declaration::Subscription(
            state::SubscriptionSpec {
                publication_id: track,
                kind: kind as i32,
                binding: Some(binding),
                source_room,
            },
        )),
    }
}

fn source_room_for_track(
    session: &LegacySession,
    desired: &DesiredState,
    track: &str,
) -> Option<String> {
    for selector in &desired.audio.selected {
        if selected(session, selector, state::TrackKind::Audio) == Some(track) {
            return Some(selector.room.clone());
        }
    }
    for selector in desired
        .video
        .iter()
        .filter_map(|video| video.selector.as_ref())
    {
        if selected(session, selector, state::TrackKind::Video) == Some(track) {
            return Some(selector.room.clone());
        }
    }
    if session.web_resource_channel.is_some() {
        session
            .state
            .source(track)
            .map(|source| source.room_id.clone())
            .or_else(|| {
                desired
                    .rtp_sources
                    .iter()
                    .find(|source| source.publication_id == track)
                    .map(|source| source.room.clone())
            })
    } else {
        None
    }
}

fn data_v1_delivery(mode: crate::DataDelivery, reliable: bool) -> Option<state::DataV1Delivery> {
    match mode {
        crate::DataDelivery::Unreliable => Some(state::DataV1Delivery::Unreliable),
        crate::DataDelivery::Latest => Some(state::DataV1Delivery::Latest),
        crate::DataDelivery::Reliable if reliable => Some(state::DataV1Delivery::Reliable),
        crate::DataDelivery::Reliable => None,
    }
}

fn payload(
    session: &mut LegacySession,
    resource: &Resource,
    registration: crate::TopicChannel,
    offer: Option<Offer>,
    format: (state::DataV1Delivery, bool),
    ids: &mut IdGenerator,
    effects: &mut VecDeque<Effect>,
) -> Option<state::TrackBinding> {
    let (data_v1, record_dd) = format;
    use state::validation::BindingProfile;
    let quic = session.state.binding_profile() == BindingProfile::Quic;
    let channel = if let Some(channel) = session.payload_resources.get(resource).copied() {
        let physical = session.payloads.get(&channel)?;
        if physical.registration != registration
            || physical.offer != offer
            || physical.state != PayloadState::Active
            || physical.data_v1.delivery() != data_v1 as i32
            || matches!(physical.data_v1, state::DataV1Binding::Quic(p) if p.record_dd != record_dd)
        {
            return None;
        }
        channel
    } else {
        let capacity = if quic {
            const MAX_PER_DIRECTION: usize = 64;
            let publisher = matches!(registration, crate::TopicChannel::Publisher(_));
            let count = session
                .payloads
                .values()
                .filter(|physical| {
                    matches!(physical.registration, crate::TopicChannel::Publisher(_)) == publisher
                })
                .count();
            if count >= MAX_PER_DIRECTION {
                return None;
            }
            u32::from(u16::MAX) + 1
        } else {
            session
                .data_preparations
                .get(&session.signaling_channel)?
                .as_ref()
                .ok()?
                .association_max_channels?
                .min(u32::from(u16::MAX))
        };
        let stream = if !quic
            && session
                .reusable_streams
                .first()
                .is_some_and(|stream| u32::from(*stream) < capacity)
        {
            session.reusable_streams.pop_first()?
        } else {
            if session.next_stream >= capacity {
                return None;
            }
            let stream = u16::try_from(session.next_stream).ok()?;
            session.next_stream = session.next_stream.checked_add(1)?;
            stream
        };
        let channel = loop {
            let candidate = ids.channel();
            if candidate != session.signaling_channel
                && Some(candidate) != session.web_resource_channel
                && !session.payloads.contains_key(&candidate)
            {
                break candidate;
            }
        };
        let packet_format = pulsebeam_proto::data_endpoint::FABRIC_PACKET;
        let parameters = if quic {
            state::DataV1Binding::Quic(state::QuicDataV1Parameters {
                binding_id: u32::from(stream),
                packet_format,
                incarnation: channel.get(),
                delivery: data_v1 as i32,
                record_dd,
            })
        } else {
            state::DataV1Binding::Sctp(state::SctpDataV1Parameters {
                stream_id: Some(u32::from(stream)),
                packet_format,
                channel_incarnation: channel.get(),
                rtp_ssrc: u32::try_from(channel.get()).ok()?,
                delivery: data_v1 as i32,
            })
        };
        session.payloads.insert(
            channel,
            PayloadChannel {
                resource: resource.clone(),
                registration,
                stream,
                state: PayloadState::Active,
                restart: false,
                offer,
                data_v1: parameters,
                data_v1_receiver: None,
                rtp_receiver: None,
                sender: None,
            },
        );
        session.payload_resources.insert(resource.clone(), channel);
        if !quic {
            effects.push_back(Effect::Rtc(RtcEffect::CreateDataChannel {
                generation: session.generation,
                channel,
                specification: DataChannelSpec {
                    label: format!("native/payload/{}", channel.get()),
                    ordered: false,
                    reliability: DataChannelReliability::MaxRetransmits(0),
                    negotiated_id: Some(stream),
                },
            }));
        }
        channel
    };
    let physical = session.payloads.get(&channel)?;
    if quic {
        return Some(physical.binding());
    }
    let prepared = session.data_preparations.get(&channel)?.as_ref().ok()?;
    if prepared.stream_id != physical.stream
        || !prepared.negotiated
        || prepared.ordered
        || prepared.reliability != DataChannelReliability::MaxRetransmits(0)
    {
        return None;
    }
    Some(physical.binding())
}

pub(super) fn project_retired_receivers(session: &LegacySession, snapshot: &mut Snapshot) -> bool {
    let mut changed = false;
    for (slot, lease) in &session.media_leases {
        if !lease.retired {
            continue;
        }
        let Some(coordinate) = session.coordinates.get(slot).and_then(Option::as_ref) else {
            continue;
        };
        let mappings = match slot {
            MediaSlot::RemoteAudio(_) => &mut snapshot.audio_mapping,
            MediaSlot::RemoteVideo(_) => &mut snapshot.video_mapping,
            _ => continue,
        };
        changed |= mappings.remove(&coordinate.media_index).is_some();
    }
    changed
}

fn quic_rtp_binding(
    session: &mut LegacySession,
    resource: &Resource,
    source: Option<&str>,
    profile: Option<super::quic::PublicationProfile>,
    disclosed: Option<&crate::RtpSource>,
    ids: &mut IdGenerator,
) -> Option<state::TrackBinding> {
    use super::quic::PublicationProfile;
    use state::{publication_spec::Kind, resource_spec::Declaration, track_binding::Transport};
    if let Some(spec) = session.state.target_spec(resource) {
        let binding = match spec.declaration.as_ref()? {
            Declaration::Publication(publication) if source.is_none() => {
                match publication.kind.as_ref()? {
                    Kind::Audio(audio) => audio.binding.as_ref()?,
                    Kind::Video(video) => video.binding.as_ref()?,
                    _ => return None,
                }
            }
            Declaration::Subscription(subscription)
                if source == Some(subscription.publication_id.as_str()) =>
            {
                subscription.binding.as_ref()?
            }
            _ => return None,
        };
        return matches!(binding.transport, Some(Transport::QuicRtp(_))).then(|| binding.clone());
    }
    let video = match resource {
        Resource::Publication {
            kind: state::TrackKind::Video,
            ..
        }
        | Resource::Reception(MediaSlot::RemoteVideo(_)) => true,
        Resource::Publication {
            kind: state::TrackKind::Audio,
            ..
        }
        | Resource::Reception(MediaSlot::RemoteAudio(_)) => false,
        _ => return None,
    };
    let supported = || {
        session
            .capabilities
            .rtp
            .codecs
            .iter()
            .filter_map(|codec| codec.format.as_ref())
    };
    let disclosed_format = disclosed
        .filter(|facts| source == Some(facts.publication_id.as_str()))
        .map(crate::RtpSource::format);
    let format = match source {
        Some(source) => {
            let format = if let Some(track) = session.state.source(source) {
                match (video, track.kind.as_ref()?) {
                    (false, state::track::Kind::Audio(track)) => track.format.as_ref()?,
                    (true, state::track::Kind::Video(track)) => track.format.as_ref()?,
                    _ => return None,
                }
            } else {
                let format = disclosed_format.as_ref()?;
                let prefix = if video { "video/" } else { "audio/" };
                format.mime_type.starts_with(prefix).then_some(format)?
            };
            supported()
                .any(|candidate| state::validation::formats_equivalent(candidate, format))
                .then_some(format)?
        }
        None => match profile {
            Some(PublicationProfile::Video { mime, .. }) if video => {
                supported().find(|format| {
                    format.mime_type == mime && state::VideoMode::for_format(format, "L1T1").is_ok()
                })?
            }
            Some(PublicationProfile::Video { .. }) => return None,
            None => supported().find(|format| {
                matches!(
                    (video, format.known_codec()),
                    (false, Some(state::codec_format::Codec::Opus(_)))
                        | (true, Some(state::codec_format::Codec::H264(_)))
                )
            })?,
        },
    };
    build_quic_rtp_binding(
        session,
        format.clone(),
        video,
        source.is_some(),
        profile,
        ids,
    )
}

fn build_quic_rtp_binding(
    session: &mut LegacySession,
    format: state::CodecFormat,
    video: bool,
    receiving: bool,
    profile: Option<super::quic::PublicationProfile>,
    ids: &mut IdGenerator,
) -> Option<state::TrackBinding> {
    use super::quic::PublicationProfile;
    use state::track_binding::Transport;
    let video_dd = match format.mime_type.as_str() {
        "audio/opus" => None,
        "video/h264" | "video/vp8" | "video/vp9" | "video/av1"
            if session.quic_directional_video_dd =>
        {
            state::VideoMode::for_format(&format, "L1T1").ok()?;
            let direction = if receiving {
                state::QuicVideoDd::Accept
            } else if matches!(
                profile,
                Some(PublicationProfile::Video { emits_dd: true, .. })
            ) {
                state::QuicVideoDd::Emit
            } else {
                state::QuicVideoDd::Absent
            };
            Some(direction as i32)
        }
        _ => return None,
    };
    let id = u16::try_from(session.next_stream).ok()?;
    session.next_stream = session.next_stream.checked_add(1)?;
    Some(state::TrackBinding {
        transport: Some(Transport::QuicRtp(state::QuicRtpParameters {
            binding_id: u32::from(id),
            incarnation: ids.channel().get(),
            primary_ssrc: u32::from(id),
            video_dd,
            codec: Some(state::RtpCodecParameters {
                payload_type: Some(if video { 102 } else { 111 }),
                format: Some(format),
                ..Default::default()
            }),
        })),
    })
}

pub(super) fn video_receive(video: &crate::VideoSubscription) -> state::resource_settings::Receive {
    state::resource_settings::Receive::Video(state::VideoReceiveOptions {
        max_height: (video.height != 0).then_some(video.height),
        min_height: (video.min_height != 0).then_some(video.min_height),
        min_fps: (video.min_fps != 0).then_some(video.min_fps),
        priority: (video.priority != 0).then_some(video.priority),
        decode_target: video.decode_target,
    })
}

pub(super) fn reconcile(
    session: &mut LegacySession,
    logs: &mut crate::logging::LogBuffer,
    desired: &DesiredState,
    resources: &crate::track::TrackResources,
    quic_publication_profiles: &BTreeMap<String, super::quic::PublicationProfile>,
    ids: &mut IdGenerator,
    effects: &mut VecDeque<Effect>,
) -> Result<(), SignalingError> {
    let mut wanted = BTreeMap::new();

    let mut media = BTreeMap::new();
    let joined = session.room_id.is_some();
    for value in desired.publications.iter().filter(|_| joined) {
        let kind = value.kind;
        let slot = value.media_slot();
        let wire_kind = if kind == crate::MediaKind::Audio {
            state::TrackKind::Audio
        } else {
            state::TrackKind::Video
        };
        let resource = Resource::Publication {
            kind: wire_kind,
            track_id: value.track_id.clone(),
        };
        let binding = if session.state.binding_profile() == state::validation::BindingProfile::Quic
        {
            let profile = quic_publication_profiles.get(&value.track_id).copied();
            quic_rtp_binding(session, &resource, None, profile, None, ids)
        } else {
            let video_codec = if kind == crate::MediaKind::Video {
                resources.publication_video_codec(&value.track_id)
            } else {
                None
            };
            if let Some(mut want) = media_want(session, resource.clone(), &slot, None) {
                want.allocation.video_codec = video_codec;
                media.insert(slot.clone(), want);
            }
            rtp(session, logs, &resource, &slot, None, video_codec)
        };
        if let Some(binding) = binding {
            let kind = if kind == crate::MediaKind::Audio {
                state::publication_spec::Kind::Audio(state::AudioPublication {
                    binding: Some(binding),
                })
            } else {
                state::publication_spec::Kind::Video(state::VideoPublication {
                    binding: Some(binding),
                })
            };
            wanted.insert(resource, publication(&value.track_id, value.active, kind));
        }
    }
    let web = session.web_resource_channel.is_some();
    for video in &desired.video {
        let slot = MediaSlot::RemoteVideo(video.slot);
        let receive = Some(video_receive(video));
        let track = if let Some(selector) = &video.selector {
            let spec = logical_subscription(selector, state::TrackKind::Video, receive);
            let lookup = Resource::LogicalReception(slot.clone());
            if !web {
                reconcile_logical_media(session, &mut media, &slot, &lookup, &spec, ids)?;
            }
            wanted.insert(lookup, spec);
            if !web {
                continue;
            }
            let Some(source) = selected(session, selector, state::TrackKind::Video) else {
                continue;
            };
            source.to_owned()
        } else {
            video.publication_id.clone()
        };
        let track = &track;
        let resource = Resource::Reception(slot.clone());
        if session.state.binding_profile() == state::validation::BindingProfile::Quic {
            let disclosed = desired
                .rtp_sources
                .iter()
                .find(|source| source.publication_id == *track);
            if let Some(source_room) = session
                .state
                .source(track)
                .map(|track| track.room_id.clone())
                .or_else(|| disclosed.map(|source| source.room.clone()))
                && let Some(binding) =
                    quic_rtp_binding(session, &resource, Some(track), None, disclosed, ids)
            {
                wanted.insert(
                    resource,
                    subscription(
                        track.clone(),
                        source_room,
                        state::TrackKind::Video,
                        binding,
                        receive,
                    ),
                );
            }
            continue;
        }
        if let Some(want) = media_want(session, resource.clone(), &slot, Some(track)) {
            media.insert(slot.clone(), want);
        }
        if let Some(binding) = receive_rtp(session, logs, &resource, &slot, track) {
            let Some(source_room) = source_room_for_track(session, desired, track) else {
                continue;
            };
            let spec = subscription(
                track.clone(),
                source_room,
                state::TrackKind::Video,
                binding,
                receive,
            );
            if receiver_spec_available(session, &slot, &resource, &spec) {
                wanted.insert(resource, spec);
            }
        }
    }
    let mut audio = desired
        .audio
        .pinned
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut occupied = BTreeSet::new();
    let mut named = BTreeMap::new();
    for resource in session.state.resources() {
        let Resource::LogicalReception(MediaSlot::RemoteAudio(index)) = resource else {
            continue;
        };
        if let Some(selector) = desired.audio.selected.iter().find(|selector| {
            session
                .state
                .target_spec(resource)
                .is_some_and(|spec| matches_logical_spec(spec, selector, state::TrackKind::Audio))
        }) {
            occupied.insert(*index);
            named.insert(selector.clone(), *index);
        }
    }
    let mut assigned = Vec::new();
    // Keep in-flight exact assignments stable before native and StateBatch confirmation.
    for (slot, want) in &session.media_wanted {
        if let MediaSlot::RemoteAudio(index) = slot
            && want.offer.is_none()
            && !occupied.contains(index)
            && let Some(source) = &want.source
            && audio.remove(source)
        {
            occupied.insert(*index);
            assigned.push((*index, source.clone()));
        }
    }
    let quic = session.state.binding_profile() == state::validation::BindingProfile::Quic;
    if quic {
        for resource in session.state.resources() {
            if let Resource::Reception(MediaSlot::RemoteAudio(index)) = resource
                && let Some(state::resource_spec::Declaration::Subscription(subscription)) = session
                    .state
                    .target_spec(resource)
                    .and_then(|spec| spec.declaration.as_ref())
            {
                occupied.insert(*index);
                if audio.remove(&subscription.publication_id) {
                    assigned.push((*index, subscription.publication_id.clone()));
                }
            }
        }
    }
    for (resource, live) in session.state.owned() {
        if let Resource::Reception(MediaSlot::RemoteAudio(index)) = resource
            && !occupied.contains(index)
            && let Some(track) = live.track.as_ref()
            && audio.remove(&track.publication_id)
        {
            occupied.insert(*index);
            assigned.push((*index, track.publication_id.clone()));
        }
    }
    let free = |occupied: &mut BTreeSet<u32>| {
        let index = (0..=u32::MAX)
            .find(|index| !occupied.contains(index))
            .ok_or(SignalingError::Invalid("audio receiver coordinate space"))?;
        occupied.insert(index);
        Ok::<_, SignalingError>(index)
    };
    if web {
        for selector in &desired.audio.selected {
            let index = match named.get(selector) {
                Some(index) => *index,
                None => free(&mut occupied)?,
            };
            let slot = MediaSlot::RemoteAudio(index);
            let lookup = Resource::LogicalReception(slot);
            wanted.insert(
                lookup,
                logical_subscription(selector, state::TrackKind::Audio, audio_options()),
            );
            if let Some(source) = selected(session, selector, state::TrackKind::Audio)
                && !assigned.iter().any(|(_, id)| id == source)
            {
                audio.remove(source);
                assigned.push((index, source.to_owned()));
            }
        }
    }
    for id in audio {
        assigned.push((free(&mut occupied)?, id));
    }
    for (index, id) in assigned {
        let slot = MediaSlot::RemoteAudio(index);
        let resource = Resource::Reception(slot.clone());
        if quic {
            let disclosed = desired
                .rtp_sources
                .iter()
                .find(|source| source.publication_id == id);
            let Some(room) = session
                .state
                .source(&id)
                .map(|track| track.room_id.clone())
                .or_else(|| disclosed.map(|source| source.room.clone()))
            else {
                continue;
            };
            if let Some(binding) =
                quic_rtp_binding(session, &resource, Some(&id), None, disclosed, ids)
            {
                wanted.insert(
                    resource,
                    subscription(id, room, state::TrackKind::Audio, binding, audio_options()),
                );
            }
            continue;
        }
        if let Some(want) = media_want(session, resource.clone(), &slot, Some(&id)) {
            media.insert(slot.clone(), want);
        }
        if let Some(binding) = receive_rtp(session, logs, &resource, &slot, &id) {
            let Some(source_room) = source_room_for_track(session, desired, &id) else {
                continue;
            };
            let spec = subscription(
                id,
                source_room,
                state::TrackKind::Audio,
                binding,
                audio_options(),
            );
            if receiver_spec_available(session, &slot, &resource, &spec) {
                wanted.insert(resource, spec);
            }
        }
    }
    if !web {
        for selector in &desired.audio.selected {
            let index = match named.get(selector) {
                Some(index) => *index,
                None => free(&mut occupied)?,
            };
            let slot = MediaSlot::RemoteAudio(index);
            let resource = Resource::LogicalReception(slot.clone());
            let spec = logical_subscription(selector, state::TrackKind::Audio, audio_options());
            reconcile_logical_media(session, &mut media, &slot, &resource, &spec, ids)?;
            wanted.insert(resource, spec);
        }
    }
    let mut data = BTreeMap::new();
    for publisher in desired.topics.publishers.iter().filter(|_| joined) {
        data.insert(
            Resource::Publication {
                kind: state::TrackKind::Data,
                track_id: publisher.topic.clone(),
            },
            crate::TopicChannel::Publisher(publisher.clone()),
        );
    }
    let mut preparing_web_bytes = BTreeSet::new();
    let web_bytes = session.state.web_byte_receivers();
    for (selector, demand) in desired.topics.source_demand(resources) {
        let resource = Resource::LogicalData(selector.clone());
        wanted.insert(
            resource.clone(),
            logical_subscription(&selector, state::TrackKind::Data, None),
        );
        let Some((offer, logical)) = session.state.logical_offer(&resource) else {
            continue;
        };
        if !web_bytes && logical.data_v1.is_none() {
            continue;
        }
        let Some(track) = logical.source.as_ref() else {
            continue;
        };
        let Some(state::track::Kind::Data(format)) = track.kind.as_ref() else {
            continue;
        };
        let record_dd = format.record_dd;
        let requires_capture_clock = format.capture_clock.is_some();
        if session.room_id.as_ref() == Some(&track.room_id)
            && session.participant_id == track.participant_id
        {
            continue;
        }
        let Some(delivery) = crate::DataDelivery::from_delivery(format.delivery) else {
            continue;
        };
        if !demand.accepts(delivery) {
            continue;
        }
        let registration = crate::TopicSubscriber {
            room: selector.room.clone(),
            participant_id: selector.participant_id.clone(),
            topic: selector.track_id.clone(),
            mode: delivery,
        };
        let Some(mode) = data_v1_delivery(delivery, session.reliable_data_enabled) else {
            continue;
        };
        let (resource, exact_source) = if web_bytes {
            (
                Resource::ByteReception(selector),
                Some((track.publication_id.clone(), track.room_id.clone())),
            )
        } else {
            (resource, None)
        };
        if let Some(channel) = session.payload_resources.get(&resource).copied() {
            let Some(physical) = session.payloads.get_mut(&channel) else {
                continue;
            };
            if physical.offer != Some(offer)
                && matches!(physical.data_v1, state::DataV1Binding::Quic(_))
            {
                retire_quic_payload(session, &resource, channel, effects);
            } else if physical.offer != Some(offer) || physical.restart {
                // A routed source can return with the same offer after the edge
                // retired its binding. Only SID reuse needs the reset barrier.
                session.payload_resources.remove(&resource);
                match physical.state {
                    PayloadState::Active => {
                        physical.clear_receiver();
                        physical.state = PayloadState::Closing;
                        effects.push_back(Effect::Rtc(RtcEffect::CloseDataChannel {
                            generation: session.generation,
                            channel,
                        }));
                    }
                    PayloadState::Closing => {}
                    PayloadState::Closed { .. } => release_payload(session, &resource, channel),
                }
            }
        }
        if let Some((publication, room)) = exact_source {
            if record_dd || requires_capture_clock {
                continue;
            }
            preparing_web_bytes.insert(resource.clone());
            if let Some(binding) = payload(
                session,
                &resource,
                crate::TopicChannel::Subscriber(registration),
                Some(offer),
                (mode, false),
                ids,
                effects,
            ) {
                wanted.insert(
                    resource,
                    subscription(publication, room, state::TrackKind::Data, binding, None),
                );
            }
            continue;
        }
        if record_dd && !session.quic_data_record_dd {
            session.state.report_logical_receiver(
                &resource,
                offer,
                state::logical_receiver_report::Outcome::Failure(state::Failure {
                    code: state::FailureCode::Incompatible as i32,
                    diagnostic: "DATA_V1 source requires record descriptor support".into(),
                }),
            )?;
            continue;
        }
        if let Some(binding) = payload(
            session,
            &resource,
            crate::TopicChannel::Subscriber(registration.clone()),
            Some(offer),
            (mode, record_dd),
            ids,
            effects,
        ) {
            session.state.report_logical_receiver(
                &resource,
                offer,
                state::logical_receiver_report::Outcome::Prepared(binding),
            )?;
        }
    }
    let replaced = data
        .iter()
        .filter_map(|(resource, registration)| {
            let channel = *session.payload_resources.get(resource)?;
            let physical = session.payloads.get(&channel)?;
            ((physical.registration != *registration || physical.restart)
                && !session.state.retaining(resource))
            .then_some((resource.clone(), channel))
        })
        .collect::<Vec<_>>();
    for (resource, channel) in replaced {
        session.state.stage(resource.clone(), None)?;
        if retire_quic_payload(session, &resource, channel, effects) {
            continue;
        }
        let Some(physical) = session.payloads.get_mut(&channel) else {
            continue;
        };
        match physical.state {
            PayloadState::Active => {
                physical.state = PayloadState::Closing;
                effects.push_back(Effect::Rtc(RtcEffect::CloseDataChannel {
                    generation: session.generation,
                    channel,
                }));
                continue;
            }
            PayloadState::Closing => continue,
            PayloadState::Closed { .. } => {}
        }
        release_payload(session, &resource, channel);
    }
    let data_wanted = data.keys().cloned().collect::<BTreeSet<_>>();
    let released = session
        .payload_resources
        .iter()
        .filter(|(resource, _)| {
            !data_wanted.contains(*resource)
                && !wanted.contains_key(*resource)
                && !preparing_web_bytes.contains(*resource)
        })
        .map(|(resource, channel)| (resource.clone(), *channel))
        .collect::<Vec<_>>();
    for (resource, channel) in released {
        session.state.stage(resource.clone(), None)?;
        if retire_quic_payload(session, &resource, channel, effects)
            || session.state.retaining(&resource)
        {
            continue;
        }
        let Some(physical) = session.payloads.get_mut(&channel) else {
            continue;
        };
        match physical.state {
            PayloadState::Active => {
                physical.state = PayloadState::Closing;
                effects.push_back(Effect::Rtc(RtcEffect::CloseDataChannel {
                    generation: session.generation,
                    channel,
                }));
                continue;
            }
            PayloadState::Closing => continue,
            PayloadState::Closed { .. } => {}
        }
        release_payload(session, &resource, channel);
    }
    for (resource, registration) in data {
        let crate::TopicChannel::Publisher(publisher) = &registration else {
            continue;
        };
        let Some(mode) = data_v1_delivery(publisher.mode, session.reliable_data_enabled) else {
            continue;
        };
        let record_dd = resources.data_record_dd(&publisher.topic);
        if record_dd && !session.quic_data_record_dd {
            continue;
        }
        if let Some(binding) = payload(
            session,
            &resource,
            registration.clone(),
            None,
            (mode, record_dd),
            ids,
            effects,
        ) {
            wanted.insert(
                resource,
                publication(
                    &publisher.topic,
                    true,
                    state::publication_spec::Kind::Data(state::DataPublication {
                        delivery: publisher.mode.delivery() as i32,
                        binding: Some(binding),
                        capture_clock: resources.data_capture_clock(&publisher.topic).cloned(),
                    }),
                ),
            );
        } else if session
            .payload_resources
            .get(&resource)
            .and_then(|channel| session.payloads.get(channel))
            .is_some_and(|physical| physical.state != PayloadState::Active)
            && let Some(spec) = session.state.target_spec(&resource)
        {
            wanted.insert(resource, spec.clone());
        }
    }
    let removed = session
        .state
        .resources()
        .filter(|resource| {
            !matches!(resource, Resource::SubscriptionSelector(_))
                && !wanted.contains_key(*resource)
        })
        .cloned()
        .collect::<Vec<_>>();
    for resource in removed {
        if session.state.target_spec(&resource).is_some() {
            logs.write(
                log::Level::Debug,
                module_path!(),
                format_args!(
                    "Native resource no longer wanted: generation={:?} kind={}",
                    session.generation,
                    resource.diagnostic_kind()
                ),
            );
        }
        session.state.stage(resource.clone(), None)?;
        for lease in session.media_leases.values_mut() {
            if lease.resource == resource {
                lease.retired = true;
            }
        }
    }
    for (slot, lease) in &mut session.media_leases {
        if let Some(offer) = lease.offer {
            if media.get(slot).is_none_or(|want| want.offer != Some(offer)) {
                lease.retired = true;
            }
            continue;
        }
        if (lease.identity_pending || slot.direction() == crate::MediaDirection::ReceiveOnly)
            && !media.contains_key(slot)
            && !wanted.contains_key(&lease.resource)
        {
            lease.retired = true;
        }
    }
    let mut failure = None;
    for (resource, spec) in wanted {
        if matches!(
            &resource,
            Resource::Publication {
                kind: state::TrackKind::Video | state::TrackKind::Audio,
                ..
            }
        ) && session.state.target_spec(&resource) != Some(&spec)
        {
            logs.write(
                log::Level::Debug,
                module_path!(),
                format_args!(
                    "Native media publication wanted: generation={:?}",
                    session.generation
                ),
            );
        }
        if let Err(error) = session.state.stage(resource, Some(spec)) {
            failure.get_or_insert(error);
        }
    }
    session
        .media_blocked
        .retain(|slot, blocked| media.get(slot) == Some(&blocked.want));
    session.media_capacity.retain(&media);
    session.media_wanted = media;
    retire_media(session, ids, effects);
    allocate_media(session, ids, effects);
    failure.map_or(Ok(()), Err)
}

fn media_needed(
    session: &LegacySession,
    desired: &DesiredState,
    slot: &MediaSlot,
    want: &MediaWant,
) -> bool {
    if let Some(expected) = want.offer {
        let Some((current, confirmed)) = session.state.logical_offer(&want.resource) else {
            return false;
        };
        if current != expected {
            return false;
        }
        let Some(spec) = &confirmed.spec else {
            return false;
        };
        return match slot {
            MediaSlot::RemoteVideo(index) => desired.video.iter().any(|video| {
                video.slot == *index
                    && video.selector.as_ref().is_some_and(|selector| {
                        matches_logical_spec(spec, selector, state::TrackKind::Video)
                    })
            }),
            MediaSlot::RemoteAudio(_) => desired
                .audio
                .selected
                .iter()
                .any(|selector| matches_logical_spec(spec, selector, state::TrackKind::Audio)),
            _ => false,
        };
    }
    match slot {
        MediaSlot::LocalVideo(_) | MediaSlot::LocalAudio(_) => {
            desired.publications.iter().any(|value| {
                value.media_slot() == *slot
                    && want.resource
                        == (Resource::Publication {
                            kind: if value.kind == crate::MediaKind::Audio {
                                state::TrackKind::Audio
                            } else {
                                state::TrackKind::Video
                            },
                            track_id: value.track_id.clone(),
                        })
            })
        }
        MediaSlot::RemoteVideo(index) => desired.video.iter().any(|value| {
            value.slot == *index
                && want.source.as_deref()
                    == match &value.selector {
                        Some(selector) => selected(session, selector, state::TrackKind::Video),
                        None => Some(value.publication_id.as_str()),
                    }
        }),
        MediaSlot::RemoteAudio(_) => want.source.as_ref().is_some_and(|source| {
            desired.audio.pinned.contains(source)
                || desired.audio.selected.iter().any(|selector| {
                    selected(session, selector, state::TrackKind::Audio) == Some(source.as_str())
                })
        }),
    }
}

pub(super) fn fence_unwanted_media(
    session: &mut LegacySession,
    desired: &DesiredState,
    ids: &mut IdGenerator,
    effects: &mut VecDeque<Effect>,
) -> Result<(), SignalingError> {
    let removed = session
        .media_wanted
        .iter()
        .filter(|(slot, want)| !media_needed(session, desired, slot, want))
        .map(|(slot, _)| slot.clone())
        .collect::<Vec<_>>();
    for slot in removed {
        session.media_wanted.remove(&slot);
        if let Some(lease) = session.media_leases.get_mut(&slot) {
            lease.retired = true;
            if lease.offer.is_none() {
                session.state.stage(lease.resource.clone(), None)?;
            }
        }
    }
    retire_media(session, ids, effects);
    Ok(())
}

pub(super) fn logical_payload_ready(session: &LegacySession, resource: &Resource) -> bool {
    let exact;
    let resource = if let Resource::LogicalData(selector) = resource
        && session.state.web_byte_receivers()
    {
        exact = Resource::ByteReception(selector.clone());
        &exact
    } else {
        resource
    };
    let Some(physical) = session
        .payload_resources
        .get(resource)
        .and_then(|channel| session.payloads.get(channel))
    else {
        return false;
    };
    (physical.data_v1_receiver.is_some() || physical.rtp_receiver.is_some())
        && installed_data_source(&session.state, physical).is_some()
}

fn installed_data_source<'a>(
    native: &'a crate::native_state::NativeState,
    physical: &PayloadChannel,
) -> Option<&'a state::Track> {
    if let Resource::ByteReception(selector) = &physical.resource {
        let (offer, logical) = native.logical_offer(&Resource::LogicalData(selector.clone()))?;
        let live = native.eligible(&physical.resource)?;
        let track = live.track.as_ref()?;
        let Some(state::resource_spec::Declaration::Subscription(subscription)) =
            live.spec.as_ref()?.declaration.as_ref()
        else {
            return None;
        };
        if physical.state != PayloadState::Active
            || physical.offer != Some(offer)
            || logical.source.as_ref()?.publication_id != track.publication_id
            || subscription.binding.as_ref() != Some(&physical.binding())
        {
            return None;
        }
        return Some(track);
    }
    let (offer, logical) = native.logical_offer(&physical.resource)?;
    (physical.offer == Some(offer) && installed_payload(physical, logical)).then_some(())?;
    logical.source.as_ref()
}

fn installed_payload(physical: &PayloadChannel, state: &state::LogicalSubscriptionState) -> bool {
    physical.state == PayloadState::Active
        && matches!(&state.execution, Some(state::logical_subscription_state::Execution::Installed(binding))
            if *binding == physical.binding())
}

fn retire_quic_payload(
    session: &mut LegacySession,
    resource: &Resource,
    channel: ChannelId,
    effects: &mut VecDeque<Effect>,
) -> bool {
    if !session
        .payloads
        .get(&channel)
        .is_some_and(|physical| matches!(physical.data_v1, state::DataV1Binding::Quic(_)))
    {
        return false;
    }
    effects.push_back(Effect::Quic(crate::QuicEffect::RetireData {
        generation: session.generation,
        channel,
    }));
    release_payload(session, resource, channel);
    true
}

pub(super) fn release_payload(
    session: &mut LegacySession,
    resource: &Resource,
    channel: ChannelId,
) {
    if session.payload_resources.get(resource) == Some(&channel) {
        session.payload_resources.remove(resource);
    }
    if let Some(physical) = session.payloads.remove(&channel)
        && physical.state
            == (PayloadState::Closed {
                reset_complete: true,
            })
    {
        session.reusable_streams.insert(physical.stream);
    }
    session.data_preparations.remove(&channel);
}

fn retire_media(
    session: &mut LegacySession,
    ids: &mut IdGenerator,
    effects: &mut VecDeque<Effect>,
) {
    if session.media_retirement.is_some() || session.media_allocation.is_some() {
        return;
    }
    let leases = session
        .media_leases
        .iter()
        .filter(|(_, lease)| {
            lease.retired
                && !lease.retirement_failed
                && (!session.state.retaining(&lease.resource)
                    || lease.offer.is_some_and(|offer| {
                        session.state.reference(&lease.resource) == Some(offer.reference)
                    }))
        })
        .take(1)
        .map(|(slot, lease)| RetiringMedia {
            slot: slot.clone(),
            resource: lease.resource.clone(),
            mid: lease.mid.clone(),
        })
        .collect::<Vec<_>>();
    if leases.is_empty() {
        return;
    }
    let operation = ids.operation();
    effects.push_back(Effect::Rtc(RtcEffect::RetireMedia {
        generation: session.generation,
        operation,
        mids: leases.iter().map(|lease| lease.mid.clone()).collect(),
    }));
    session.media_retirement = Some(MediaRetirement { operation, leases });
}

// One physical lease per operation keeps unsupported sources independent.
fn allocate_media(
    session: &mut LegacySession,
    ids: &mut IdGenerator,
    effects: &mut VecDeque<Effect>,
) {
    if session.media_retirement.is_some() || session.media_allocation.is_some() {
        return;
    }
    let next = session.media_capacity.retry().or_else(|| {
        session
            .media_wanted
            .iter()
            .find(|(slot, want)| {
                !session.media_leases.contains_key(*slot)
                    && matching_block(session, slot, want).is_none()
                    && !session.media_capacity.contains(slot)
            })
            .map(|(slot, want)| (slot.clone(), want.clone()))
    });
    let Some((slot, want)) = next else {
        return;
    };
    let allocation = want.allocation.clone();
    let reserved = session
        .bootstrap_slots
        .values()
        .find(|reserved| {
            session.bootstrap_anchor.as_deref() != Some(reserved.mid.as_str())
                && reserved.kind == allocation.slot.kind()
                && reserved.direction == allocation.slot.direction()
                && prepared_binding(session, &reserved.slot).is_some_and(|binding| {
                    binding_matches_format(
                        binding,
                        allocation.format.as_ref(),
                        allocation.video_codec,
                    )
                })
        })
        .cloned();
    let operation = ids.operation();
    let generation = session.generation;
    let effect = if let Some(reserved) = &reserved {
        session.bootstrap_slots.remove(&reserved.slot);
        if let Some(Ok(prepared)) = &mut session.media_preparation {
            prepared.remove(&reserved.slot);
        }
        RtcEffect::ClaimBootstrapMedia {
            generation,
            operation,
            reserved: reserved.clone(),
            allocation,
        }
    } else {
        RtcEffect::AllocateMedia {
            generation,
            operation,
            allocations: vec![allocation],
        }
    };
    effects.push_back(Effect::Rtc(effect));
    session.media_allocation = Some(MediaAllocation {
        operation,
        reserved,
        wanted: [(slot, want)].into(),
    });
}

pub(super) fn receiver_track<'a>(
    session: &'a LegacySession,
    slot: &MediaSlot,
) -> Option<&'a state::Track> {
    let lease = session.media_leases.get(slot)?;
    let wanted = session.media_wanted.get(slot)?;
    if lease.retired
        || lease.identity_pending
        || lease.source != wanted.source
        || lease.offer != wanted.offer
    {
        return None;
    }
    let source = lease.source.as_ref()?;
    let track = if let Some(expected) = lease.offer {
        let (current, logical) = session.state.logical_offer(&lease.resource)?;
        if current != expected {
            return None;
        }
        let Some(state::logical_subscription_state::Execution::Installed(binding)) =
            &logical.execution
        else {
            return None;
        };
        if !state::validation::bindings_equivalent(Some(binding), prepared_binding(session, slot)) {
            return None;
        }
        logical.source.as_ref()?
    } else {
        let live = session.state.receiver_installation(&lease.resource)?;
        live.track.as_ref()?
    };
    (&track.publication_id == source).then_some(track)
}

impl Agent {
    pub(super) fn media_observation_target(
        &self,
        slot: &MediaSlot,
    ) -> Option<crate::MediaObservationTarget> {
        if !self.desired.connected || self.attempt.is_some() || self.closing.is_some() {
            return None;
        }
        let active = self.active.as_ref().and_then(Session::legacy)?;
        let lease = active.media_leases.get(slot)?;
        let track = receiver_track(active, slot)?;
        let binding = active.coordinates.get(slot)?.as_ref()?;
        if binding.mid != lease.mid || binding.direction != crate::MediaDirection::ReceiveOnly {
            return None;
        }
        Some(crate::MediaObservationTarget {
            generation: active.generation,
            reference: active.state.reference(&lease.resource)?,
            offer: lease.offer,
            source: track.publication_id.clone(),
            binding: binding.clone(),
        })
    }

    pub(super) fn named_video_observation_target(
        &self,
        selector: &crate::TrackSelector,
    ) -> Option<crate::MediaObservationTarget> {
        let active = self.active.as_ref().and_then(Session::legacy)?;
        let Resource::LogicalReception(slot) =
            logical_resource(active, selector, state::TrackKind::Video)?
        else {
            return None;
        };
        let track = receiver_track(active, slot)?;
        if track.room_id != selector.room
            || track.participant_id != selector.participant_id
            || track.track_id != selector.track_id
        {
            return None;
        }
        self.media_observation_target(slot)
    }

    pub(super) fn audio_observation_target(
        &self,
        selector: &crate::TrackSelector,
    ) -> Option<crate::MediaObservationTarget> {
        let active = self.active.as_ref().and_then(Session::legacy)?;
        let source = selected(active, selector, state::TrackKind::Audio)?;
        self.audio_source_observation_target(source)
    }

    pub(super) fn audio_source_observation_target(
        &self,
        source: &str,
    ) -> Option<crate::MediaObservationTarget> {
        self.active
            .as_ref()
            .and_then(Session::legacy)?
            .media_leases
            .keys()
            .filter(|slot| matches!(slot, MediaSlot::RemoteAudio(_)))
            .find_map(|slot| {
                self.media_observation_target(slot)
                    .filter(|target| target.source == source)
            })
    }

    pub(super) fn audio_source_authorized(&self, owner: u64, source: &str) -> bool {
        let active = self.active.as_ref().and_then(Session::legacy);
        let track = active.and_then(|active| active.state.source(source));
        if track.is_some_and(|track| {
            kind(track) != state::TrackKind::Audio
                || active.is_some_and(|active| track.participant_id == active.participant_id)
        }) {
            return false;
        }
        let selector = active.and_then(|active| {
            self.desired.audio.selected.iter().find(|selector| {
                selected(active, selector, state::TrackKind::Audio) == Some(source)
            })
        });
        self.resources
            .audio_source_authorized(crate::TrackOwner(owner), source, selector)
    }

    pub fn source_preparation(&self, slot: &MediaSlot) -> SourcePreparation<'_> {
        let target = match slot {
            MediaSlot::LocalVideo(name) | MediaSlot::LocalAudio(name) if self.desired.connected => {
                self.desired
                    .publications
                    .iter()
                    .find(|publication| {
                        publication.slot == *name && publication.kind == slot.kind()
                    })
                    .map(|publication| publication.track_id.as_str())
            }
            _ => None,
        };
        let readiness = self.active.as_ref().and_then(Session::legacy).map_or(
            SourceReadiness::Ready,
            |active| {
                if active.state.binding_profile() == state::validation::BindingProfile::Quic
                    && target.and_then(|track_id| self.resources.publication_video_codec(track_id))
                        == Some(crate::VideoCodecRequirement::Av1)
                    || active
                        .media_leases
                        .get(slot)
                        .is_some_and(|lease| lease.retirement_failed)
                    || active
                        .media_wanted
                        .get(slot)
                        .is_some_and(|want| matching_block(active, slot, want).is_some())
                {
                    SourceReadiness::Failed
                } else if active
                    .media_leases
                    .get(slot)
                    .is_some_and(|lease| lease.retired)
                    || active.media_retirement.as_ref().is_some_and(|retirement| {
                        retirement.leases.iter().any(|lease| lease.slot == *slot)
                    })
                    || active
                        .media_allocation
                        .as_ref()
                        .is_some_and(|allocation| allocation.wanted.contains_key(slot))
                    || active.media_wanted.contains_key(slot)
                        && !active.media_leases.contains_key(slot)
                {
                    SourceReadiness::Preparing
                } else {
                    SourceReadiness::Ready
                }
            },
        );
        SourcePreparation { target, readiness }
    }

    pub(super) fn media_observed(
        &mut self,
        generation: Generation,
        bindings: crate::client_sdp::Bindings,
    ) {
        if let Some(attempt) = self.attempt.as_mut()
            && attempt.generation == generation
        {
            let (Some(Ok(prepared)), Some(resources), Some(candidate)) = (
                attempt.media_preparation.as_mut(),
                attempt.resources.as_ref(),
                attempt
                    .candidate
                    .as_ref()
                    .and_then(|candidate| candidate.web.as_ref()),
            ) else {
                return;
            };
            if let Ok(observed) = crate::rtc_preparation::prepare_bootstrap_bindings(
                bindings,
                &resources.slots,
                &candidate.rtp,
            ) {
                for (slot, binding) in observed {
                    if matches!(
                        prepared.get(&slot),
                        Some(Err(crate::client_sdp::Error::IdentityPending))
                    ) {
                        prepared.insert(slot, binding);
                    }
                }
            }
            return;
        }
        let Some(active) = self
            .active
            .as_mut()
            .and_then(Session::legacy_mut)
            .filter(|active| active.generation == generation)
        else {
            return;
        };
        let slots = active
            .coordinates
            .values()
            .flatten()
            .chain(active.bootstrap_slots.values())
            .cloned()
            .collect::<Vec<_>>();
        let Ok(observed) = crate::rtc_preparation::prepare_bootstrap_bindings(
            bindings,
            &slots,
            &active.capabilities.rtp,
        ) else {
            return;
        };
        let Some(Ok(prepared)) = active.media_preparation.as_mut() else {
            return;
        };
        let mut changed = false;
        for (slot, binding) in observed {
            let receiver_changed = slot.direction() == crate::MediaDirection::ReceiveOnly
                && prepared
                    .get(&slot)
                    .and_then(|value| value.as_ref().ok())
                    .is_some_and(|expected| {
                        !binding.as_ref().is_ok_and(|actual| {
                            state::validation::bindings_equivalent(
                                Some(&expected.binding),
                                Some(&actual.binding),
                            )
                        })
                    });
            if receiver_changed
                && let Some(lease) = active
                    .media_leases
                    .get_mut(&slot)
                    .filter(|lease| !lease.retired)
            {
                let failure = state::Failure {
                    code: state::FailureCode::InternalFailure as i32,
                    diagnostic: "configured receiver changed unexpectedly".into(),
                };
                if let Some(offer) = lease.offer {
                    let _ = active.state.report_logical_receiver(
                        &lease.resource,
                        offer,
                        state::logical_receiver_report::Outcome::Failure(failure),
                    );
                } else if let Some(reference) = active.state.reference(&lease.resource) {
                    let _ = active.state.report_execution(reference, failure);
                }
                lease.retired = true;
                prepared.insert(slot, binding);
                changed = true;
                continue;
            }
            if matches!(
                prepared.get(&slot),
                Some(Err(crate::client_sdp::Error::IdentityPending))
            ) && !matches!(binding, Err(crate::client_sdp::Error::IdentityPending))
                && active
                    .media_leases
                    .get(&slot)
                    .is_none_or(|lease| lease.identity_pending && !lease.retired)
            {
                prepared.insert(slot, binding);
                changed = true;
            }
        }
        if changed {
            if project_retired_receivers(active, &mut self.snapshot) {
                self.snapshot.version = self.snapshot.version.saturating_add(1);
                self.notifications.push_back(Notification::SnapshotChanged);
            }
            self.intent_dirty = true;
            self.request_reconciliation();
        }
    }

    pub(super) fn media_allocated(
        &mut self,
        generation: Generation,
        operation: OperationId,
        slots: Vec<SlotBinding>,
        outcome: crate::client_sdp::ApplyOutcome,
        preparation: Result<crate::client_sdp::Bindings, crate::client_sdp::Error>,
    ) -> bool {
        let Some(active) = self
            .active
            .as_mut()
            .and_then(Session::legacy_mut)
            .filter(|active| {
                active.media_allocation.as_ref().is_some_and(|pending| {
                    crate::session_effect::completion_matches(
                        !active.signaling_terminal,
                        active.generation.get(),
                        pending.operation.get(),
                        generation.get(),
                        operation.get(),
                    )
                })
            })
        else {
            return false;
        };
        let Some(pending) = active.media_allocation.take() else {
            return true;
        };
        if let Err(error) = &preparation {
            agent_log!(self, Warn, "RTP allocation {operation:?} failed: {error:?}");
        }
        let correlated = slots.len() == pending.wanted.len()
            && slots
                .iter()
                .map(|slot| &slot.slot)
                .collect::<BTreeSet<_>>()
                .len()
                == slots.len()
            && slots
                .iter()
                .map(|slot| &slot.mid)
                .collect::<BTreeSet<_>>()
                .len()
                == slots.len()
            && slots.iter().all(|slot| {
                pending.wanted.contains_key(&slot.slot)
                    && slot.kind == slot.slot.kind()
                    && slot.direction == slot.slot.direction()
                    && pending.reserved.as_ref().is_none_or(|reserved| {
                        slot.mid == reserved.mid && slot.media_index == reserved.media_index
                    })
            });
        let mut geometry = active
            .coordinates
            .iter()
            .filter_map(|(slot, binding)| {
                binding
                    .as_ref()
                    .map(|binding| (slot.clone(), binding.clone()))
            })
            .collect::<BTreeMap<_, _>>();
        geometry.extend(
            active
                .bootstrap_slots
                .iter()
                .map(|(slot, binding)| (slot.clone(), binding.clone())),
        );
        if correlated {
            for slot in &slots {
                geometry.insert(slot.slot.clone(), slot.clone());
            }
        }
        let capacity_wait = outcome == crate::client_sdp::ApplyOutcome::NotApplied
            && slots.is_empty()
            && matches!(&preparation, Err(crate::client_sdp::Error::Capacity));
        let allocation_error = preparation.as_ref().err().cloned();
        let prepared = (outcome == crate::client_sdp::ApplyOutcome::Applied && correlated)
            .then(|| {
                preparation.and_then(|bindings| {
                    crate::rtc_preparation::prepare_bootstrap_bindings(
                        bindings,
                        &geometry.values().cloned().collect::<Vec<_>>(),
                        &active.capabilities.rtp,
                    )
                })
            })
            .transpose();
        if let Err(error) = &prepared {
            agent_log!(
                self,
                Warn,
                "RTP allocation {operation:?} facts rejected: {error:?}"
            );
        }
        let allocation_error = allocation_error.or_else(|| prepared.as_ref().err().cloned());
        let prepared = prepared.ok().flatten();
        let demand = self.selectors.receiver_demand(&active.state, &self.desired);
        for (slot, want) in pending.wanted {
            if capacity_wait
                && want.offer.is_some()
                && active.media_wanted.get(&slot) == Some(&want)
                && media_needed(active, &demand, &slot, &want)
            {
                // Only a confirmed release retries the same unmodified offer.
                active.media_capacity.wait(slot, want);
                continue;
            }
            let assigned = slots
                .iter()
                .find(|value| value.slot == slot)
                .filter(|_| correlated);
            let value = prepared
                .as_ref()
                .and_then(|prepared| prepared.get(&slot))
                .and_then(|value| value.as_ref().ok());
            let identity_pending = matches!(
                prepared.as_ref().and_then(|prepared| prepared.get(&slot)),
                Some(Err(crate::client_sdp::Error::IdentityPending))
            );
            if let Some(Err(error)) = prepared.as_ref().and_then(|prepared| prepared.get(&slot))
                && !identity_pending
            {
                agent_log!(
                    self,
                    Warn,
                    "RTP allocation {operation:?} for {slot:?} facts rejected: {error:?}"
                );
            }
            // Cold local SDP can select a codec absent from the applied
            // envelope in this direction. Do not credit an unusable lease.
            let complete = value.is_some_and(|value| {
                active.state.accepts_media(slot.direction(), &value.binding)
                    && binding_matches_format(
                        &value.binding,
                        want.allocation.format.as_ref(),
                        want.allocation.video_codec,
                    )
            });
            let accepted = crate::session_effect::credit_preparation(
                active.media_wanted.get(&slot) == Some(&want),
                media_needed(active, &demand, &slot, &want),
                identity_pending && want.allocation.format.is_none() || complete,
            );
            if let Some(assigned) = assigned {
                active
                    .coordinates
                    .insert(slot.clone(), Some(assigned.clone()));
                active
                    .media_leases
                    .entry(slot.clone())
                    .or_insert_with(|| MediaLease {
                        resource: want.resource.clone(),
                        mid: assigned.mid.clone(),
                        identity_pending,
                        retired: !accepted,
                        retirement_failed: false,
                        wire_retired: false,
                        source: want.source.clone(),
                        offer: want.offer,
                    });
            }
            if let Some(lease) = active.media_leases.get_mut(&slot)
                && lease.resource == want.resource
                && !accepted
            {
                lease.retired = true;
            }
            if accepted
                && let Some(value) = prepared.as_ref().and_then(|prepared| prepared.get(&slot))
            {
                let cache = active
                    .media_preparation
                    .get_or_insert_with(|| Ok(BTreeMap::new()));
                if cache.is_err() {
                    *cache = Ok(BTreeMap::new());
                }
                if let Ok(cache) = cache {
                    cache.insert(slot.clone(), value.clone());
                }
            }
            if accepted {
                active.media_blocked.remove(&slot);
            } else if active.media_wanted.get(&slot) == Some(&want)
                && media_needed(active, &demand, &slot, &want)
            {
                use crate::client_sdp::Error as PreparationError;
                let cause = prepared
                    .as_ref()
                    .and_then(|prepared| prepared.get(&slot))
                    .and_then(|result| result.as_ref().err())
                    .or(allocation_error.as_ref());
                let (code, message) = match cause {
                    Some(PreparationError::Capacity) => (
                        state::FailureCode::CapacityExceeded,
                        "Local media preparation exceeded capacity",
                    ),
                    Some(PreparationError::Envelope(_) | PreparationError::TransportChange)
                    | None => (
                        state::FailureCode::Incompatible,
                        "Local media preparation could not bind the negotiated format",
                    ),
                    _ => (
                        state::FailureCode::InternalFailure,
                        "Local media preparation failed",
                    ),
                };
                block_media(active, slot, want, code, message);
            }
        }
        self.intent_dirty = true;
        self.request_reconciliation();
        true
    }

    pub(super) fn media_retired(
        &mut self,
        generation: Generation,
        operation: OperationId,
        outcome: crate::client_sdp::ApplyOutcome,
        preparation: Result<crate::client_sdp::Bindings, crate::client_sdp::Error>,
    ) {
        let Some(active) = self
            .active
            .as_mut()
            .and_then(Session::legacy_mut)
            .filter(|active| {
                active.media_retirement.as_ref().is_some_and(|pending| {
                    crate::session_effect::completion_matches(
                        !active.signaling_terminal,
                        active.generation.get(),
                        pending.operation.get(),
                        generation.get(),
                        operation.get(),
                    )
                })
            })
        else {
            return;
        };
        let Some(pending) = active.media_retirement.take() else {
            return;
        };
        if let Err(error) = &preparation {
            agent_log!(self, Warn, "RTP retirement {operation:?} failed: {error:?}");
        }
        let applied = outcome == crate::client_sdp::ApplyOutcome::Applied
            && preparation.as_ref().is_ok_and(|bindings| {
                !bindings
                    .publications
                    .iter()
                    .chain(&bindings.receptions)
                    .any(|binding| pending.leases.iter().any(|lease| lease.mid == binding.mid))
            });
        for retired in pending.leases {
            if active
                .media_leases
                .get(&retired.slot)
                .is_some_and(|lease| lease.resource == retired.resource && lease.mid == retired.mid)
            {
                if applied {
                    active.media_leases.remove(&retired.slot);
                    active.media_capacity.release();
                } else if let Some(lease) = active.media_leases.get_mut(&retired.slot) {
                    lease.retirement_failed = true;
                }
            }
            let coordinate_retired = applied
                && active
                    .coordinates
                    .get(&retired.slot)
                    .and_then(Option::as_ref)
                    .is_some_and(|coordinate| coordinate.mid == retired.mid);
            if coordinate_retired {
                active.coordinates.insert(retired.slot.clone(), None);
            }
            if applied && let Some(Ok(prepared)) = active.media_preparation.as_mut()
                && prepared.get(&retired.slot).is_some_and(|value| match value {
                    Ok(value) => matches!(&value.binding.transport, Some(state::track_binding::Transport::Rtp(parameters)) if parameters.mid == retired.mid),
                    Err(_) => coordinate_retired,
                }) {
                prepared.remove(&retired.slot);
            }
        }
        if !applied {
            self.notifications.push_back(Notification::ServerError(
                "local media retirement was not confirmed".into(),
            ));
        }
        self.intent_dirty = true;
        self.request_reconciliation();
    }

    pub(super) fn progress_rtp_receiver(&mut self, channel: ChannelId, packet: Option<&[u8]>) {
        let Some(active) = self
            .active
            .as_mut()
            .and_then(Session::legacy_mut)
            .filter(|active| !active.signaling_terminal)
        else {
            return;
        };
        let Some(physical) = active.payloads.get_mut(&channel) else {
            return;
        };
        let Some(source) = installed_data_source(&active.state, physical) else {
            physical.rtp_receiver = None;
            return;
        };
        let (Some(receiver), crate::TopicChannel::Subscriber(subscriber)) =
            (&mut physical.rtp_receiver, &physical.registration)
        else {
            return;
        };
        if let Some(packet) = packet {
            let _ = receiver.push(self.data_now, self.data_now, packet);
        }
        rtp::drain(
            receiver,
            subscriber,
            &source.publication_id,
            self.data_now,
            |event| {
                let owners = self.resources.receive_data_event(
                    subscriber,
                    &source.publication_id,
                    event,
                    |owner| {
                        self.selectors
                            .contains_data_match(owner, &active.state, subscriber)
                    },
                );
                if !owners.is_empty() {
                    self.notifications
                        .push_back(Notification::DataReady { owners });
                }
            },
        );
    }

    fn apply_reliable_data_control(
        &mut self,
        control: state::NativeDataControl,
    ) -> Result<(), AgentError> {
        use crate::data_v1::{PublisherControl, ReceiverControl};
        use crate::ffi::ReliablePublishEvent;
        use state::native_data_control::Endpoint;
        let active = self
            .active
            .as_mut()
            .and_then(Session::legacy_mut)
            .filter(|active| active.reliable_data_enabled && !active.signaling_terminal)
            .ok_or(SignalingError::Malformed)?;
        let (owned, publisher) = match &control.endpoint {
            Some(Endpoint::Subscriber(frame)) => (frame.owned, false),
            Some(Endpoint::Publisher(frame)) => (frame.owned, true),
            None => return Ok(()),
        };
        let Some(channel) = active
            .state
            .resource_for_reference(owned)
            .and_then(|resource| active.payload_resources.get(resource))
        else {
            return Ok(());
        };
        let Some(physical) = active.payloads.get_mut(channel) else {
            return Ok(());
        };
        if publisher {
            let generation = active.scope.generation;
            if !active
                .state
                .eligible(&physical.resource)
                .is_some_and(|live| physical.current_data_publisher(generation, live))
            {
                return Ok(());
            }
            let (Some(PayloadSender::Quic(sender)), crate::TopicChannel::Publisher(registration)) =
                (&mut physical.sender, &physical.registration)
            else {
                return Ok(());
            };
            let Some(source) = sender.reliable_source() else {
                return Ok(());
            };
            if !self.desired.topics.publishers.contains(registration) {
                return Ok(());
            }
            let signaling = active.signaling_channel;
            let event = match sender.handle_publisher_control(
                generation,
                signaling,
                control,
                self.data_now,
            ) {
                Ok(PublisherControl::Admitted { unit_seq }) => {
                    ReliablePublishEvent::SourceAdmitted { unit_seq }
                }
                Ok(PublisherControl::Delivery(outcome)) => ReliablePublishEvent::Delivery {
                    unit_seq: outcome.unit_seq,
                    branch: outcome.branch.get(),
                    outcome: outcome.outcome.into(),
                },
                Ok(PublisherControl::Reply(response)) => {
                    if self.pending_signal.is_none() && self.signal_retry.is_none() {
                        let bytes = state::codec::encode_data_control(&response)
                            .map_err(|_| SignalingError::Encode)?;
                        self.send_native_signal(generation, signaling, bytes, false);
                    }
                    return Ok(());
                }
                _ => return Ok(()),
            };
            self.notifications.push_back(Notification::ReliableData {
                track_id: registration.topic.clone(),
                generation,
                source: source.get(),
                event,
            });
            return Ok(());
        }
        let Some(source) = current_reliable_source(&active.state, physical) else {
            return Ok(());
        };
        let (Some(receiver), crate::TopicChannel::Subscriber(subscriber)) =
            (&mut physical.data_v1_receiver, &physical.registration)
        else {
            return Ok(());
        };
        let (generation, signaling) = (active.scope.generation, active.signaling_channel);
        if let Ok(ReceiverControl::Expected {
            response,
            assembled,
        }) = receiver.handle_control(generation, signaling, control, self.data_now)
        {
            if let Some(unit) = assembled {
                Self::deliver_completed_data(
                    &mut self.resources,
                    &self.selectors,
                    &active.state,
                    &mut self.notifications,
                    subscriber,
                    &source.publication_id,
                    unit,
                );
            }
            // The parent retries expectations; never queue a stale outcome behind State.
            if self.pending_signal.is_none() && self.signal_retry.is_none() {
                let bytes = state::codec::encode_data_control(&response)
                    .map_err(|_| SignalingError::Encode)?;
                self.send_native_signal(generation, signaling, bytes, false);
            }
        }
        Ok(())
    }

    /// Native host hook. Call only when the environment supplies the same
    /// monotonic clock as its internal DATA capture provider.
    #[doc(hidden)]
    pub fn native_clock_probe(&mut self, now: core::time::Duration) {
        use state::{
            NativeClockControl, NativeClockEnable, NativeClockExchange,
            codec::{ClockDirection, encode_clock_control},
            native_clock_exchange::Message,
        };
        if self.pending_signal.is_some() || self.signal_retry.is_some() {
            return;
        }
        let Some(active) = self
            .active
            .as_ref()
            .and_then(Session::legacy)
            .filter(|active| !active.signaling_terminal)
        else {
            return;
        };
        let previous = self
            .native_probe
            .filter(|(generation, _, _)| *generation == active.generation);
        if previous
            .is_some_and(|(_, _, at)| now.saturating_sub(at) < core::time::Duration::from_secs(1))
        {
            return;
        }
        let candidates = || {
            active.payload_resources.keys().filter_map(|resource| {
                let owned = active.state.reference(resource)?;
                let epoch = native_capture_epoch(active, owned)?;
                Some((owned, epoch))
            })
        };
        let cursor = previous.map_or(0, |(_, owned, _)| owned);
        let Some((owned, clock_epoch)) = candidates()
            .filter(|(owned, _)| *owned > cursor)
            .min()
            .or_else(|| candidates().min())
        else {
            return;
        };
        let Ok(bytes) = encode_clock_control(
            &NativeClockControl {
                exchange: Some(NativeClockExchange {
                    owned,
                    clock_epoch,
                    message: Some(Message::Enable(NativeClockEnable {})),
                }),
            },
            ClockDirection::ClientToServer,
        ) else {
            return;
        };
        let (generation, channel) = (active.generation, active.signaling_channel);
        self.native_probe = Some((generation, owned, now));
        self.send_native_signal(generation, channel, bytes, false);
    }

    /// Native host hook for a binary control message from the current RTC
    /// generation. The clock sampler is never invoked for ordinary State.
    #[doc(hidden)]
    pub fn try_native_clock_frame(
        &mut self,
        generation: Generation,
        channel: ChannelId,
        payload: &[u8],
        mut sample: impl FnMut() -> Option<i64>,
    ) -> bool {
        use state::{
            NativeClockControl, NativeClockExchange, NativeClockReply,
            codec::{ClockDirection, decode_clock_control_frame, encode_clock_control},
            native_clock_exchange::Message,
        };
        let Some(active) = self
            .active
            .as_ref()
            .and_then(Session::legacy)
            .filter(|active| {
                active.generation == generation
                    && active.signaling_channel == channel
                    && !active.signaling_terminal
            })
        else {
            return false;
        };
        let Some(result) = decode_clock_control_frame(payload, ClockDirection::ServerToClient)
        else {
            return false;
        };
        if let Ok(frame) = result
            && let Some(NativeClockExchange {
                owned,
                clock_epoch,
                message: Some(Message::Challenge(challenge)),
            }) = frame.exchange
            && self
                .native_probe
                .is_some_and(|(current, probing, _)| current == generation && probing == owned)
            && native_capture_epoch(active, owned) == Some(clock_epoch)
            && self.pending_signal.is_none()
            && self.signal_retry.is_none()
            && let Some(received_nanos) = sample()
            && let Some(sent_nanos) = sample()
            && let Ok(bytes) = encode_clock_control(
                &NativeClockControl {
                    exchange: Some(NativeClockExchange {
                        owned,
                        clock_epoch,
                        message: Some(Message::Reply(NativeClockReply {
                            nonce: challenge.nonce,
                            received_nanos,
                            sent_nanos,
                        })),
                    }),
                },
                ClockDirection::ClientToServer,
            )
        {
            self.send_native_signal(generation, channel, bytes, false);
        }
        true
    }

    pub(super) fn apply_native(&mut self, payload: &[u8]) -> Result<(), AgentError> {
        if self.transport == Transport::Quic && state::datagram::is_catalog_result(payload) {
            let change = self
                .active
                .as_mut()
                .and_then(Session::legacy_mut)
                .and_then(|active| {
                    let generation = active.generation.get();
                    active
                        .state
                        .receive_quic_catalog(generation, payload, self.data_now)
                });
            return self.apply_native_changes(change.into_iter().collect());
        }
        let decoded = self
            .active
            .as_ref()
            .and_then(Session::legacy)
            .ok_or(SignalingError::Invalid("inactive Session"))?
            .state
            .decode_frame(payload)
            .map_err(|_| SignalingError::Malformed)?;
        let batch = match decoded {
            state::codec::NativeFrame::State(batch) => batch,
            state::codec::NativeFrame::Data(control) => {
                if self.transport == Transport::Quic {
                    return self.apply_reliable_data_control(control);
                }
                return Ok(());
            }
        };
        let changes = self
            .active
            .as_mut()
            .and_then(Session::legacy_mut)
            .ok_or(SignalingError::Invalid("inactive Session"))?
            .state
            .apply_batch(batch)?;
        self.apply_native_changes(changes)
    }

    pub(super) fn disclose_web_catalog(
        &mut self,
        disclosure: Option<pulsebeam_core::disclosure::CatalogDisclosure>,
    ) {
        for (owner, state) in self.catalogs.disclose_web(disclosure) {
            self.notify_catalog_watch(owner, state);
        }
    }

    pub(super) fn notify_catalog_watch(
        &mut self,
        owner: crate::TrackOwner,
        state: crate::ffi::WatchState,
    ) {
        if state.status.is_terminal() {
            self.notifications.push_back(Notification::CatalogWatchTerminated { owner: owner.id(), state });
        } else if !self.notifications.iter().any(|notification| matches!(notification, Notification::CatalogWatchChanged { owner: current } if *current == owner.id())) {
            self.notifications.push_back(Notification::CatalogWatchChanged { owner: owner.id() });
        }
    }

    pub(super) fn apply_native_changes(&mut self, changes: Vec<Change>) -> Result<(), AgentError> {
        let progress = !changes.is_empty();
        let mut discovery_changed = false;
        for change in changes {
            match change {
                Change::CatalogPage { room, problem } => {
                    let view = self
                        .active
                        .as_ref()
                        .and_then(Session::legacy)
                        .and_then(|active| active.state.catalog_control())
                        .and_then(|control| control.catalog(&room));
                    if let Some(view) = view {
                        for (owner, state) in
                            self.catalogs.apply_shared(&room, view, problem.as_ref())
                        {
                            self.notify_catalog_watch(owner, state);
                        }
                    }
                }
                Change::Session => {
                    let Some(active) = self.active.as_mut().and_then(Session::legacy_mut) else {
                        break;
                    };
                    let Some(session) = active.state.session().cloned() else {
                        continue;
                    };
                    if let Some(grant) = &session.authorization {
                        let generation = active.generation;
                        let scope = core::num::NonZeroU64::new(grant.revision);
                        if let Some(control) = active.state.catalog_control_mut()
                            && scope > control.catalog_scope()
                        {
                            if control.catalog_scope().is_some() {
                                for owner in self.catalogs.disconnect() {
                                    self.notifications.push_back(
                                        Notification::CatalogWatchChanged { owner: owner.id() },
                                    );
                                }
                            }
                            control
                                .set_catalog_scope(generation.get(), scope, self.data_now)
                                .map_err(|_| {
                                    SignalingError::Invalid("unexpected catalog generation")
                                })?;
                        }
                        active.scope.authorization_revision =
                            active.scope.authorization_revision.max(grant.revision);
                        active.authorization_expires_at = Some(grant.expires_at_unix_seconds);
                        self.snapshot.authorization_expires_at = active.authorization_expires_at;
                    }
                    if active.room_id.is_some()
                        && active.room_id == self.snapshot.desired_room
                        && session.closed.is_none()
                    {
                        active.scope.successor = session.successor_receipt;
                    }
                    if let Some(reason) = session.closed {
                        let failure = match state::CloseReason::try_from(reason).ok() {
                            Some(
                                state::CloseReason::ReconstructionRequired
                                | state::CloseReason::InternalError,
                            ) => Failure::transient(session.diagnostic),
                            Some(
                                state::CloseReason::AuthorizationExpired
                                | state::CloseReason::AuthorizationRevoked,
                            ) => Failure {
                                class: FailureClass::Authorization,
                                message: session.diagnostic,
                            },
                            Some(state::CloseReason::ParticipantReplaced) => Failure {
                                class: FailureClass::ParticipantSuperseded,
                                message: session.diagnostic,
                            },
                            _ => Failure::protocol(session.diagnostic),
                        };
                        if failure.class == FailureClass::Transient {
                            let generation = active.generation;
                            self.fence_signaling(generation);
                            self.start_attempt(AttemptMode::Replace);
                        } else {
                            self.fail_terminal(failure);
                        }
                        return Ok(());
                    }
                    self.commit_renewal();
                    self.request_reconciliation();
                }
                Change::Participant(id) => {
                    discovery_changed = true;
                    let Some(active) = self.active.as_ref().and_then(Session::legacy) else {
                        continue;
                    };
                    if Some(&id.room_id) == active.room_id.as_ref()
                        && id.participant_id != active.participant_id
                    {
                        if active.state.participants().contains_key(&id) {
                            self.snapshot.participants.insert(
                                id.participant_id.clone(),
                                crate::Participant {
                                    id: id.participant_id.clone(),
                                },
                            );
                        } else {
                            self.snapshot.participants.remove(&id.participant_id);
                        }
                        let tracks = active
                            .state
                            .tracks()
                            .values()
                            .filter(|track| {
                                track.room_id == id.room_id
                                    && track.participant_id == id.participant_id
                            })
                            .cloned()
                            .collect::<Vec<_>>();
                        for track in tracks {
                            self.project_native_track(&track.publication_id);
                        }
                    }
                    self.intent_dirty = true;
                }
                Change::Track(id) => {
                    discovery_changed = true;
                    self.project_native_track(&id);
                    self.logs.write(
                        log::Level::Debug,
                        module_path!(),
                        format_args!(
                            "Native track discovery changed: generation={:?} present={}",
                            self.snapshot.generation,
                            self.snapshot.publications.contains_key(&id)
                        ),
                    );
                    self.intent_dirty = true;
                }
                Change::InitialComplete => {
                    self.intent_dirty = true;
                }
                Change::Owned {
                    resource,
                    retired_binding,
                    state: confirmed,
                    new_evaluation,
                    evaluates_current,
                    ..
                } => {
                    if let Resource::SubscriptionSelector(owner) = &resource {
                        if let Some(active) = self.active.as_ref().and_then(Session::legacy) {
                            self.selectors
                                .observe_memberships(crate::TrackOwner(*owner), &active.state);
                        }
                        let owner = crate::TrackOwner(*owner);
                        if self.resources.has_data_set(owner)
                            && let Some(active) = self.active.as_ref().and_then(Session::legacy)
                        {
                            let selector = self.selectors.state(owner, Some(&active.state));
                            let failure = selector.and_then(|selector| match selector.status {
                                crate::SelectorStatus::Overflow => {
                                    Some(crate::ffi::ErrorInfo::new(
                                        crate::ffi::ErrorCode::CapacityExceeded,
                                        "Data set selector capacity exceeded",
                                    ))
                                }
                                crate::SelectorStatus::Rejected => selector.error,
                                _ => None,
                            });
                            let ready = if let Some(error) = failure {
                                self.resources.terminate_data_set(owner, error)
                            } else {
                                self.resources.revoke_data_set_memberships(owner, |source| {
                                    self.selectors.contains_data_source(
                                        owner,
                                        &active.state,
                                        source,
                                    )
                                })
                            };
                            if ready {
                                self.notifications.push_back(Notification::DataReady {
                                    owners: vec![owner.id()],
                                });
                            }
                        }
                        self.intent_dirty = true;
                    }
                    if matches!(
                        resource,
                        Resource::LogicalData(_) | Resource::ByteReception(_)
                    ) {
                        if evaluates_current {
                            self.apply_data_read_failure(&resource, &confirmed)?;
                        }
                        self.intent_dirty = true;
                    }
                    if let Some(rejection) = &confirmed.rejection {
                        if new_evaluation {
                            let message = if rejection.diagnostic.is_empty()
                                || matches!(resource, Resource::LogicalData(_))
                            {
                                alloc::format!("resource rejected: {:?}", rejection.code())
                            } else {
                                rejection.diagnostic.clone()
                            };
                            agent_log!(
                                self,
                                Warn,
                                "Native resource rejected: kind={} code={:?}",
                                resource.diagnostic_kind(),
                                rejection.code()
                            );
                            self.notifications
                                .push_back(Notification::ServerError(message));
                        }
                    } else {
                        self.snapshot.accepted_intent_revision = self
                            .snapshot
                            .accepted_intent_revision
                            .max(confirmed.evaluated_revision);
                    }
                    let Some(active) = self.active.as_mut().and_then(Session::legacy_mut) else {
                        continue;
                    };
                    // Rotating a denied RTP binding would replace its evaluated declaration
                    // and retry the denial without a change in intent.
                    let denied_rtp_publication = evaluates_current
                        && matches!(
                            resource,
                            Resource::Publication {
                                kind: state::TrackKind::Audio | state::TrackKind::Video,
                                ..
                            }
                        )
                        && matches!(&confirmed.value, Some(state::confirmed_state::Value::Absent(absent))
                            if absent.reason() == state::AbsenceReason::CreateRejected)
                        && confirmed.rejection.as_ref().is_some_and(|failure| {
                            failure.code() == state::FailureCode::PermissionDenied
                        });
                    if !denied_rtp_publication
                        && matches!(
                            confirmed.value,
                            Some(state::confirmed_state::Value::Absent(_))
                        )
                    {
                        for (slot, lease) in active
                            .media_leases
                            .iter_mut()
                            .filter(|(_, lease)| lease.resource == resource)
                        {
                            if matches!(&confirmed.value, Some(state::confirmed_state::Value::Absent(absent))
                                if absent.reason == state::AbsenceReason::SourceEnded as i32)
                                && let Some(source) = lease.source.as_deref()
                            {
                                self.resources.end_audio_source_observations(source);
                            }
                            if matches!(resource, Resource::Reception(_)) {
                                if active.web_resource_channel.is_some()
                                    && !active.state.retaining(&resource)
                                {
                                    lease.retired = true;
                                }
                                if active
                                    .media_preparation
                                    .as_ref()
                                    .and_then(|cache| cache.as_ref().ok())
                                    .and_then(|cache| cache.get(slot))
                                    .and_then(|value| value.as_ref().ok())
                                    .is_some_and(|value| {
                                        state::validation::bindings_equivalent(
                                            Some(&value.binding),
                                            retired_binding.as_deref(),
                                        )
                                    })
                                {
                                    lease.wire_retired = true;
                                }
                            } else {
                                lease.retired = true;
                            }
                        }
                        self.intent_dirty = true;
                    } else if matches!(&resource, Resource::Reception(_))
                        && matches!(confirmed.value.as_ref(), Some(state::confirmed_state::Value::Owned(live))
                            if live.execution == state::ExecutionStatus::WaitingForSource as i32)
                    {
                        self.intent_dirty = true;
                    }
                    if matches!(resource, Resource::LogicalReception(_)) {
                        self.intent_dirty = true;
                    }
                    if let Resource::Reception(slot) | Resource::LogicalReception(slot) = &resource
                        && let Some(coordinate) =
                            active.coordinates.get(slot).and_then(Option::as_ref)
                    {
                        let mappings = if slot.kind() == crate::MediaKind::Audio {
                            &mut self.snapshot.audio_mapping
                        } else {
                            &mut self.snapshot.video_mapping
                        };
                        let track = if active.web_resource_channel.is_some()
                            || matches!(resource, Resource::LogicalReception(_))
                        {
                            receiver_track(active, slot)
                        } else {
                            active
                                .state
                                .eligible(&resource)
                                .and_then(|live| live.track.as_ref())
                        };
                        if let Some(track) = track {
                            mappings.insert(coordinate.media_index, track.publication_id.clone());
                        } else {
                            mappings.remove(&coordinate.media_index);
                        }
                    }
                    if let Some(channel) = active.payload_resources.get(&resource).copied() {
                        let generation = active.generation;
                        if matches!(resource, Resource::ByteReception(_))
                            && let Some(physical) = active.payloads.get_mut(&channel)
                        {
                            if installed_data_source(&active.state, physical).is_some() {
                                if physical.rtp_receiver.is_none()
                                    && let state::DataV1Binding::Sctp(parameters) = physical.data_v1
                                {
                                    physical.rtp_receiver = active
                                        .data_preparations
                                        .get(&channel)
                                        .and_then(|result| result.as_ref().ok())
                                        .and_then(|prepared| {
                                            rtp::Channel::prepare(
                                                channel, generation, parameters, prepared,
                                            )
                                        })
                                        .and_then(|channel| {
                                            rtp::receiver(channel, &physical.registration)
                                        })
                                        .map(Box::new);
                                }
                                continue;
                            }
                            let retired_current = retired_binding
                                .as_deref()
                                .and_then(state::DataV1Binding::from_track)
                                == Some(physical.data_v1);
                            if evaluates_current || retired_current {
                                physical.clear_receiver();
                            }
                            if retired_current
                                && confirmed.rejection.is_none()
                                && matches!(&confirmed.value, Some(state::confirmed_state::Value::Absent(absent))
                                    if absent.reason() == state::AbsenceReason::SourceEnded)
                            {
                                physical.restart = true;
                            }
                            if retired_current && physical.state == PayloadState::Active {
                                physical.state = PayloadState::Closing;
                                self.effects
                                    .push_back(Effect::Rtc(RtcEffect::CloseDataChannel {
                                        generation: active.generation,
                                        channel,
                                    }));
                            }
                            continue;
                        }
                        if let Some(physical) = active.payloads.get_mut(&channel)
                            && let Some(offer) = physical.offer
                        {
                            let current = active
                                .state
                                .logical_offer(&resource)
                                .filter(|(current, _)| *current == offer)
                                .map(|(_, state)| state);
                            if let Some(logical) = current {
                                let prepared = active
                                    .data_preparations
                                    .get(&channel)
                                    .and_then(|result| result.as_ref().ok());
                                physical.install_data_receiver(
                                    active.scope.generation,
                                    channel,
                                    logical,
                                    prepared,
                                    active
                                        .reliable_data_enabled
                                        .then_some((offer.reference, active.signaling_channel)),
                                );
                                continue;
                            }
                            if retire_quic_payload(active, &resource, channel, &mut self.effects) {
                                continue;
                            }
                            let Some(physical) = active.payloads.get_mut(&channel) else {
                                continue;
                            };
                            physical.clear_receiver();
                            if physical.state == PayloadState::Active {
                                physical.state = PayloadState::Closing;
                                self.effects
                                    .push_back(Effect::Rtc(RtcEffect::CloseDataChannel {
                                        generation: active.generation,
                                        channel,
                                    }));
                            }
                            continue;
                        }
                        if let Some(state::confirmed_state::Value::Absent(absent)) =
                            &confirmed.value
                        {
                            if retire_quic_payload(active, &resource, channel, &mut self.effects) {
                                self.intent_dirty = true;
                                continue;
                            }
                            if let Some(physical) = active.payloads.get_mut(&channel) {
                                let reason = absent.reason;
                                physical.restart =
                                    matches!(
                                        state::AbsenceReason::try_from(reason),
                                        Ok(state::AbsenceReason::Removed
                                            | state::AbsenceReason::Gone)
                                    ) || matches!(resource, Resource::Publication { .. })
                                        && reason == state::AbsenceReason::SourceEnded as i32;
                                if physical.state == PayloadState::Active {
                                    physical.state = PayloadState::Closing;
                                    self.effects.push_back(Effect::Rtc(
                                        RtcEffect::CloseDataChannel {
                                            generation: active.generation,
                                            channel,
                                        },
                                    ));
                                }
                            }
                            self.intent_dirty = true;
                        }
                    }
                }
            }
        }
        self.snapshot.catalog_revision = self.snapshot.catalog_revision.saturating_add(1);
        self.bump_snapshot();
        self.notifications.push_back(Notification::SnapshotChanged);
        if discovery_changed {
            self.refresh_resources()?;
        }
        if progress {
            self.request_reconciliation();
        }
        Ok(())
    }

    fn project_native_track(&mut self, id: &str) {
        self.snapshot.remote_tracks.remove(id);
        self.snapshot.publications.remove(id);
        let Some(active) = self.active.as_ref().and_then(Session::legacy) else {
            return;
        };
        let Some(track) = active.state.tracks().get(id).filter(|track| {
            Some(&track.room_id) == active.room_id.as_ref()
                && track.participant_id != active.participant_id
        }) else {
            return;
        };
        let Some(spec) = crate::TrackSpec::from_state(track) else {
            return;
        };
        if let Some(kind) = spec.media_kind() {
            self.snapshot.publications.insert(
                id.into(),
                crate::Publication {
                    id: id.into(),
                    participant_id: track.participant_id.clone(),
                    kind,
                    track_id: track.track_id.clone(),
                },
            );
        }
        if let Some(participant) = active
            .state
            .source_participant(&ParticipantKey::from(track))
        {
            self.snapshot.remote_tracks.insert(
                id.into(),
                crate::RemoteTrack {
                    id: id.into(),
                    participant_id: participant.participant_id.clone(),
                    spec,
                },
            );
        }
    }
}
