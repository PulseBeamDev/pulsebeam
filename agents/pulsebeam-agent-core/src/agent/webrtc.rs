use super::*;

pub(super) mod packets;
pub(super) mod rtp;
mod source_failure;
#[cfg(test)]
mod tests;
use crate::webrtc_state::{Change, Offer, Resource};
use pulsebeam_proto::state;

pub(super) const STATE_MEMORY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, PartialEq)]
enum PayloadPlan {
    Publish {
        clock: u32,
        options: state::OpaqueOptions,
    },
    Receive {
        clock: u32,
        topic: Option<crate::TopicSubscriber>,
    },
}

impl PayloadPlan {
    fn clock(&self) -> u32 {
        match self {
            Self::Publish { clock, .. } | Self::Receive { clock, .. } => *clock,
        }
    }

    fn delivery(&self) -> Option<i32> {
        match self {
            Self::Publish { options, .. } => options.topic_delivery,
            Self::Receive { topic, .. } => topic.as_ref().map(|topic| topic.mode.delivery().into()),
        }
    }
}

pub(super) struct PayloadChannel {
    pub resource: Resource,
    plan: PayloadPlan,
    pub(super) sequence: u16,
    pub stream: u16,
    pub state: PayloadState,
    pub restart: bool,
    pub offer: Option<Offer>,
    pub(super) parameters: state::SctpRtpParameters,
    pub(super) rtp_receiver: Option<rtp::Receiver>,
    pub(super) sender: Option<Box<rtp::Sender>>,
}

impl PayloadChannel {
    pub(super) fn publishes(&self, topic: &crate::TopicPublisher) -> bool {
        matches!(&self.resource, Resource::Publication {track_id,..} if *track_id == topic.topic)
            && self.plan.delivery() == Some(topic.mode.delivery().into())
    }

    pub(super) fn subscriber(&self) -> Option<&crate::TopicSubscriber> {
        match &self.plan {
            PayloadPlan::Receive { topic, .. } => topic.as_ref(),
            _ => None,
        }
    }

    pub(super) fn clear_receiver(&mut self) {
        self.rtp_receiver = None;
    }

    pub(super) fn data_publisher(
        &mut self,
        generation: Generation,
        channel_id: ChannelId,
        live: &state::LiveResource,
        prepared: Option<&crate::PreparedDataChannel>,
    ) -> Option<&mut rtp::Sender> {
        let channel = self.prepared_publisher(generation, channel_id, live, prepared)?;
        Some(
            self.sender
                .get_or_insert_with(|| Box::new(rtp::Sender::new(channel))),
        )
    }

    pub(super) fn prepared_publisher(
        &self,
        generation: Generation,
        channel: ChannelId,
        live: &state::LiveResource,
        prepared: Option<&crate::PreparedDataChannel>,
    ) -> Option<rtp::Channel> {
        self.accepted_publisher(live)?;
        if self.sender.is_some() && !self.current_data_publisher(generation, live) {
            return None;
        }
        rtp::Channel::prepare(channel, generation, self.parameters, prepared?)
    }

    pub(super) fn topic_sender_live(
        &self,
        generation: Generation,
        state: &crate::webrtc_state::WebRtcState,
        desired: &DesiredState,
    ) -> bool {
        self.sender.is_some()
            && state
                .eligible(&self.resource)
                .is_some_and(|live| self.current_data_publisher(generation, live))
            && desired
                .topics
                .publishers
                .iter()
                .any(|publisher| self.publishes(publisher))
    }

    fn current_data_publisher(&self, generation: Generation, live: &state::LiveResource) -> bool {
        self.accepted_publisher(live).is_some()
            && self
                .sender
                .as_ref()
                .is_some_and(|sender| sender.channel.matches_binding(generation, self.parameters))
    }

