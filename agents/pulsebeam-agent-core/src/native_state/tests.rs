use super::*;

mod execution;
mod selectors;

#[test]
fn participant_withdrawal_is_scoped_to_exact_room() {
    let mut client = NativeState::new(64 * 1024, participant()).unwrap();
    let endpoint = |room: &str| wire::Participant {
        participant_id: "Shared_Name".into(),
        room_id: room.into(),
    };
    let left = endpoint("Main");
    let right = endpoint("main");
    let observation = |endpoint: &wire::Participant, value| wire::ServerStateRecord {
        key: Some(wire::ResourceKey {
            key: Some(wire::resource_key::Key::Participant(endpoint.clone())),
        }),
        confirmed: Some(wire::ConfirmedState {
            value: Some(value),
            ..Default::default()
        }),
    };
    use wire::confirmed_state::Value;
    client
        .apply(&frame(
            alloc::vec![
                observation(&left, Value::Participant(left.clone())),
                observation(&right, Value::Participant(right.clone())),
            ],
            false,
        ))
        .unwrap();
    assert_eq!(client.participants().len(), 2);

    client
        .apply(&frame(
            alloc::vec![observation(
                &left,
                Value::Absent(wire::AbsentState {
                    reason: wire::AbsenceReason::Removed as i32,
                })
            )],
            false,
        ))
        .unwrap();
    assert!(
        !client
            .participants()
            .contains_key(&ParticipantKey::from(&left))
    );
    assert_eq!(
        client.participants().get(&ParticipantKey::from(&right)),
        Some(&right)
    );
}

fn participant() -> wire::Participant {
    wire::Participant {
        participant_id: "self".into(),

        room_id: "room".into(),
    }
}

fn resource() -> Resource {
    Resource::Publication {
        kind: wire::TrackKind::Data,
        track_id: "updates".into(),
    }
}

fn binding(stream: u32) -> wire::TrackBinding {
    wire::TrackBinding {
        transport: Some(wire::track_binding::Transport::SctpDataV1(
            wire::SctpDataV1Parameters {
                stream_id: Some(stream),
                packet_format: pulsebeam_proto::data_endpoint::FABRIC_PACKET,
                channel_incarnation: u64::from(stream),
                rtp_ssrc: 3,
                delivery: wire::DataV1Delivery::Reliable as i32,
            },
        )),
    }
}

fn spec(enabled: bool, stream: u32) -> wire::ResourceSpec {
    wire::ResourceSpec {
        settings: Some(wire::ResourceSettings {
            enabled: Some(enabled),
            receive: None,
        }),
        declaration: Some(wire::resource_spec::Declaration::Publication(
            wire::PublicationSpec {
                track_id: "updates".into(),
                kind: Some(wire::publication_spec::Kind::Data(wire::DataPublication {
                    capture_clock: None,
                    delivery: wire::DataDelivery::Ordered as i32,
                    binding: Some(binding(stream)),
                })),
            },
        )),
    }
}

#[test]
fn negotiated_native_profile_reuses_resource_revision_and_state_codec() {
    let mut state =
        NativeState::with_profile(64 * 1024, None, validation::BindingProfile::Quic).unwrap();
    let mut proposal = spec(true, 1);
    assert!(state.stage(resource(), Some(proposal.clone())).is_err());
    let Some(wire::resource_spec::Declaration::Publication(publication)) =
        &mut proposal.declaration
    else {
        panic!("publication fixture")
    };
    let Some(wire::publication_spec::Kind::Data(data)) = &mut publication.kind else {
        panic!("DATA fixture")
    };
    data.binding = Some(wire::TrackBinding {
        transport: Some(wire::track_binding::Transport::QuicDataV1(
            wire::QuicDataV1Parameters {
                binding_id: 1,
                packet_format: pulsebeam_proto::data_endpoint::FABRIC_PACKET,
                incarnation: 1,
                delivery: wire::DataV1Delivery::Reliable as i32,
                record_dd: false,
            },
        )),
    });
    state.stage(resource(), Some(proposal)).unwrap();
    let bytes = state.next_frame().unwrap().unwrap();
    let batch = codec::decode_quic_client(&bytes).unwrap();
    assert_eq!(batch.records.first().unwrap().owned, 1);
    assert_eq!(state.reference(&resource()), Some(1));
}

fn frame(records: Vec<wire::ServerStateRecord>, initial_complete: bool) -> Vec<u8> {
    codec::encode_server(&wire::ServerStateBatch {
        records,
        initial_complete,
    })
    .unwrap()
}

fn record(reference: u64, state: wire::ConfirmedState) -> wire::ServerStateRecord {
    wire::ServerStateRecord {
        key: Some(wire::ResourceKey {
            key: Some(wire::resource_key::Key::Owned(reference)),
        }),
        confirmed: Some(state),
    }
}

fn live(revision: u64, spec: wire::ResourceSpec) -> wire::ConfirmedState {
    let enabled = spec.settings.as_ref().unwrap().enabled.unwrap();
    wire::ConfirmedState {
        evaluated_revision: revision,
        rejection: None,
        value: Some(wire::confirmed_state::Value::Owned(Box::new(
            wire::LiveResource {
                data_v1_source: enabled.then_some(1),
                spec: Some(spec),
                participant: Some(participant()),
                track: Some(wire::Track {
                    publication_id: "source".into(),
                    participant_id: "self".into(),
                    room_id: "room".into(),
                    track_id: "updates".into(),
                    kind: Some(wire::track::Kind::Data(wire::DataTrack {
                        byte_record: false,
                        capture_clock: None,
                        delivery: wire::DataDelivery::Ordered as i32,
                        record_dd: false,
                    })),
                }),
                execution: if enabled {
                    wire::ExecutionStatus::Installed
                } else {
                    wire::ExecutionStatus::Disabled
                } as i32,
                execution_failure: None,
                activity: None,
            },
        ))),
    }
}

