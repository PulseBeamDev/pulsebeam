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
    generation: Generation,
    channel: ChannelId,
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