    pub(super) fn settle_data_sender(&mut self, now: Duration, retiring: bool) {
        if let Some(sender) = &mut self.sender {
            sender.expire(now, retiring);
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

    fn binding(&self) -> state::TrackBinding {
        self.parameters.track_binding()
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
    allocation: crate::client_sdp::Allocation,
}

pub(super) struct MediaBlocked {
    want: MediaWant,
    error: crate::ffi::ErrorInfo,
}

fn matching_block<'a>(
    session: &'a WebRtcSession,
    slot: &MediaSlot,
    want: &MediaWant,
) -> Option<&'a MediaBlocked> {
    session
        .media_blocked
        .get(slot)
        .filter(|blocked| blocked.want == *want)
}

fn block_media(
    session: &mut WebRtcSession,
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
    session
        .media_blocked
        .insert(slot, MediaBlocked { want, error });
}

pub(super) fn receiver_preparation_error<'a>(
    session: &'a WebRtcSession,
    resource: &Resource,
) -> Option<&'a crate::ffi::ErrorInfo> {
    let Resource::LogicalReception(slot) = resource else {
        return None;
    };
    let want = session.media_wanted.get(slot)?;
    let blocked = matching_block(session, slot, want)?;
    let (_, logical) = session.state.logical_offer(resource)?;
    // A Web lookup and its physical receiver have separate resource keys.
    let matches = matches!(&want.resource, Resource::Reception(receiver) if receiver == slot)
        && want.source.as_ref() == Some(&logical.source.as_ref()?.publication_id);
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

    pub(super) fn limits(&self, state: &WebRtcState, matches: &[super::SelectorMatch]) -> bool {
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
    session: &WebRtcSession,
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
        allocation: crate::client_sdp::Allocation {
            slot: slot.clone(),
            format,
            video_codec: None,
        },
    })
}

fn media_publication(track: &state::Track, kind: crate::MediaKind) -> crate::Publication {
    crate::Publication {
        id: track.publication_id.clone(),
        participant_id: track.participant_id.clone(),
        kind,
        track_id: track.track_id.clone(),
    }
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
    session: &'a WebRtcSession,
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

fn source_format<'a>(session: &'a WebRtcSession, source: &str) -> Option<&'a state::CodecFormat> {
    match session.state.source(source)?.kind.as_ref()? {
        state::track::Kind::Audio(track) => track.format.as_ref(),
        state::track::Kind::Video(track) => track.format.as_ref(),
        _ => None,
    }
}

fn binding_matches_format(
    slot: &MediaSlot,
    binding: &state::TrackBinding,
    expected: Option<&state::CodecFormat>,
    video_codec: Option<crate::VideoCodecRequirement>,
) -> bool {
    let Some(state::track_binding::Transport::Rtp(rtp)) = binding.transport.as_ref() else {
        return false;
    };
    rtp.codec
        .as_ref()
        .and_then(state::RtpCodecParameters::media_format)
        .is_some_and(|format| {
            expected
                .is_none_or(|expected| crate::client_sdp::matches_format(slot, expected, format))
                && video_codec.is_none_or(|codec| codec.matches(format))
        })
}

fn rtp(
    session: &mut WebRtcSession,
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
    let incompatible = prepared.is_some_and(|prepared| {
        !binding_matches_format(slot, &prepared.binding, expected, video_codec)
    });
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
                        "WebRTC bootstrap media lease awaits preparation: kind={} pending={pending}",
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
            },
        );
    }
    Some(prepared.binding.clone())
}

fn receive_rtp(
    session: &mut WebRtcSession,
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
    session: &WebRtcSession,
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
    session: &'a WebRtcSession,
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
    session: &'a WebRtcSession,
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
    session: &WebRtcSession,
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
}

