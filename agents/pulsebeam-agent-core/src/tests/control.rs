use super::*;
use core::num::{NonZeroU16, NonZeroU64};
use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
use pulsebeam_proto::{
    native_lite::{Direction, RtpProfile, WebResourceBootstrap},
    state::{
        self,
        datagram::{self, MAX_CONTROL_BYTES, Request},
    },
};

pub(crate) struct Control {
    pub(crate) generation: Generation,
    pub(crate) channel: ChannelId,
}

pub(crate) fn connected() -> (Agent, Control) {
    let (mut agent, control) = joining(Default::default());
    control.activate(&mut agent);
    (agent, control)
}

pub(super) fn response() -> HttpResponse {
    let mut response = create_response("p1", "unused", PARTICIPANT_URI);
    let mut body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
    body["resources"] = serde_json::to_value(bootstrap()).unwrap();
    response.body = serde_json::to_vec(&body).unwrap();
    response
}
pub(super) fn bootstrap() -> WebResourceBootstrap {
    WebResourceBootstrap {
        generation: NonZeroU64::MIN,
        media_packet_bytes: NonZeroU16::new(1200).unwrap(),
        profiles: vec![
            RtpProfile::sctp_byte_record(1, Direction::ClientToEdge),
            RtpProfile::sctp_byte_record(2, Direction::EdgeToClient),
        ],
    }
}

pub(super) fn joining(topics: TopicRegistrations) -> (Agent, Control) {
    let (agent, generation, channel) = native_connection::joining_with_response(topics, response());
    (
        agent,
        Control {
            generation,
            channel,
        },
    )
}

pub(super) fn publisher(mode: DataDelivery) -> (Agent, Control, state::ResourceRequest) {
    let (mut agent, control) = joining(TopicRegistrations {
        publishers: vec![super::publisher("state", mode)],
        ..Default::default()
    });
    control.activate(&mut agent);
    let request = control.prepare_data(&mut agent);
    control.install_publication(&mut agent, &request, native_connection::SOURCE);
    assert_only_data_timers(&mut agent);
    (agent, control, request)
}

pub(super) fn data_binding(request: &state::ResourceRequest) -> &state::WebByteInstance {
    let Some(state::resource_request::Attachment::WebByte(binding)) = &request.attachment else {
        panic!("missing channel binding")
    };
    binding
}

pub(super) fn data_channel(request: &state::ResourceRequest) -> ChannelId {
    ChannelId::new(u64::from(data_binding(request).primary)).unwrap()
}

fn data_track(name: &str, participant: &str, source: &str, delivery: i32) -> state::Track {
    state::Track {
        publication_id: source.into(),
        participant_id: participant.into(),
        room_id: "room".into(),
        track_id: name.into(),
        kind: Some(state::track::Kind::Data(state::DataTrack {
            byte_record: true,
            delivery,
            ..Default::default()
        })),
    }
}

impl Control {
    pub(super) fn activate(&self, agent: &mut Agent) {
        native_connection::activate(agent, self.generation, self.channel);
        self.authorize(agent, 1);
    }

    pub(crate) fn authorize(&self, agent: &mut Agent, revision: u64) {
        let Request::Ownership(query) = self.next(agent) else {
            panic!("missing ownership request")
        };
        self.ownership(agent, query.request, revision, None);
    }
    pub(crate) fn ownership(
        &self,
        agent: &mut Agent,
        request: u64,
        revision: u64,
        closed: Option<state::CloseReason>,
    ) {
        self.reply(
            agent,
            datagram::encode_ownership_result(
                &state::ControlOwnershipResult {
                    request,
                    closed: closed.map(i32::from),
                    authorization: Some(state::Authorization {
                        revision,
                        expires_at_unix_seconds: 10_000 + i64::try_from(revision).unwrap(),
                    }),
                    successor: closed.is_none().then(|| state::SuccessorReceipt {
                        proof: vec![17, 29],
                        expires_at_unix_seconds: 10_000 + revision,
                    }),
                },
                MAX_CONTROL_BYTES,
            )
            .unwrap(),
        );
    }

