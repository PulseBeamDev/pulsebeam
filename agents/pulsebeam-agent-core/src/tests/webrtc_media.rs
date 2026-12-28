use super::control::Control;
use super::*;
use crate::{client_sdp, rtc_preparation};
use pulsebeam_proto::{
    native::{Direction, ExtensionForm, ResourceCarrier, RtpProfile, WebResourceBootstrap},
    state::{self, ResourceRequest, control_intent::Action, datagram::Request},
};

pub(crate) struct Media {
    pub control: Control,
    pub publication: ResourceRequest,
    pub receivers: Vec<(ResourceRequest, state::Track)>,
}

impl Media {
    pub fn receiver(&self, mid: &str) -> &(ResourceRequest, state::Track) {
        self.receivers
            .iter()
            .find(|(request, _)| binding(request).mid == mid)
            .unwrap()
    }

    pub fn install(&self, agent: &mut Agent) {
        for (request, track) in &self.receivers {
            self.control.install(agent, request, 1, track.clone());
        }
    }
}

pub(super) fn binding(request: &ResourceRequest) -> &state::WebRtpInstance {
    let Some(state::resource_request::Attachment::Web(binding)) = &request.attachment else {
        panic!("missing Web RTP installation: {request:?}")
    };
    binding
}

pub(super) fn resource(request: &ResourceRequest) -> u64 {
    request.intent.as_ref().unwrap().resource
}

pub(super) fn next(agent: &mut Agent, control: &Control) -> ResourceRequest {
    let Request::Resource(request) = control.next(agent) else {
        panic!("expected media intent")
    };
    request
}

pub(super) fn publish(
    agent: &mut Agent,
    control: &Control,
    request: &ResourceRequest,
    kind: MediaKind,
    name: &str,
    id: &str,
) {
    let Some(Action::Publication(publication)) = &request.intent.as_ref().unwrap().action else {
        panic!("expected publication")
    };
    assert_eq!(publication.name, name);
    let source = media_track(id, "p1", name, kind, MediaDirection::SendOnly);
    control.observe(
        agent,
        request,
        1,
        state::control_result::Outcome::Live(state::ControlLive {
            publication_id: id.into(),
            binding_id: resource(request),
            track: Some(source),
            activity: Some(state::MediaActivity::Idle.into()),
        }),
    );
}

fn format(kind: MediaKind, direction: MediaDirection) -> state::CodecFormat {
    state::CodecFormat::from(match kind {
        MediaKind::Video if direction == MediaDirection::SendOnly => {
            state::codec_format::Codec::H264(Default::default())
        }
        MediaKind::Video => state::codec_format::Codec::Vp8(Default::default()),
        MediaKind::Audio => state::codec_format::Codec::Opus(Default::default()),
    })
}

pub(crate) fn track(id: &str, participant: &str, track_id: &str, kind: MediaKind) -> state::Track {
    media_track(id, participant, track_id, kind, MediaDirection::ReceiveOnly)
}
fn media_track(
    id: &str,
    participant: &str,
    track_id: &str,
    kind: MediaKind,
    direction: MediaDirection,
) -> state::Track {
    let format = Some(format(kind, direction));
    state::Track {
        publication_id: id.into(),
        participant_id: participant.into(),
        room_id: "room".into(),
        track_id: track_id.into(),
        kind: Some(match kind {
            MediaKind::Video => state::track::Kind::Video(state::VideoTrack {
                format,
                ..Default::default()
            }),
            MediaKind::Audio => state::track::Kind::Audio(state::AudioTrack { format }),
        }),
    }
}

fn current_bindings(updated: &[SlotBinding]) -> client_sdp::Bindings {
    let mut resources = resources(channel(9));
    resources
        .slots
        .retain(|binding| !updated.iter().any(|current| current.slot == binding.slot));
    resources.slots.extend_from_slice(updated);
    prepared_media(&resources).0
}

pub(super) fn finish_retirements(
    agent: &mut Agent,
    generation: Generation,
    expected: &[&str],
    updated: &[SlotBinding],
) -> Vec<OperationId> {
    let mut bindings = current_bindings(updated);
    let mut retired = Vec::new();
    let mut operations = Vec::new();
    for _ in expected {
        let effect = next_without_data_timer(agent);
        let Effect::Rtc(RtcEffect::RetireMedia {
            operation,
            generation: actual,
            mids,
        }) = effect
        else {
            panic!("media retirement, got {effect:?}")
        };
        assert_eq!(actual, generation);
        assert_eq!(mids.len(), 1);
        operations.push(operation);
        bindings
            .publications
            .retain(|binding| !mids.contains(&binding.mid));
        bindings
            .receptions
            .retain(|binding| !mids.contains(&binding.mid));
        retired.extend(mids);
        agent
            .handle(HostEvent::Rtc(RtcEvent::MediaPrepared {
                generation,
                operation,
                slots: Vec::new(),
                outcome: client_sdp::ApplyOutcome::Applied,
                preparation: Ok(bindings.clone()),
            }))
            .unwrap();
    }
    retired.sort();
    let mut expected = expected.to_vec();
    expected.sort();
    assert_eq!(retired, expected);
    operations
}