fn absent(revision: u64) -> wire::ConfirmedState {
    wire::ConfirmedState {
        evaluated_revision: revision,
        rejection: None,
        value: Some(wire::confirmed_state::Value::Absent(wire::AbsentState {
            reason: wire::AbsenceReason::Removed as i32,
        })),
    }
}

fn session(
    revision: u64,
    expires: i64,
    closed: Option<wire::CloseReason>,
) -> wire::ServerStateRecord {
    wire::ServerStateRecord {
        key: Some(wire::ResourceKey {
            key: Some(wire::resource_key::Key::Session(true)),
        }),
        confirmed: Some(wire::ConfirmedState {
            evaluated_revision: 0,
            rejection: None,
            value: Some(wire::confirmed_state::Value::Session(wire::SessionState {
                authorization: Some(wire::Authorization {
                    expires_at_unix_seconds: expires,
                    revision,
                }),
                closed: closed.map(|reason| reason as i32),
                diagnostic: String::new(),
                successor_receipt: None,
            })),
        }),
    }
}

fn next(client: &mut NativeState) -> Vec<(u64, wire::DesiredState)> {
    codec::decode_client(&client.next_frame().unwrap().unwrap())
        .unwrap()
        .records
        .into_iter()
        .map(|record| (record.owned, record.desired.unwrap()))
        .collect()
}

#[test]
fn coalescing_allocates_only_serialized_revisions_and_cancellation_retains_no_wire_lifetime() {
    let mut client = NativeState::new(1024 * 1024, participant()).unwrap();
    client.stage(resource(), Some(spec(true, 1))).unwrap();
    client.stage(resource(), Some(spec(false, 1))).unwrap();
    client.stage(resource(), None).unwrap();
    assert!(client.next_frame().unwrap().is_none());
    assert!(client.targets.is_empty());
    assert!(client.owned.is_empty());
    assert_eq!(client.retained_bytes, 0);
    client.stage(resource(), Some(spec(true, 1))).unwrap();
    let records = next(&mut client);
    assert_eq!(records.len(), 1);
    assert_eq!((records[0].0, records[0].1.revision), (1, 1));
    client.stage(resource(), Some(spec(false, 1))).unwrap();
    client.stage(resource(), Some(spec(true, 1))).unwrap();
    assert!(client.next_frame().unwrap().is_none());
    assert_eq!(client.revision, 1);
}

#[test]
fn pending_resource_coalesces_without_blocking_other_resources_or_retirement() {
    let mut client = NativeState::new(1024 * 1024, participant()).unwrap();
    client.stage(resource(), Some(spec(true, 1))).unwrap();
    assert_eq!(next(&mut client)[0].1.revision, 1);
    client.stage(resource(), Some(spec(false, 1))).unwrap();
    assert!(client.next_frame().unwrap().is_none());
    client.accept_subscription_grant(2);
    assert!(client.next_frame().unwrap().is_none());

    let other = Resource::Publication {
        kind: wire::TrackKind::Data,
        track_id: "other".into(),
    };
    let mut other_spec = spec(true, 2);
    let Some(wire::resource_spec::Declaration::Publication(publication)) =
        &mut other_spec.declaration
    else {
        panic!("publication")
    };
    publication.track_id = "other".into();
    client
        .stage(other.clone(), Some(other_spec.clone()))
        .unwrap();
    let records = next(&mut client);
    assert_eq!((records[0].0, records[0].1.revision), (2, 2));
    let mut accepted = live(2, other_spec.clone());
    let Some(wire::confirmed_state::Value::Owned(accepted_live)) = accepted.value.as_mut() else {
        panic!("owned")
    };
    let track = accepted_live.track.as_mut().unwrap();
    track.track_id = "other".into();
    track.publication_id = "other-source".into();
    client
        .apply(&frame(alloc::vec![record(2, accepted.clone())], false))
        .unwrap();
    let mut disabled = other_spec.clone();
    disabled.settings.as_mut().unwrap().enabled = Some(false);
    client.stage(other.clone(), Some(disabled)).unwrap();
    assert_eq!(next(&mut client)[0].1.revision, 3);
    client.stage(other, Some(other_spec.clone())).unwrap();
    assert!(client.next_frame().unwrap().is_none());
    let mut rejected = accepted;
    rejected.evaluated_revision = 3;
    rejected.rejection = Some(wire::Failure {
        code: wire::FailureCode::CapacityExceeded as i32,
        diagnostic: String::new(),
    });
    client
        .apply(&frame(alloc::vec![record(2, rejected)], false))
        .unwrap();
    let records = next(&mut client);
    assert_eq!((records[0].0, records[0].1.revision), (2, 4));
    assert_eq!(
        records[0].1.value,
        Some(wire::desired_state::Value::Present(Box::new(other_spec)))
    );

    client.stage(resource(), Some(spec(true, 1))).unwrap();
    client.stage(resource(), Some(spec(false, 1))).unwrap();
    assert!(client.next_frame().unwrap().is_none());
    client
        .apply(&frame(
            alloc::vec![record(1, live(1, spec(true, 1)))],
            false,
        ))
        .unwrap();
    let records = next(&mut client);
    assert_eq!((records[0].0, records[0].1.revision), (1, 5));
    let Some(wire::desired_state::Value::Present(latest)) = &records[0].1.value else {
        panic!("present")
    };
    assert_eq!(latest.settings.as_ref().unwrap().enabled, Some(false));
    client.stage(resource(), None).unwrap();
    let retirement = next(&mut client);
    assert_eq!((retirement[0].0, retirement[0].1.revision), (1, 6));
    assert_eq!(
        retirement[0].1.value,
        Some(wire::desired_state::Value::Absent(true))
    );
}