fn payload(
    session: &mut WebRtcSession,
    resource: &Resource,
    plan: PayloadPlan,
    offer: Option<Offer>,
    ids: &mut IdGenerator,
    effects: &mut VecDeque<Effect>,
) -> Option<state::TrackBinding> {
    if let Some(delivery) = plan.delivery()
        && !session
            .capabilities
            .data_delivery
            .iter()
            .any(|value| i32::from(*value) == delivery)
    {
        return None;
    }
    let channel = if let Some(channel) = session.payload_resources.get(resource).copied() {
        let physical = session.payloads.get_mut(&channel)?;
        if physical.offer != offer || physical.state != PayloadState::Active {
            return None;
        }
        if physical.plan != plan {
            let PayloadPlan::Receive { clock, topic } = &plan else {
                return None;
            };
            if !matches!(&physical.plan, PayloadPlan::Receive {clock: old, ..} if old == clock) {
                return None;
            }
            if let Some(receiver) = &mut physical.rtp_receiver {
                receiver.set_topic(topic.as_ref())?;
            }
            physical.plan = plan;
        }
        channel
    } else {
        // Firefox can leave maxChannels null after opening the control stream.
        // Propose a legal ID, but only bind it after this channel's own preparation.
        let capacity = session
            .data_preparations
            .get(&session.signaling_channel)?
            .as_ref()
            .ok()?
            .association_max_channels;
        let available = |id: u32| id < u32::from(u16::MAX) && capacity.is_none_or(|max| id < max);
        let channel = loop {
            let candidate = ids.channel();
            if candidate != session.signaling_channel && !session.payloads.contains_key(&candidate)
            {
                break candidate;
            }
        };
        // Reserve the upper SSRC half for receiver reports. A stream reset never reuses a channel ID.
        let primary = u32::try_from(channel.get())
            .ok()
            .filter(|id| *id < (1 << 31))?;
        let stream = if session
            .reusable_streams
            .first()
            .is_some_and(|stream| available(u32::from(*stream)))
        {
            session.reusable_streams.pop_first()?
        } else {
            if !available(session.next_stream) {
                return None;
            }
            let stream = u16::try_from(session.next_stream).ok()?;
            session.next_stream = session.next_stream.checked_add(1)?;
            stream
        };
        let parameters = state::SctpRtpInstance {
            stream_id: u32::from(stream),
            primary,
            rtcp_sender: primary | (1 << 31),
        }
        .install(plan.clock(), session.state.sctp_packet_bytes());
        session.payloads.insert(
            channel,
            PayloadChannel {
                resource: resource.clone(),
                plan,
                sequence: pulsebeam_proto::data_endpoint::SCTP_PUBLISH_INITIAL_SEQUENCE,
                stream,
                state: PayloadState::Active,
                restart: false,
                offer,
                parameters,
                rtp_receiver: None,
                sender: None,
            },
        );
        session.payload_resources.insert(resource.clone(), channel);
        effects.push_back(Effect::Rtc(RtcEffect::CreateDataChannel {
            generation: session.generation,
            channel,
            specification: DataChannelSpec {
                label: format!("webrtc/payload/{}", channel.get()),
                ordered: false,
                reliability: DataChannelReliability::MaxRetransmits(0),
                negotiated_id: Some(stream),
            },
        }));
        channel
    };
    let physical = session.payloads.get(&channel)?;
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

pub(super) fn project_retired_receivers(session: &WebRtcSession, snapshot: &mut Snapshot) -> bool {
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
    session: &mut WebRtcSession,
    logs: &mut crate::logging::LogBuffer,
    desired: &DesiredState,
    resources: &crate::track::TrackResources,
    selectors: &super::selectors::Selectors,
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
        let video_codec = if kind == crate::MediaKind::Video {
            resources.publication_video_codec(&value.track_id)
        } else {
            None
        };
        if let Some(mut want) = media_want(session, resource.clone(), &slot, None) {
            want.allocation.video_codec = video_codec;
            media.insert(slot.clone(), want);
        }
        let binding = rtp(session, logs, &resource, &slot, None, video_codec);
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
    for video in &desired.video {
        let slot = MediaSlot::RemoteVideo(video.slot);
        let receive = Some(video_receive(video));
        let track = if let Some(selector) = &video.selector {
            // A lookup identifies the source. Preferences belong to the installed receiver.
            let lookup_settings =
                Some(state::resource_settings::Receive::Video(Default::default()));
            let spec = logical_subscription(selector, state::TrackKind::Video, lookup_settings);
            let lookup = Resource::LogicalReception(slot.clone());
            wanted.insert(lookup, spec);
            let Some(source) = selected(session, selector, state::TrackKind::Video) else {
                continue;
            };
            source.to_owned()
        } else {
            video.publication_id.clone()
        };
        let track = &track;
        let resource = Resource::Reception(slot.clone());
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
    // Keep exact assignments stable until the receiver is installed.
    for (slot, want) in &session.media_wanted {
        if let MediaSlot::RemoteAudio(index) = slot
            && !occupied.contains(index)
            && let Some(source) = &want.source
            && audio.remove(source)
        {
            occupied.insert(*index);
            assigned.push((*index, source.clone()));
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
    for id in audio {
        assigned.push((free(&mut occupied)?, id));
    }
    for (index, id) in assigned {
        let slot = MediaSlot::RemoteAudio(index);
        let resource = Resource::Reception(slot.clone());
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
    let mut data = BTreeMap::new();
    for (label, clock, options) in desired.data_publishers().filter(|_| joined) {
        data.insert(
            Resource::Publication {
                kind: state::TrackKind::Data,
                track_id: label.clone(),
            },
            PayloadPlan::Publish {
                clock: clock.into(),
                options,
            },
        );
    }
    let mut preparing_web_bytes = BTreeSet::new();
    for (selector, demand) in
        desired.source_demand(resources, selectors.inherited_data(&session.state))
    {
        let resource = Resource::LogicalData(selector.clone());
        wanted.insert(
            resource.clone(),
            logical_subscription(&selector, state::TrackKind::Data, None),
        );
        let Some((offer, logical)) = session.state.logical_offer(&resource) else {
            continue;
        };
        let Some(track) = logical.source.as_ref() else {
            continue;
        };
        let Some(state::track::Kind::Data(format)) = track.kind.as_ref() else {
            continue;
        };
        if session.room_id.as_ref() == Some(&track.room_id)
            && session.participant_id == track.participant_id
        {
            continue;
        }
        let mode = demand.mode(format);
        let topic = mode.map(|mode| crate::TopicSubscriber {
            room: selector.room.clone(),
            participant_id: selector.participant_id.clone(),
            topic: selector.track_id.clone(),
            mode,
        });
        let receive = demand.target(mode);
        if (topic.is_none() && !demand.wants_packets())
            || (receive.is_some() && !format.require_descriptor)
        {
            continue;
        }
        let plan = PayloadPlan::Receive {
            clock: format.clock_rate,
            topic,
        };
        let (publication, room) = (track.publication_id.clone(), track.room_id.clone());
        let resource = Resource::ByteReception(selector);
        if let Some(channel) = session.payload_resources.get(&resource).copied() {
            let Some(physical) = session.payloads.get_mut(&channel) else {
                continue;
            };
            if physical.offer != Some(offer) || physical.restart {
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
        preparing_web_bytes.insert(resource.clone());
        if let Some(binding) = payload(session, &resource, plan, Some(offer), ids, effects) {
            wanted.insert(
                resource,
                subscription(publication, room, state::TrackKind::Data, binding, receive),
            );
        }
    }
    let released = session
        .payload_resources
        .iter()
        .filter(|(resource, channel)| {
            if let Some(plan) = data.get(*resource) {
                return session
                    .payloads
                    .get(*channel)
                    .is_some_and(|physical| physical.plan != *plan || physical.restart)
                    && !session.state.retaining(resource);
            }
            !wanted.contains_key(*resource) && !preparing_web_bytes.contains(*resource)
        })
        .map(|(resource, channel)| (resource.clone(), *channel))
        .collect::<Vec<_>>();
    for (resource, channel) in released {
        session.state.stage(resource.clone(), None)?;
        if session.state.retaining(&resource) {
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
        let (Resource::Publication { track_id, .. }, PayloadPlan::Publish { options, .. }) =
            (&resource, &registration)
        else {
            continue;
        };
        if let Some(binding) = payload(session, &resource, registration.clone(), None, ids, effects)
        {
            wanted.insert(
                resource.clone(),
                publication(
                    track_id,
                    true,
                    state::publication_spec::Kind::Data(state::DataPublication {
                        opaque: Some(*options),
                        binding: Some(binding),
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
                    "WebRTC resource no longer wanted: generation={:?} kind={}",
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
                    "WebRTC media publication wanted: generation={:?}",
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
    session: &WebRtcSession,
    desired: &DesiredState,
    slot: &MediaSlot,
    want: &MediaWant,
) -> bool {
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
    session: &mut WebRtcSession,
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
            session.state.stage(lease.resource.clone(), None)?;
        }
    }
    retire_media(session, ids, effects);
    Ok(())
}

pub(super) fn logical_payload<'a>(
    session: &'a WebRtcSession,
    resource: &Resource,
) -> Option<&'a PayloadChannel> {
    let (offer, _) = session.state.logical_offer(resource)?;
    let Resource::LogicalData(selector) = resource else {
        return None;
    };
    let key = Resource::ByteReception(selector.clone());
    let physical = session.payloads.get(session.payload_resources.get(&key)?)?;
    (physical.offer == Some(offer)).then_some(physical)
}

pub(super) fn logical_payload_ready(session: &WebRtcSession, resource: &Resource) -> bool {
    logical_payload(session, resource)
        .is_some_and(|physical| message_receiver_ready(session, physical))
}

pub(super) fn message_receiver_ready(session: &WebRtcSession, physical: &PayloadChannel) -> bool {
    physical
        .rtp_receiver
        .as_ref()
        .is_some_and(|receiver| receiver.messages.is_some())
        && installed_data_source(&session.state, physical).is_some()
}

fn installed_data_source<'a>(
    webrtc: &'a crate::webrtc_state::WebRtcState,
    physical: &PayloadChannel,
) -> Option<&'a state::Track> {
    let Resource::ByteReception(selector) = &physical.resource else {
        return None;
    };
    let (offer, logical) = webrtc.logical_offer(&Resource::LogicalData(selector.clone()))?;
    let live = webrtc.eligible(&physical.resource)?;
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
    Some(track)
}

pub(super) fn release_payload(
    session: &mut WebRtcSession,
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
    session: &mut WebRtcSession,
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
            lease.retired && !lease.retirement_failed && !session.state.retaining(&lease.resource)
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
    session: &mut WebRtcSession,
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
                        &allocation.slot,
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

pub(super) struct ReceiverRoute {
    pub(super) target: crate::MediaObservationTarget,
    pub(super) waiting: bool,
}

impl ReceiverRoute {
    pub(super) fn installed(self) -> Option<crate::MediaObservationTarget> {
        (!self.waiting).then_some(self.target)
    }
}

fn receiver_track<'a>(
    session: &'a WebRtcSession,
    slot: &MediaSlot,
) -> Option<(&'a state::Track, bool)> {
    let lease = session.media_leases.get(slot)?;
    let wanted = session.media_wanted.get(slot)?;
    if lease.retired || lease.identity_pending || lease.source != wanted.source {
        return None;
    }
    let source = lease.source.as_ref()?;
    if matches!(slot, MediaSlot::RemoteVideo(_)) {
        let logical = Resource::LogicalReception(slot.clone());
        if session.state.target_spec(&logical).is_some()
            && session
                .state
                .logical_offer(&logical)?
                .1
                .source
                .as_ref()?
                .publication_id
                != *source
        {
            return None;
        }
    }
    let binding = session.state.receiver_binding(&lease.resource)?;
    let track = binding.track.as_ref()?;
    (&track.publication_id == source).then_some((
        track,
        binding.execution == state::ExecutionStatus::WaitingForSource as i32,
    ))
}

impl Agent {
    pub(super) fn media_observation_target(&self, slot: &MediaSlot) -> Option<ReceiverRoute> {
        if !self.desired.connected || self.attempt.is_some() || self.closing.is_some() {
            return None;
        }
        let active = self.authorized_session()?;
        let lease = active.media_leases.get(slot)?;
        let (track, waiting) = receiver_track(active, slot)?;
        let binding = active.coordinates.get(slot)?.as_ref()?;
        if binding.mid != lease.mid || binding.direction != crate::MediaDirection::ReceiveOnly {
            return None;
        }
        Some(ReceiverRoute {
            waiting,
            target: crate::MediaObservationTarget {
                generation: active.generation,
                reference: active.state.reference(&lease.resource)?,
                source: track.publication_id.clone(),
                binding: binding.clone(),
            },
        })
    }

    pub(super) fn named_video_observation_target(
        &self,
        selector: &crate::TrackSelector,
    ) -> Option<ReceiverRoute> {
        let active = self.active.as_ref().and_then(Session::webrtc)?;
        let Resource::LogicalReception(slot) =
            logical_resource(active, selector, state::TrackKind::Video)?
        else {
            return None;
        };
        let (track, _) = receiver_track(active, slot)?;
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
    ) -> Option<ReceiverRoute> {
        let active = self.active.as_ref().and_then(Session::webrtc)?;
        let source = selected(active, selector, state::TrackKind::Audio)?;
        self.audio_source_observation_target(source)
    }

    pub(super) fn audio_source_observation_target(&self, source: &str) -> Option<ReceiverRoute> {
        self.active
            .as_ref()
            .and_then(Session::webrtc)?
            .media_leases
            .keys()
            .filter(|slot| matches!(slot, MediaSlot::RemoteAudio(_)))
            .find_map(|slot| {
                self.media_observation_target(slot)
                    .filter(|route| route.target.source == source)
            })
    }

    pub(super) fn audio_source_authorized(&self, owner: u64, source: &str) -> bool {
        let active = self.active.as_ref().and_then(Session::webrtc);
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
        let readiness = self.active.as_ref().and_then(Session::webrtc).map_or(
            SourceReadiness::Ready,
            |active| {
                if active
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
            .and_then(Session::webrtc_mut)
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
            .and_then(Session::webrtc_mut)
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
                && slot.direction() == crate::MediaDirection::ReceiveOnly
                && active.media_wanted.get(&slot) == Some(&want)
                && media_needed(active, &demand, &slot, &want)
            {
                // A release may retry only this exact, still wanted receiver.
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
                        &slot,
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
            .and_then(Session::webrtc_mut)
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
            .and_then(Session::webrtc_mut)
            .filter(|active| !active.signaling_terminal)
        else {
            return;
        };
        let Some(physical) = active.payloads.get_mut(&channel) else {
            return;
        };
        use pulsebeam_core::rtp_wire::channel::{ChannelMessage, RtpDirection};
        let (wire, direction) = match &physical.plan {
            PayloadPlan::Publish { .. } => {
                let Some(live) = active.state.eligible(&physical.resource) else {
                    return;
                };
                let Some(binding) = physical.prepared_publisher(
                    active.scope.generation,
                    channel,
                    live,
                    active
                        .data_preparations
                        .get(&channel)
                        .and_then(|p| p.as_ref().ok()),
                ) else {
                    return;
                };
                (binding.wire, RtpDirection::Receive)
            }
            PayloadPlan::Receive { .. } => {
                if installed_data_source(&active.state, physical).is_none() {
                    physical.clear_receiver();
                    return;
                }
                let Some(receiver) = &physical.rtp_receiver else {
                    return;
                };
                (receiver.wire, RtpDirection::Send)
            }
        };
        let primary = if let Some(bytes) = packet {
            let Ok(message) = wire.parse(direction, bytes) else {
                return;
            };
            if let Some(owner) =
                packets::receive(&mut self.resources, channel, self.data_now, message)
            {
                self.notifications.push_back(Notification::DataReady {
                    owners: vec![owner],
                });
            }
            let ChannelMessage::Primary(packet) = message else {
                return;
            };
            Some(packet)
        } else {
            None
        };
        let Some(source) = installed_data_source(&active.state, physical) else {
            return;
        };
        let PayloadPlan::Receive {
            topic: Some(subscriber),
            ..
        } = &physical.plan
        else {
            return;
        };
        let Some(messages) = physical
            .rtp_receiver
            .as_mut()
            .and_then(|receiver| receiver.messages.as_mut())
        else {
            return;
        };
        if let Some(packet) = primary
            && messages
                .push_packet(self.data_now, self.data_now, packet)
                .is_err()
        {
            return;
        }
        let Some(state::track::Kind::Data(facts)) = &source.kind else {
            return;
        };
        let hint = facts
            .topic_delivery
            .and_then(crate::DataDelivery::from_delivery);
        rtp::drain(
            messages,
            subscriber,
            &source.publication_id,
            self.data_now,
            |event| {
                let owners = self.resources.receive_data_event(
                    subscriber,
                    hint,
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
        if changes.is_empty() {
            return Ok(());
        }
        for change in changes {
            match change {
                Change::CatalogPage { room, problem } => {
                    let view = self
                        .active
                        .as_ref()
                        .and_then(Session::webrtc)
                        .and_then(|active| active.state.catalog_control().catalog(&room));
                    if let Some(view) = view {
                        for (owner, state) in
                            self.catalogs.apply_shared(&room, view, problem.as_ref())
                        {
                            self.notify_catalog_watch(owner, state);
                        }
                    }
                }
                Change::Session => {
                    let Some(active) = self.active.as_mut().and_then(Session::webrtc_mut) else {
                        break;
                    };
                    let Some(session) = active.state.session().cloned() else {
                        continue;
                    };
                    if let Some(grant) = &session.authorization {
                        let generation = active.generation;
                        let scope = core::num::NonZeroU64::new(grant.revision);
                        let control = active.state.catalog_control_mut();
                        if scope > control.catalog_scope() {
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
                Change::Owned {
                    resource,
                    retired_binding,
                    state: confirmed,
                    new_evaluation,
                    evaluates_current,
                    ..
                } => {
                    if let Resource::SubscriptionSelector(owner) = &resource {
                        if let Some(active) = self.active.as_ref().and_then(Session::webrtc) {
                            self.selectors
                                .observe_memberships(crate::TrackOwner(*owner), &active.state);
                        }
                        let owner = crate::TrackOwner(*owner);
                        if self.resources.has_data_set(owner)
                            && let Some(active) = self.active.as_ref().and_then(Session::webrtc)
                        {
                            let selector = self.selectors.state(owner, Some(&active.state));
                            let ready = match selector.map(|state| (state.status, state.error)) {
                                Some((crate::SelectorStatus::Overflow, _)) => {
                                    self.resources.terminate_data_set(
                                        owner,
                                        crate::ffi::ErrorInfo::new(
                                            crate::ffi::ErrorCode::CapacityExceeded,
                                            "Data set selector capacity exceeded",
                                        ),
                                    )
                                }
                                Some((crate::SelectorStatus::Rejected, Some(error))) => {
                                    self.resources.terminate_data_set(owner, error)
                                }
                                Some((crate::SelectorStatus::Complete, _)) => {
                                    self.resources.revoke_data_set_memberships(owner, |source| {
                                        self.selectors.contains_data_source(
                                            owner,
                                            &active.state,
                                            source,
                                        )
                                    })
                                }
                                _ => false,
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
                            self.apply_data_read_failure(&resource, &confirmed);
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
                                "WebRTC resource rejected: kind={} code={:?}",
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
                    let Some(active) = self.active.as_mut().and_then(Session::webrtc_mut) else {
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
                                if !active.state.retaining(&resource) {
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
                        if let Some((track, false)) = receiver_track(active, slot) {
                            mappings.insert(
                                coordinate.media_index,
                                media_publication(track, slot.kind()),
                            );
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
                                if physical.rtp_receiver.is_none() {
                                    let parameters = physical.parameters;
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
                                            rtp::receiver(channel, physical.subscriber())
                                        });
                                }
                                continue;
                            }
                            let retired_current = retired_binding
                                .as_deref()
                                .and_then(state::SctpRtpParameters::from_track)
                                == Some(physical.parameters);
                            if evaluates_current || retired_current {
                                physical.clear_receiver();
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
                        if let Some(state::confirmed_state::Value::Absent(absent)) =
                            &confirmed.value
                        {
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
        self.bump_snapshot();
        self.notifications.push_back(Notification::SnapshotChanged);
        self.request_reconciliation();
        Ok(())
    }
}