    pub(super) fn retirement(&self, agent: &mut Agent) -> state::ResourceRequest {
        let Request::Resource(request) = self.next(agent) else {
            panic!("expected resource retirement")
        };
        assert!(matches!(
            request.intent.as_ref().unwrap().action,
            Some(state::control_intent::Action::Retire(_))
        ));
        assert!(request.attachment.is_none());
        request
    }
    pub(super) fn retire(&self, agent: &mut Agent, request: &state::ResourceRequest) {
        self.observe(
            agent,
            request,
            2,
            state::control_result::Outcome::Retired(Default::default()),
        );
    }
    pub(super) fn install_publication(
        &self,
        agent: &mut Agent,
        request: &state::ResourceRequest,
        source: &str,
    ) {
        let Some(state::control_intent::Action::Publication(publication)) =
            &request.intent.as_ref().unwrap().action
        else {
            panic!("expected publication")
        };
        self.install(
            agent,
            request,
            1,
            data_track(
                &publication.name,
                "p1",
                source,
                publication.data_delivery.unwrap(),
            ),
        );
    }
    pub(super) fn lookup_data(
        &self,
        agent: &mut Agent,
        subscriber: &TopicSubscriber,
        source: &str,
    ) -> state::Track {
        let Request::SourceLookup(query) = self.next(agent) else {
            panic!("expected lookup")
        };
        let address = query.source.as_ref().unwrap();
        assert_eq!(address.room, subscriber.room);
        assert_eq!(address.participant_id, subscriber.participant_id);
        assert_eq!(address.track_id, subscriber.topic);
        let track = data_track(
            &subscriber.topic,
            &subscriber.participant_id,
            source,
            subscriber.mode.delivery().into(),
        );
        self.lookup(
            agent,
            query,
            state::control_source_lookup_result::Outcome::Track(track.clone()),
        );
        track
    }
    pub(super) fn subscribe(
        &self,
        agent: &mut Agent,
        subscriber: &TopicSubscriber,
        source: &str,
    ) -> state::ResourceRequest {
        let track = self.lookup_data(agent, subscriber, source);
        let request = self.prepare_data(agent);
        self.install(agent, &request, 1, track);
        assert_only_data_timers(agent);
        request
    }
    fn prepared(&self, agent: &mut Agent, channel: ChannelId, stream_id: u16) {
        agent
            .handle(HostEvent::DataChannel(DataChannelEvent::Prepared {
                generation: self.generation,
                channel,
                preparation: Ok(PreparedDataChannel {
                    stream_id,
                    negotiated: true,
                    ordered: false,
                    reliability: DataChannelReliability::MaxRetransmits(0),
                    association_max_channels: Some(8),
                }),
            }))
            .unwrap();
    }
    pub(super) fn prepare_channel(&self, agent: &mut Agent) -> (ChannelId, u16) {
        let control_sid = pulsebeam_core::rtp_wire::resource::SCTP_RESOURCE_CHANNEL;
        self.prepared(agent, self.channel, control_sid);
        let (channel, stream_id) = loop {
            match next_effect(agent) {
                Effect::Timer(_) => continue,
                Effect::Rtc(RtcEffect::CreateDataChannel {
                    generation,
                    channel,
                    specification,
                }) => {
                    assert_eq!(generation, self.generation);
                    assert_ne!(channel, self.channel);
                    assert!(!specification.ordered);
                    assert_eq!(
                        specification.reliability,
                        DataChannelReliability::MaxRetransmits(0)
                    );
                    let stream = specification.negotiated_id.unwrap();
                    assert!(stream > control_sid);
                    break (channel, stream);
                }
                effect => panic!("expected payload channel, got {effect:?}"),
            }
        };
        self.prepared(agent, channel, stream_id);
        (channel, stream_id)
    }

    pub(crate) fn prepare_data(&self, agent: &mut Agent) -> state::ResourceRequest {
        let channel = self.prepare_channel(agent);
        self.installation(agent, channel)
    }