fn audio_parameters(cname: String) -> wire::RtpParameters {
    wire::RtpParameters {
        extmap_allow_mixed: None,
        mid: "receive".into(),
        codec: Some(wire::RtpCodecParameters {
            payload_type: Some(111),
            format: Some(wire::CodecFormat::from(wire::codec_format::Codec::Opus(
                wire::OpusParameters::default(),
            ))),
            feedback: vec![wire::RtcpFeedback::TransportCc.into()],
            ..Default::default()
        }),
        header_extensions: vec![
            wire::RtpHeaderExtensionParameters {
                id: 1,
                uri: wire::RtpHeaderExtensionType::RtpHeaderExtensionMid.into(),
            },
            wire::RtpHeaderExtensionParameters {
                id: 2,
                uri: wire::RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01.into(),
            },
        ],
        encodings: vec![wire::RtpEncodingParameters {
            ssrc: Some(77),
            ..Default::default()
        }],
        rtcp: Some(wire::RtcpParameters {
            cname,
            reduced_size: false,
        }),
    }
}

#[test]
fn web_session_retries_and_fences_old_queries_and_ordered_grants() {
    use core::{
        num::{NonZeroU16, NonZeroU64},
        time::Duration,
    };
    use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
    use pulsebeam_proto::native_lite::WebResourceBootstrap;
    use wire::datagram;

    let mut client = NativeState::new(32 * 1024, participant()).unwrap();
    client
        .enable_web(
            1,
            WebResourceBootstrap {
                generation: NonZeroU64::new(17).unwrap(),
                media_packet_bytes: NonZeroU16::new(1200).unwrap(),
                profiles: Vec::new(),
            },
            Duration::ZERO,
        )
        .unwrap();
    let client_rtp = SctpResourceRtp::new(ResourceSender::Client, 1024).unwrap();
    let edge_rtp = SctpResourceRtp::new(ResourceSender::Edge, 1024).unwrap();
    let query = |client: &mut NativeState, now| {
        let packet = client.poll_web(now).unwrap().unwrap();
        datagram::decode_ownership_request(client_rtp.payload(&packet).unwrap(), 1024)
            .unwrap()
            .request
    };
    let receipt = wire::SuccessorReceipt {
        proof: vec![1, 2, 3],
        expires_at_unix_seconds: 300,
    };
    let reply = |client: &mut NativeState, request, now, closed: Option<i32>| {
        let body = datagram::encode_ownership_result(
            &wire::ControlOwnershipResult {
                request,
                successor: closed.is_none().then(|| receipt.clone()),
                authorization: Some(wire::Authorization {
                    revision: 2,
                    expires_at_unix_seconds: 400,
                }),
                closed,
            },
            1024,
        )
        .unwrap();
        client
            .receive_web(&edge_rtp.packet(0, 0, &body).unwrap(), now)
            .unwrap()
    };
    client
        .apply(&frame(vec![session(9, 999, None)], false))
        .unwrap();
    assert!(client.session().is_none());
    client.refresh_web_session(Duration::ZERO);
    let first = query(&mut client, Duration::ZERO);
    let retry = client.control_deadline().unwrap();
    assert_eq!(query(&mut client, retry), first);

    client.refresh_web_session(retry);
    let current = query(&mut client, retry);
    assert_ne!(first, current);
    assert!(reply(&mut client, first, retry, None).is_empty());
    let lite_result = datagram::encode_ownership_result(
        &wire::ControlOwnershipResult {
            request: current,
            ..Default::default()
        },
        1024,
    )
    .unwrap();
    assert!(
        client
            .receive_web(&edge_rtp.packet(0, 0, &lite_result).unwrap(), retry)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        reply(&mut client, current, retry, None),
        vec![Change::Session]
    );
    let session = client.session().unwrap();
    assert_eq!(session.authorization.as_ref().unwrap().revision, 2);
    assert_eq!(session.successor_receipt.as_ref(), Some(&receipt));
    assert!(reply(&mut client, current, retry, None).is_empty());
    let refresh = client.control_deadline().unwrap();
    assert!(refresh > retry);
    let latest = query(&mut client, refresh);
    assert_ne!(latest, current);

    let reason = wire::CloseReason::ParticipantReplaced.into();
    assert_eq!(
        reply(&mut client, 0, refresh, Some(reason)),
        vec![Change::Session]
    );
    assert_eq!(client.session().unwrap().closed, Some(reason));
    assert!(reply(&mut client, latest, refresh, None).is_empty());
    assert!(client.poll_web(refresh).unwrap().is_none());
}