pub(super) fn finish_allocation(
    agent: &mut Agent,
    generation: Generation,
    assigned: SlotBinding,
    retired: &[&str],
    updated: &[SlotBinding],
) {
    let Effect::Rtc(RtcEffect::AllocateMedia {
        operation,
        generation: actual,
        allocations,
    }) = next_without_data_timer(agent)
    else {
        panic!("media allocation")
    };
    assert_eq!(actual, generation);
    assert_eq!(
        allocations,
        [client_sdp::Allocation {
            video_codec: (assigned.kind == MediaKind::Video
                && assigned.direction == MediaDirection::SendOnly)
                .then_some(VideoCodecRequirement::H264),
            slot: assigned.slot.clone(),
            format: (assigned.direction == MediaDirection::ReceiveOnly)
                .then(|| format(assigned.kind, assigned.direction)),
        }]
    );
    let mut resources = resources(channel(9));
    let mut bindings = current_bindings(updated);
    bindings
        .publications
        .retain(|binding| !retired.contains(&binding.mid.as_str()));
    bindings
        .receptions
        .retain(|binding| !retired.contains(&binding.mid.as_str()));
    resources.slots = vec![assigned.clone()];
    let (fresh, _) = prepared_media(&resources);
    bindings.publications.extend(fresh.publications);
    bindings.receptions.extend(fresh.receptions);
    agent
        .handle(HostEvent::Rtc(RtcEvent::MediaPrepared {
            generation,
            operation,
            slots: vec![assigned],
            outcome: client_sdp::ApplyOutcome::Applied,
            preparation: Ok(bindings),
        }))
        .unwrap();
}

pub(super) fn prepared_media(
    resources: &OfferResources,
) -> (client_sdp::Bindings, state::RtpCapabilities) {
    let mut bindings = client_sdp::Bindings::default();
    let mut capabilities = state::RtpCapabilities::default();
    for assigned in &resources.slots {
        let format = format(assigned.kind, assigned.direction);
        let (mut binding, capability) = rtc_preparation::binding_fixture(format);
        binding.key = rtc_preparation::bootstrap_media_key(&assigned.slot);
        binding.mid = assigned.mid.clone();
        binding.codec.payload_type = if assigned.kind == MediaKind::Video {
            102
        } else {
            111
        };
        let primary = 100 + assigned.media_index * 2;
        binding.encodings[0].primary = Some(primary);
        if binding.encodings[0].repair.is_some() {
            binding.encodings[0].repair = Some(primary + 1);
        }
        for codec in capability.codecs {
            if !capabilities.codecs.contains(&codec) {
                capabilities.codecs.push(codec);
            }
        }
        capabilities.header_extensions = capability.header_extensions;
        capabilities.rtcp_modes = capability.rtcp_modes;
        match assigned.direction {
            MediaDirection::SendOnly => bindings.publications.push(binding),
            MediaDirection::ReceiveOnly => bindings.receptions.push(binding),
        }
    }
    (bindings, capabilities)
}

pub(crate) fn scoped_desired(revision: u64) -> DesiredState {
    let mut state = desired(revision);
    state.video[0].publication_id.clear();
    state.video[0].selector = Some(TrackSelector {
        room: "room".into(),
        participant_id: "publisher".into(),
        track_id: "camera".into(),
    });
    state.audio.pinned.clear();
    state.audio.selected = vec![TrackSelector {
        room: "room".into(),
        participant_id: "publisher".into(),
        track_id: "microphone".into(),
    }];
    state
}

pub(super) fn connected() -> (Agent, Media) {
    connected_with(Agent::new(config()).unwrap(), scoped_desired(1), 2)
}

pub(super) fn begin(
    mut agent: Agent,
    initial: DesiredState,
    prepare: impl FnOnce(&mut client_sdp::Bindings),
) -> (Agent, Control, ResourceRequest) {
    agent
        .command(AgentCommand::replace_desired(initial))
        .unwrap();
    agent.command(AgentCommand::Join("room".into())).unwrap();
    let Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) = next_effect(&mut agent) else {
        panic!("offer")
    };
    activate(agent, generation, None, prepare)
}