    pub(super) fn installation(
        &self,
        agent: &mut Agent,
        (channel, stream_id): (ChannelId, u16),
    ) -> state::ResourceRequest {
        let Request::Resource(request) = self.next(agent) else {
            panic!("expected channel installation")
        };
        assert_eq!(data_channel(&request), channel);
        assert_eq!(data_binding(&request).stream_id, u32::from(stream_id));
        request
    }

    pub(crate) fn install(
        &self,
        agent: &mut Agent,
        request: &state::ResourceRequest,
        version: u64,
        track: state::Track,
    ) {
        self.observe(
            agent,
            request,
            version,
            state::control_result::Outcome::Live(state::ControlLive {
                binding_id: request.intent.as_ref().unwrap().resource,
                publication_id: track.publication_id.clone(),
                track: Some(track),
                activity: None,
            }),
        );
    }

    #[track_caller]
    pub(crate) fn next(&self, agent: &mut Agent) -> Request {
        let (operation, request) = self.pending(agent);
        acknowledge_send(agent, self.generation, self.channel, operation);
        request
    }

    #[track_caller]
    pub(super) fn pending(&self, agent: &mut Agent) -> (OperationId, Request) {
        loop {
            match next_effect(agent) {
                Effect::Timer(_) => continue,
                Effect::DataChannel(DataChannelEffect::Send {
                    generation,
                    channel,
                    operation,
                    payload,
                    ..
                }) => {
                    assert_eq!((generation, channel), (self.generation, self.channel));
                    let rtp =
                        SctpResourceRtp::new(ResourceSender::Client, MAX_CONTROL_BYTES).unwrap();
                    let request =
                        Request::decode(rtp.payload(&payload).unwrap(), MAX_CONTROL_BYTES).unwrap();
                    return (operation, request);
                }
                effect => panic!("expected resource request, got {effect:?}"),
            }
        }
    }

    pub(crate) fn reply(&self, agent: &mut Agent, body: Vec<u8>) {
        native_connection::receive_control_packet(agent, self.generation, self.channel, &body);
    }

    pub(crate) fn selector_page(
        &self,
        agent: &mut Agent,
        page: state::ControlSelectorPageRequest,
        cut: u64,
        matches: Vec<state::LogicalSourceAddress>,
    ) {
        assert_eq!((page.offset, page.cut), (0, 0));
        self.reply(
            agent,
            datagram::encode_selector_page_result(
                &state::ControlSelectorPageResult {
                    request: page.request,
                    grant_revision: page.grant_revision,
                    outcome: Some(state::control_selector_page_result::Outcome::Page(
                        state::ControlSelectorPage {
                            cut,
                            offset: 0,
                            total: matches.len().try_into().unwrap(),
                            status: state::SelectorMatchStatus::Complete.into(),
                            matches,
                        },
                    )),
                },
                MAX_CONTROL_BYTES,
            )
            .unwrap(),
        );
    }
    pub(crate) fn lookup(
        &self,
        agent: &mut Agent,
        query: state::ControlSourceLookupRequest,
        outcome: state::control_source_lookup_result::Outcome,
    ) {
        self.reply(
            agent,
            datagram::encode_source_lookup_result(
                &state::ControlSourceLookupResult {
                    request: query.request,
                    grant_revision: query.grant_revision,
                    outcome: Some(outcome),
                },
                MAX_CONTROL_BYTES,
            )
            .unwrap(),
        );
    }

    pub(crate) fn observe(
        &self,
        agent: &mut Agent,
        request: &state::ResourceRequest,
        version: u64,
        outcome: state::control_result::Outcome,
    ) {
        let intent = request.intent.as_ref().unwrap();
        self.reply(
            agent,
            datagram::encode_resource_observation(
                &state::ResourceObservation {
                    generation: request.generation,
                    result: Some(state::ControlResult {
                        resource: intent.resource,
                        revision: intent.revision,
                        version,
                        outcome: Some(outcome),
                    }),
                },
                MAX_CONTROL_BYTES,
            )
            .unwrap(),
        );
    }
}