#[test]
fn web_selector_commits_only_a_completed_current_cut() {
    use core::{
        num::{NonZeroU16, NonZeroU64},
        time::Duration,
    };
    use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
    use pulsebeam_proto::native_lite::WebResourceBootstrap;
    use wire::{control_selector_page_result::Outcome, datagram};

    let mut client = NativeState::new(32 * 1024, participant()).unwrap();
    let now = Duration::ZERO;
    client
        .enable_web(
            1,
            WebResourceBootstrap {
                generation: NonZeroU64::MIN,
                media_packet_bytes: NonZeroU16::new(1200).unwrap(),
                profiles: Vec::new(),
            },
            now,
        )
        .unwrap();
    let out = SctpResourceRtp::new(ResourceSender::Client, 1024).unwrap();
    let input = SctpResourceRtp::new(ResourceSender::Edge, 1024).unwrap();
    let apply = |client: &mut NativeState, payload: &[u8], now| {
        client
            .receive_web(&input.packet(0, 0, payload).unwrap(), now)
            .unwrap()
    };
    client.refresh_web_session(now);
    let packet = client.poll_web(now).unwrap().unwrap();
    let request = datagram::decode_ownership_request(out.payload(&packet).unwrap(), 1024).unwrap();
    let session = datagram::encode_ownership_result(
        &wire::ControlOwnershipResult {
            request: request.request,
            authorization: Some(wire::Authorization {
                revision: 9,
                expires_at_unix_seconds: 300,
            }),
            ..Default::default()
        },
        1024,
    )
    .unwrap();
    apply(&mut client, &session, now);

    let resource = Resource::SubscriptionSelector(5);
    client
        .stage(
            resource.clone(),
            Some(wire::ResourceSpec {
                settings: Some(wire::ResourceSettings {
                    enabled: Some(true),
                    receive: None,
                }),
                declaration: Some(wire::resource_spec::Declaration::SubscriptionSelector(
                    wire::SubscriptionSelectorSpec::default(),
                )),
            }),
        )
        .unwrap();
    assert!(client.next_frame().unwrap().is_none());
    let packet = client.poll_web(now).unwrap().unwrap();
    let desired = datagram::decode_resource_request(out.payload(&packet).unwrap(), 1024).unwrap();
    assert!(desired.attachment.is_none());
    let desired = desired.intent.unwrap();
    assert!(matches!(
        desired.action,
        Some(wire::control_intent::Action::Selector(_))
    ));
    let result = datagram::encode_resource_observation(
        &wire::ResourceObservation {
            generation: 1,
            result: Some(wire::ControlResult {
                resource: desired.resource,
                revision: desired.revision,
                version: 1,
                outcome: Some(wire::control_result::Outcome::Selector(
                    wire::control_result::SelectorAccepted {},
                )),
            }),
        },
        1024,
    )
    .unwrap();
    assert_eq!(apply(&mut client, &result, now).len(), 1);
    assert!(client.selector_snapshot(5).unwrap().matches.is_empty());

    let query = |client: &mut NativeState, now| {
        let packet = client.poll_web(now).unwrap().unwrap();
        datagram::decode_selector_page_request(out.payload(&packet).unwrap(), 1024).unwrap()
    };
    let answer = |client: &mut NativeState, request, grant_revision, outcome, now| {
        let payload = datagram::encode_selector_page_result(
            &wire::ControlSelectorPageResult {
                request,
                grant_revision,
                outcome: Some(outcome),
            },
            1024,
        )
        .unwrap();
        apply(client, &payload, now)
    };
    let page = |cut, offset, track: &str| {
        Outcome::Page(wire::ControlSelectorPage {
            cut,
            offset,
            total: 2,
            status: wire::SelectorMatchStatus::Complete.into(),
            matches: vec![wire::LogicalSourceAddress {
                room: "room".into(),
                participant_id: "peer".into(),
                track_id: track.into(),
                kind: wire::TrackKind::Video.into(),
            }],
        })
    };
    let first = query(&mut client, now);
    assert_eq!(
        (
            first.resource,
            first.revision,
            first.grant_revision,
            first.cut,
            first.offset
        ),
        (desired.resource, desired.revision, 9, 0, 0)
    );
    let retry = client.control_deadline().unwrap();
    assert_eq!(query(&mut client, retry), first);
    assert!(answer(&mut client, first.request, 8, page(11, 0, "discard"), retry).is_empty());
    assert!(answer(&mut client, first.request, 9, page(11, 0, "discard"), retry).is_empty());
    assert!(client.selector_snapshot(5).unwrap().matches.is_empty());
    let second = query(&mut client, retry);
    assert_eq!((second.cut, second.offset), (11, 1));
    assert!(
        answer(
            &mut client,
            second.request,
            9,
            Outcome::Restart(true),
            retry
        )
        .is_empty()
    );
    let after = client.control_deadline().unwrap();
    let fresh = query(&mut client, after);
    assert_eq!((fresh.cut, fresh.offset), (0, 0));
    assert!(answer(&mut client, second.request, 9, page(11, 1, "stale"), after).is_empty());
    assert!(answer(&mut client, fresh.request, 9, page(12, 0, "a"), after).is_empty());
    let final_page = query(&mut client, after);
    assert_eq!((final_page.cut, final_page.offset), (12, 1));
    assert_eq!(
        answer(&mut client, final_page.request, 9, page(12, 1, "b"), after).len(),
        1
    );
    assert_eq!(
        client
            .selector_snapshot(5)
            .unwrap()
            .matches
            .iter()
            .map(|row| row.track_id.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b"]
    );
    client.stage(resource, None).unwrap();
    assert!(client.next_frame().unwrap().is_none());
    assert!(client.selector_snapshot(5).is_none());
}

#[test]
fn web_exact_lookup_never_enters_ordered_state_and_fences_retirement() {
    use core::{
        num::{NonZeroU16, NonZeroU64},
        time::Duration,
    };
    use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
    use pulsebeam_proto::native_lite::WebResourceBootstrap;
    use wire::{control_source_lookup_result::Outcome, datagram};

    let mut client = NativeState::new(32 * 1024, participant()).unwrap();
    client
        .enable_web(
            1,
            WebResourceBootstrap {
                generation: NonZeroU64::MIN,
                media_packet_bytes: NonZeroU16::new(1200).unwrap(),
                profiles: Vec::new(),
            },
            Duration::ZERO,
        )
        .unwrap();
    let out = SctpResourceRtp::new(ResourceSender::Client, 1024).unwrap();
    let input = SctpResourceRtp::new(ResourceSender::Edge, 1024).unwrap();
    client.refresh_web_session(Duration::ZERO);
    let packet = client.poll_web(Duration::ZERO).unwrap().unwrap();
    let request = datagram::decode_ownership_request(out.payload(&packet).unwrap(), 1024).unwrap();
    let session = datagram::encode_ownership_result(
        &wire::ControlOwnershipResult {
            request: request.request,
            authorization: Some(wire::Authorization {
                revision: 9,
                expires_at_unix_seconds: 300,
            }),
            ..Default::default()
        },
        1024,
    )
    .unwrap();
    client
        .receive_web(&input.packet(0, 0, &session).unwrap(), Duration::ZERO)
        .unwrap();

    let resource = Resource::LogicalData(crate::TrackSelector {
        room: "room".into(),
        participant_id: "peer".into(),
        track_id: "payload".into(),
    });
    let address = wire::LogicalSourceAddress {
        room: "room".into(),
        participant_id: "peer".into(),
        track_id: "payload".into(),
        kind: wire::TrackKind::Data.into(),
    };
    client
        .stage(
            resource.clone(),
            Some(wire::ResourceSpec {
                settings: Some(wire::ResourceSettings {
                    enabled: Some(true),
                    receive: None,
                }),
                declaration: Some(wire::resource_spec::Declaration::LogicalSubscription(
                    wire::LogicalSubscriptionSpec {
                        source: Some(address.clone()),
                    },
                )),
            }),
        )
        .unwrap();
    assert!(client.next_frame().unwrap().is_none());
    let lookup = |client: &mut NativeState, now| {
        let packet = client.poll_web(now).unwrap().unwrap();
        datagram::decode_source_lookup_request(out.payload(&packet).unwrap(), 1024).unwrap()
    };
    let sent = lookup(&mut client, Duration::ZERO);
    assert_eq!(sent.grant_revision, 9);
    assert_eq!(sent.source, Some(address));
    let retry = client.control_deadline().unwrap();
    assert_eq!(lookup(&mut client, retry), sent);

    let track = |participant: &str| wire::Track {
        room_id: "room".into(),
        participant_id: participant.into(),
        track_id: "payload".into(),
        publication_id: "exact".into(),
        kind: Some(wire::track::Kind::Data(wire::DataTrack {
            delivery: wire::DataDelivery::Ordered.into(),
            byte_record: true,
            ..Default::default()
        })),
    };
    let reply = |client: &mut NativeState, request, grant_revision, participant, now| {
        let data = datagram::encode_source_lookup_result(
            &wire::ControlSourceLookupResult {
                request,
                grant_revision,
                outcome: Some(Outcome::Track(track(participant))),
            },
            1024,
        )
        .unwrap();
        client
            .receive_web(&input.packet(0, 0, &data).unwrap(), now)
            .unwrap()
    };
    assert!(reply(&mut client, sent.request, 8, "peer", retry).is_empty());
    assert!(reply(&mut client, sent.request, 9, "different", retry).is_empty());
    assert_eq!(reply(&mut client, sent.request, 9, "peer", retry).len(), 1);
    assert_eq!(
        client.logical_offer(&resource).unwrap().1.source,
        Some(track("peer"))
    );
    assert!(reply(&mut client, sent.request, 9, "peer", retry).is_empty());
    let refresh = client.control_deadline().unwrap();
    let latest = lookup(&mut client, refresh);
    assert_ne!(latest.request, sent.request);
    for _ in 0..crate::resource_control::FAST_RETRY.len() {
        let tick = client.control_deadline().unwrap();
        assert_eq!(lookup(&mut client, tick), latest);
    }
    let refresh = client.control_deadline().unwrap();
    let fresh = lookup(&mut client, refresh);
    assert_ne!(fresh.request, latest.request);
    assert!(reply(&mut client, latest.request, 9, "peer", refresh).is_empty());
    let denied = datagram::encode_source_lookup_result(
        &wire::ControlSourceLookupResult {
            request: fresh.request,
            grant_revision: 9,
            outcome: Some(Outcome::Refused(wire::FailureCode::PermissionDenied.into())),
        },
        1024,
    )
    .unwrap();
    client
        .receive_web(&input.packet(0, 0, &denied).unwrap(), refresh)
        .unwrap();
    let refusal = client.evaluation(&resource).unwrap();
    assert_eq!(
        refusal.rejection.as_ref().unwrap().code(),
        wire::FailureCode::PermissionDenied
    );
    assert!(client.logical_offer(&resource).is_none());
    assert!(client.poll_web(refresh).unwrap().is_none());
    client.accept_subscription_grant(10);
    let replacement = lookup(&mut client, refresh);
    assert_ne!(replacement.request, fresh.request);
    client.stage(resource.clone(), None).unwrap();
    assert!(client.next_frame().unwrap().is_none());
    assert!(client.poll_web(refresh).unwrap().is_none());
    assert!(reply(&mut client, replacement.request, 9, "peer", refresh).is_empty());
    assert!(client.logical_offer(&resource).is_none());
}

#[test]
fn web_publication_keeps_exact_binding_and_fences_delayed_ready() {
    use core::{
        num::{NonZeroU16, NonZeroU64},
        time::Duration,
    };
    use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
    use pulsebeam_proto::native_lite::{
        Direction, ExtensionForm, ResourceCarrier, RtpProfile, WebResourceBootstrap,
    };
    use wire::{
        control_intent::Action, control_result::Outcome, datagram, resource_spec::Declaration,
    };

    let parameters = audio_parameters("carrier".into());
    let profile = RtpProfile::from_applied_media(
        17,
        Direction::ClientToEdge,
        ResourceCarrier::Web,
        ExtensionForm::OneByte,
        &parameters,
    )
    .unwrap();
    let format = parameters.codec.as_ref().unwrap().format.clone();
    let spec = |enabled| wire::ResourceSpec {
        settings: Some(wire::ResourceSettings {
            enabled: Some(enabled),
            receive: None,
        }),
        declaration: Some(Declaration::Publication(wire::PublicationSpec {
            track_id: "voice".into(),
            kind: Some(wire::publication_spec::Kind::Audio(
                wire::AudioPublication {
                    binding: Some(wire::TrackBinding {
                        transport: Some(wire::track_binding::Transport::Rtp(parameters.clone())),
                    }),
                },
            )),
        })),
    };
    let resource = Resource::Publication {
        kind: wire::TrackKind::Audio,
        track_id: "voice".into(),
    };
    let mut client = NativeState::new(32 * 1024, participant()).unwrap();
    client
        .apply(&frame(vec![session(1, 999, None)], false))
        .unwrap();
    let generation = NonZeroU64::new(17).unwrap();
    client
        .enable_web(
            1,
            WebResourceBootstrap {
                generation,
                media_packet_bytes: NonZeroU16::new(1200).unwrap(),
                profiles: vec![profile],
            },
            Duration::ZERO,
        )
        .unwrap();
    let client_rtp = SctpResourceRtp::new(ResourceSender::Client, 1024).unwrap();
    let edge_rtp = SctpResourceRtp::new(ResourceSender::Edge, 1024).unwrap();
    let poll = |client: &mut NativeState, now| {
        let packet = client.poll_web(now).unwrap().unwrap();
        datagram::decode_resource_request(client_rtp.payload(&packet).unwrap(), 1024).unwrap()
    };
    let reply =
        |client: &mut NativeState, intent: &wire::ControlIntent, epoch, version, outcome| {
            let body = datagram::encode_resource_observation(
                &wire::ResourceObservation {
                    generation: epoch,
                    result: Some(wire::ControlResult {
                        resource: intent.resource,
                        revision: intent.revision,
                        version,
                        outcome: Some(outcome),
                    }),
                },
                1024,
            )
            .unwrap();
            client
                .receive_web(&edge_rtp.packet(0, 0, &body).unwrap(), Duration::ZERO)
                .unwrap()
        };
    client.stage(resource.clone(), Some(spec(true))).unwrap();
    assert!(client.next_frame().unwrap().is_none());
    let first = poll(&mut client, Duration::ZERO);
    assert_eq!(
        first.attachment,
        Some(wire::resource_request::Attachment::Web(
            wire::WebRtpInstance::try_from(&parameters).unwrap()
        ))
    );
    let request = first.intent.unwrap();
    assert!(datagram::is_web_resource_key(request.resource));
    let retry_at = client.control_deadline().unwrap();
    assert!(client.poll_web(Duration::from_millis(1)).unwrap().is_none());
    assert_eq!(poll(&mut client, retry_at).intent, Some(request.clone()));
    let live = |activity| {
        Outcome::Live(wire::ControlLive {
            binding_id: request.resource,
            publication_id: "exact".into(),
            track: Some(wire::Track {
                publication_id: "exact".into(),
                track_id: "voice".into(),
                room_id: "room".into(),
                participant_id: "self".into(),
                kind: Some(wire::track::Kind::Audio(wire::AudioTrack {
                    format: format.clone(),
                })),
            }),
            activity: Some(activity as i32),
        })
    };
    assert!(
        reply(
            &mut client,
            &request,
            18,
            1,
            live(wire::MediaActivity::Idle)
        )
        .is_empty()
    );
    let Outcome::Live(incumbent) = live(wire::MediaActivity::Idle) else {
        panic!()
    };
    let mut wrong_label = incumbent.clone();
    wrong_label.track.as_mut().unwrap().track_id = "other".into();
    let mut wrong_binding = incumbent;
    wrong_binding.binding_id += 1;
    for stale in [wrong_label, wrong_binding] {
        assert!(reply(&mut client, &request, 17, 99, Outcome::Live(stale)).is_empty());
    }
    assert!(client.eligible(&resource).is_none());
    assert_eq!(
        reply(
            &mut client,
            &request,
            17,
            1,
            live(wire::MediaActivity::Idle)
        )
        .len(),
        1
    );
    assert_eq!(
        client.eligible(&resource).unwrap().activity(),
        wire::MediaActivity::Idle
    );
    client.stage(resource.clone(), Some(spec(false))).unwrap();
    let warm = poll(&mut client, retry_at);
    let intent = warm.intent.unwrap();
    assert_eq!(warm.attachment, None);
    assert!(
        matches!(intent.action, Some(Action::Publication(value)) if value.binding_id == Some(request.resource) && value.profile_id == 17)
    );
    assert!(client.eligible(&resource).is_none());
    client.stage(resource.clone(), None).unwrap();
    let retire = poll(&mut client, retry_at).intent.unwrap();
    assert!(matches!(retire.action, Some(Action::Retire(_))));
    assert!(
        reply(
            &mut client,
            &request,
            17,
            2,
            live(wire::MediaActivity::Active)
        )
        .is_empty()
    );
    assert!(client.eligible(&resource).is_none());
    assert_eq!(
        reply(
            &mut client,
            &retire,
            17,
            3,
            Outcome::Retired(wire::control_result::Retired {})
        )
        .len(),
        1
    );
    assert!(!client.owned.contains_key(&request.resource));
}

#[test]
fn bounded_batches_emit_current_targets_for_mixed_resources() {
    for long in [false, true] {
        let mut client = NativeState::new(1024 * 1024, participant()).unwrap();
        let mut remaining = BTreeMap::new();
        for index in 0..(2 * codec::MAX_RECORDS + 4) {
            let suffix = if long { "x".repeat(100) } else { String::new() };
            let id = alloc::format!("{index:03}{suffix}");
            let stream = u32::try_from(index + 1).unwrap();
            let (resource, desired) = if index % 2 == 0 {
                let track_id = if long {
                    alloc::format!("{index:03}{}", "y".repeat(33))
                } else {
                    id
                };
                let mut desired = spec(true, stream);
                let Some(wire::resource_spec::Declaration::Publication(publication)) =
                    desired.declaration.as_mut()
                else {
                    panic!("publication")
                };
                publication.track_id = track_id.clone();
                let kind = if long {
                    publication.kind = Some(wire::publication_spec::Kind::Audio(
                        wire::AudioPublication {
                            binding: Some(wire::TrackBinding {
                                transport: Some(wire::track_binding::Transport::Rtp(
                                    audio_parameters("x".repeat(256)),
                                )),
                            }),
                        },
                    ));
                    wire::TrackKind::Audio
                } else {
                    wire::TrackKind::Data
                };
                (Resource::Publication { kind, track_id }, desired)
            } else {
                let (resource, kind, binding, receive) = if long {
                    (
                        Resource::Reception(MediaSlot::RemoteAudio(stream)),
                        wire::TrackKind::Audio,
                        wire::TrackBinding {
                            transport: Some(wire::track_binding::Transport::Rtp(audio_parameters(
                                "x".repeat(256),
                            ))),
                        },
                        Some(wire::resource_settings::Receive::Audio(Default::default())),
                    )
                } else {
                    (
                        Resource::DataSubscription(id.clone()),
                        wire::TrackKind::Data,
                        binding(stream),
                        None,
                    )
                };
                (
                    resource,
                    wire::ResourceSpec {
                        settings: Some(wire::ResourceSettings {
                            enabled: Some(true),
                            receive,
                        }),
                        declaration: Some(wire::resource_spec::Declaration::Subscription(
                            wire::SubscriptionSpec {
                                publication_id: id,
                                kind: kind as i32,
                                source_room: "room".into(),
                                binding: Some(binding),
                            },
                        )),
                    },
                )
            };
            client
                .stage(resource.clone(), Some(desired.clone()))
                .unwrap();
            remaining.insert(resource, desired);
        }

        let mut first_sent = None;
        let mut batches = 0;
        while !remaining.is_empty() {
            batches += 1;
            assert!(batches <= 2 * codec::MAX_RECORDS + 4);
            let bytes = client.next_frame().unwrap().unwrap();
            assert!(bytes.len() <= codec::MAX_FRAME_SIZE);
            let batch = codec::decode_client(&bytes).unwrap();
            assert!(!batch.records.is_empty() && batch.records.len() <= codec::MAX_RECORDS);
            if batches == 1 && !long {
                assert_eq!(batch.records.len(), codec::MAX_RECORDS);
            }
            for record in &batch.records {
                let desired = record.desired.as_ref().unwrap();
                let Some(wire::desired_state::Value::Present(spec)) = &desired.value else {
                    panic!("present")
                };
                let resource = remaining
                    .iter()
                    .find_map(|(resource, expected)| {
                        (expected == spec.as_ref() && resource.matches_spec(spec))
                            .then(|| resource.clone())
                    })
                    .unwrap();
                assert_eq!(**spec, remaining.remove(&resource).unwrap());
                if first_sent.is_none() {
                    first_sent = Some((resource, (**spec).clone(), record.owned));
                }
            }
            if batches == 1 && long {
                assert!(batch.records.len() < codec::MAX_RECORDS);
                let revision = u64::try_from(batch.records.len() + 1).unwrap();
                let mut oversized = batch.clone();
                oversized.records.push(desired_record(
                    revision,
                    revision,
                    Some(remaining.first_key_value().unwrap().1.clone()),
                ));
                assert!(oversized.encoded_len() > codec::MAX_FRAME_SIZE);
            }
            if batches == 1 {
                let (resource, desired, _) = first_sent.as_ref().unwrap();
                let mut newer = desired.clone();
                newer.settings.as_mut().unwrap().enabled = Some(false);
                client.stage(resource.clone(), Some(newer)).unwrap();
            }
            for (resource, desired) in &mut remaining {
                let enabled = desired.settings.as_mut().unwrap().enabled.as_mut().unwrap();
                *enabled = !*enabled;
                client
                    .stage(resource.clone(), Some(desired.clone()))
                    .unwrap();
            }
        }
        assert!(batches >= 3);
        assert!(client.next_frame().unwrap().is_none());
        let (resource, _, reference) = first_sent.unwrap();
        client.stage(resource, None).unwrap();
        let retirement = next(&mut client);
        assert_eq!(retirement.len(), 1);
        assert_eq!(retirement[0].0, reference);
        assert_eq!(
            retirement[0].1.value,
            Some(wire::desired_state::Value::Absent(true))
        );
        assert!(client.next_frame().unwrap().is_none());
    }
}

#[test]
fn ordered_session_and_latest_evaluation_gate_media_without_discarding_rejected_acceptance() {
    let mut client = NativeState::new(1024 * 1024, participant()).unwrap();
    client.stage(resource(), Some(spec(true, 1))).unwrap();
    next(&mut client);
    client
        .apply(&frame(
            alloc::vec![record(1, live(1, spec(true, 1)))],
            false,
        ))
        .unwrap();
    assert!(client.converged(&resource()));
    assert_eq!(
        client.evaluation(&resource()).unwrap().evaluated_revision,
        1
    );
    assert!(client.eligible(&resource()).is_none());
    assert!(client.tracks().is_empty());
    assert!(client.participants().is_empty());
    let accepted = client.confirmed(&resource()).unwrap().clone();
    let retained = client.retained_bytes;
    let mut lookup = spec(true, 1);
    lookup.declaration = Some(wire::resource_spec::Declaration::LogicalSubscription(
        wire::LogicalSubscriptionSpec {
            source: Some(wire::LogicalSourceAddress {
                room: "room".into(),
                participant_id: "alice".into(),
                kind: wire::TrackKind::Data as i32,
                track_id: "updates".into(),
            }),
        },
    ));
    let lookup = wire::ConfirmedState {
        evaluated_revision: 1,
        rejection: None,
        value: Some(wire::confirmed_state::Value::LogicalSubscription(Box::new(
            wire::LogicalSubscriptionState {
                spec: Some(lookup),
                ..Default::default()
            },
        ))),
    };
    assert!(matches!(
        client.apply(&frame(alloc::vec![record(1, lookup)], false)),
        Err(SignalingError::Invalid("accepted declaration"))
    ));
    assert_eq!(client.confirmed(&resource()), Some(&accepted));
    assert_eq!(client.retained_bytes, retained);
    client
        .apply(&frame(alloc::vec![session(1, 2_000_000_000, None)], true))
        .unwrap();
    assert!(client.initial_complete());
    assert!(client.eligible(&resource()).is_some());
    client.stage(resource(), Some(spec(false, 1))).unwrap();
    assert!(client.eligible(&resource()).is_none());
    assert!(client.evaluation(&resource()).is_none());
    assert!(matches!(
        client.confirmed(&resource()).unwrap().value,
        Some(wire::confirmed_state::Value::Owned(_))
    ));
    assert_eq!(next(&mut client)[0].1.revision, 2);
    client.stage(resource(), Some(spec(true, 1))).unwrap();
    assert!(client.next_frame().unwrap().is_none());
    client
        .apply(&frame(
            alloc::vec![record(1, live(1, spec(true, 1)))],
            false,
        ))
        .unwrap();
    assert!(client.next_frame().unwrap().is_none());
    assert!(client.eligible(&resource()).is_none());
    assert!(!client.converged(&resource()));
    let mut rejected_disable = live(2, spec(true, 1));
    rejected_disable.rejection = Some(wire::Failure {
        code: wire::FailureCode::InternalFailure as i32,
        diagnostic: String::new(),
    });
    client
        .apply(&frame(alloc::vec![record(1, rejected_disable)], false))
        .unwrap();
    assert_eq!(next(&mut client)[0].1.revision, 3);
    let mut rejected = live(3, spec(true, 1));
    rejected.rejection = Some(wire::Failure {
        code: wire::FailureCode::CapacityExceeded as i32,
        diagnostic: String::new(),
    });
    let changes = client
        .apply(&frame(alloc::vec![record(1, rejected.clone())], false))
        .unwrap();
    assert!(matches!(
        changes.as_slice(),
        [Change::Owned {
            new_evaluation: true,
            ..
        }]
    ));
    let changes = client
        .apply(&frame(alloc::vec![record(1, rejected)], false))
        .unwrap();
    assert!(
        changes.is_empty(),
        "duplicate confirmation does not unblock work"
    );
    assert!(client.eligible(&resource()).is_some());
    assert!(!client.converged(&resource()));
    assert_eq!(
        client
            .evaluation(&resource())
            .unwrap()
            .rejection
            .as_ref()
            .unwrap()
            .code,
        wire::FailureCode::CapacityExceeded as i32
    );
    client.stage(resource(), Some(spec(true, 1))).unwrap();
    assert!(client.next_frame().unwrap().is_none());
    client.accept_subscription_grant(2);
    assert!(client.next_frame().unwrap().is_none());
    client.stage(resource(), Some(spec(false, 1))).unwrap();
    let retry = next(&mut client);
    assert_eq!((retry[0].0, retry[0].1.revision), (1, 4));
    assert!(client.confirmed(&resource()).unwrap().rejection.is_some());
    assert!(
        client.evaluation(&resource()).is_none(),
        "old rejection is not the new retry outcome"
    );
    assert!(client.eligible(&resource()).is_none());
}

#[test]
fn replacement_waits_for_terminal_cutoff_and_late_completion_cannot_reopen_a_retired_reference() {
    let mut client = NativeState::new(1024 * 1024, participant()).unwrap();
    client.stage(resource(), Some(spec(true, 1))).unwrap();
    next(&mut client);
    client.stage(resource(), Some(spec(true, 2))).unwrap();
    let retirement = next(&mut client);
    assert_eq!((retirement[0].0, retirement[0].1.revision), (1, 2));
    assert_eq!(
        retirement[0].1.value,
        Some(wire::desired_state::Value::Absent(true))
    );
    assert!(client.next_frame().unwrap().is_none());
    client
        .apply(&frame(
            alloc::vec![record(1, live(1, spec(true, 1)))],
            false,
        ))
        .unwrap();
    assert!(client.eligible(&resource()).is_none());
    client
        .apply(&frame(alloc::vec![record(1, absent(2))], false))
        .unwrap();
    assert!(client.source_references.is_empty());
    assert!(client.participant_references.is_empty());
    let replacement = next(&mut client);
    assert_eq!((replacement[0].0, replacement[0].1.revision), (3, 3));
    assert!(
        client
            .apply(&frame(
                alloc::vec![record(1, live(1, spec(true, 1)))],
                false
            ))
            .is_err()
    );
    assert!(client.eligible(&resource()).is_none());
}

#[test]
fn terminal_session_ignores_later_records_and_completion_and_renewal_can_narrow_expiry() {
    let mut client = NativeState::new(1024 * 1024, participant()).unwrap();
    client
        .apply(&frame(alloc::vec![session(1, 2_000_000_000, None)], false))
        .unwrap();
    client
        .apply(&frame(alloc::vec![session(2, 1_900_000_000, None)], false))
        .unwrap();
    assert_eq!(
        client
            .session()
            .unwrap()
            .authorization
            .as_ref()
            .unwrap()
            .revision,
        2
    );
    client
        .apply(&frame(
            alloc::vec![
                session(
                    2,
                    1_900_000_000,
                    Some(wire::CloseReason::AuthorizationRevoked)
                ),
                session(3, 2_000_000_000, None)
            ],
            true,
        ))
        .unwrap();
    assert!(client.terminal());
    assert!(!client.initial_complete());
    assert!(client.next_frame().unwrap().is_none());
    assert!(client.stage(resource(), Some(spec(true, 1))).is_err());
    assert_eq!(
        client
            .session()
            .unwrap()
            .authorization
            .as_ref()
            .unwrap()
            .revision,
        2
    );
}

#[test]
fn scoped_memory_failure_preserves_existing_work_and_refuses_unbounded_staging() {
    let mut client = NativeState::new(4096, participant()).unwrap();
    client.stage(resource(), Some(spec(true, 1))).unwrap();
    next(&mut client);
    let before = client.retained_bytes;
    let other = Resource::Publication {
        kind: wire::TrackKind::Data,
        track_id: "other".into(),
    };
    let mut other_spec = spec(true, 2);
    let Some(wire::resource_spec::Declaration::Publication(publication)) =
        other_spec.declaration.as_mut()
    else {
        panic!("publication")
    };
    publication.track_id = "other".into();
    client.memory_limit = before;
    assert!(client.stage(other, Some(other_spec)).is_err());
    assert_eq!(client.retained_bytes, before);
    assert_eq!(client.targets.len(), 1);
    client.stage(resource(), None).unwrap();
    let retirement = next(&mut client);
    client
        .apply(&frame(
            alloc::vec![record(1, absent(retirement[0].1.revision))],
            false,
        ))
        .unwrap();
    assert_eq!(client.retained_bytes, 0);
    assert!(client.targets.is_empty());
    assert!(client.owned.is_empty());
}