pub(super) fn activate(
    mut agent: Agent,
    generation: Generation,
    previous: Option<Generation>,
    prepare: impl FnOnce(&mut client_sdp::Bindings),
) -> (Agent, Control, ResourceRequest) {
    let channel = channel(9);
    let resources = resources(channel);
    let (mut bindings, capabilities) = prepared_media(&resources);
    let applied = rtc_preparation::prepare_bootstrap_bindings(
        bindings.clone(),
        &resources.slots,
        &capabilities,
    )
    .unwrap();
    prepare(&mut bindings);
    let offer = offer()
        .replace("m=video 9 UDP/TLS/RTP/SAVPF 102", "m=video 9 UDP/TLS/RTP/SAVPF 102 97\r\na=rtpmap:102 VP8/90000\r\na=rtpmap:97 rtx/90000\r\na=fmtp:97 apt=102\r\na=rtcp-fb:102 transport-cc\r\na=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\na=extmap:20 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01")
        .replace("m=audio 9 UDP/TLS/RTP/SAVPF 111", "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 opus/48000/2\r\na=rtcp-fb:111 transport-cc\r\na=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\na=extmap:20 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01");
    agent
        .handle(HostEvent::Rtc(RtcEvent::OfferCreated {
            generation,
            offer,
            resources,
        }))
        .unwrap();
    let (operation, _) = webrtc_request(&mut agent, generation);
    let mut response = if previous.is_some() {
        update_response()
    } else {
        control::response()
    };
    let mut body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
    let mut bootstrap: WebResourceBootstrap =
        serde_json::from_value(body["resources"].take()).unwrap();
    for (slot, applied) in applied {
        let Some(state::track_binding::Transport::Rtp(parameters)) =
            &applied.unwrap().binding.transport
        else {
            panic!("expected applied RTP")
        };
        let direction = match slot.direction() {
            MediaDirection::SendOnly => Direction::ClientToEdge,
            MediaDirection::ReceiveOnly => Direction::EdgeToClient,
        };
        let id = u32::try_from(bootstrap.profiles.len() + 1).unwrap();
        bootstrap.profiles.push(
            RtpProfile::from_applied_media(
                id,
                direction,
                ResourceCarrier::Web,
                ExtensionForm::Mixed,
                parameters,
            )
            .unwrap(),
        );
    }
    bootstrap.applied_profiles().unwrap();
    body["resources"] = serde_json::to_value(bootstrap).unwrap();
    body["rtp_capabilities"] = serde_json::to_value(&capabilities).unwrap();
    response.body = serde_json::to_vec(&body).unwrap();
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response,
        }))
        .unwrap();
    let Effect::Rtc(RtcEffect::ApplyAnswer {
        capabilities: accepted,
        ..
    }) = next_effect(&mut agent)
    else {
        panic!("answer")
    };
    assert_eq!(accepted.rtp, capabilities);
    agent
        .handle(HostEvent::Rtc(RtcEvent::AnswerApplied {
            generation,
            preparation: Ok(bindings),
        }))
        .unwrap();
    for event in [
        HostEvent::Rtc(RtcEvent::Connected { generation }),
        HostEvent::DataChannel(DataChannelEvent::Opened {
            generation,
            channel,
        }),
    ] {
        agent.handle(event).unwrap();
    }
    if let Some(generation) = previous {
        assert_eq!(
            next_without_data_timer(&mut agent),
            Effect::Rtc(RtcEffect::Close { generation })
        );
        super::expect_previous_delete(&mut agent);
    }
    let control = Control {
        generation,
        channel,
    };
    let publication = next(&mut agent, &control);
    control.authorize(&mut agent, 1);
    assert_eq!(agent.snapshot().connection, ConnectionState::Connected);
    (agent, control, publication)
}

pub(super) fn connected_with(
    agent: Agent,
    initial: DesiredState,
    expected: usize,
) -> (Agent, Media) {
    receivers(begin(agent, initial, |_| {}), expected)
}

pub(super) fn receivers(
    (mut agent, control, publication): (Agent, Control, ResourceRequest),
    expected: usize,
) -> (Agent, Media) {
    assert_eq!(binding(&publication).mid, "lv0");
    publish(
        &mut agent,
        &control,
        &publication,
        MediaKind::Video,
        "camera",
        "local-camera-source",
    );
    let mut offers = Vec::new();
    let mut receivers = Vec::new();
    for _ in 0..2 * expected {
        match control.next(&mut agent) {
            Request::SourceLookup(query) => {
                let address = query.source.as_ref().unwrap();
                let (kind, id) = match address.kind() {
                    state::TrackKind::Video => (MediaKind::Video, "video-track"),
                    state::TrackKind::Audio => (MediaKind::Audio, "audio-track"),
                    _ => panic!("media lookup"),
                };
                let source = track(id, &address.participant_id, &address.track_id, kind);
                control.lookup(
                    &mut agent,
                    query,
                    state::control_source_lookup_result::Outcome::Track(source.clone()),
                );
                offers.push(source);
            }
            Request::Resource(request) => {
                match request.intent.as_ref().unwrap().action.as_ref().unwrap() {
                    Action::Subscription(sub) => {
                        let index = offers
                            .iter()
                            .position(|source| source.publication_id == sub.publication_id)
                            .unwrap();
                        receivers.push((request, offers.swap_remove(index)));
                    }
                    _ => panic!("unexpected media action"),
                }
            }
            _ => panic!("unexpected control request"),
        }
    }
    assert!(offers.is_empty());
    assert_eq!(receivers.len(), expected);
    assert_only_data_timers(&mut agent);
    (
        agent,
        Media {
            control,
            publication,
            receivers,
        },
    )
}
