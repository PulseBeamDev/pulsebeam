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
    let mut response = create_response("p1", "unused", PARTICIPANT_URI);
    let mut body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
    body["resources"] = serde_json::to_value(WebResourceBootstrap {
        generation: NonZeroU64::MIN,
        media_packet_bytes: NonZeroU16::new(1200).unwrap(),
        profiles: vec![
            RtpProfile::sctp_byte_record(1, Direction::ClientToEdge),
            RtpProfile::sctp_byte_record(2, Direction::EdgeToClient),
        ],
    })
    .unwrap();
    response.body = serde_json::to_vec(&body).unwrap();
    let (mut agent, generation, channel) =
        native_connection::joining_with_response(Default::default(), response);
    native_connection::activate(&mut agent, generation, channel);
    let control = Control {
        generation,
        channel,
    };
    let Request::Ownership(query) = control.next(&mut agent) else {
        panic!("missing ownership request")
    };
    control.reply(
        &mut agent,
        datagram::encode_ownership_result(
            &state::ControlOwnershipResult {
                request: query.request,
                authorization: Some(state::Authorization {
                    revision: 1,
                    expires_at_unix_seconds: 10_001,
                }),
                ..Default::default()
            },
            MAX_CONTROL_BYTES,
        )
        .unwrap(),
    );
    (agent, control)
}

impl Control {
    pub(crate) fn prepare_data(&self, agent: &mut Agent) -> state::ResourceRequest {
        let prepare = |agent: &mut Agent, channel, stream_id| {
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
        };
        let control_sid = pulsebeam_core::rtp_wire::resource::SCTP_RESOURCE_CHANNEL;
        prepare(agent, self.channel, control_sid);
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
        prepare(agent, channel, stream_id);
        let Request::Resource(request) = self.next(agent) else {
            panic!("expected channel installation")
        };
        let Some(state::resource_request::Attachment::WebByte(binding)) = &request.attachment
        else {
            panic!("missing channel binding")
        };
        assert_eq!(binding.stream_id, u32::from(stream_id));
        assert_eq!(u64::from(binding.primary), channel.get());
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
                    acknowledge_send(agent, generation, channel, operation);
                    return request;
                }
                effect => panic!("expected resource request, got {effect:?}"),
            }
        }
    }

    pub(crate) fn reply(&self, agent: &mut Agent, body: Vec<u8>) {
        native_connection::receive_control_packet(agent, self.generation, self.channel, &body);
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
