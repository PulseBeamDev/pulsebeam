use super::*;
use core::{
    num::{NonZeroU16, NonZeroU64},
    time::Duration,
};
use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
use pulsebeam_proto::native_lite::{
    Direction, ExtensionForm, ResourceCarrier, RtpProfile, WebResourceBootstrap,
};
use wire::{control_intent::Action, control_result::Outcome, datagram, resource_spec::Declaration};

fn client(profiles: Vec<RtpProfile>) -> NativeState {
    NativeState::new(
        128 * 1024,
        participant(),
        1,
        WebResourceBootstrap {
            generation: NonZeroU64::new(17).unwrap(),
            sctp_packet_bytes: std::num::NonZeroU16::new(1058).unwrap(),
            media_packet_bytes: NonZeroU16::new(1200).unwrap(),
            profiles,
        },
        Duration::ZERO,
    )
    .unwrap()
}

fn outgoing(client: &mut NativeState, now: Duration) -> Vec<u8> {
    let packet = client.poll_web(now).unwrap().unwrap();
    SctpResourceRtp::new(ResourceSender::Client, 1024)
        .unwrap()
        .payload(&packet)
        .unwrap()
        .to_vec()
}

fn apply(client: &mut NativeState, body: &[u8], now: Duration) -> Vec<Change> {
    let edge = SctpResourceRtp::new(ResourceSender::Edge, 1024).unwrap();
    client
        .receive_web(&edge.packet(0, 0, body).unwrap(), now)
        .unwrap()
}

fn authorized(profiles: Vec<RtpProfile>) -> NativeState {
    let mut client = client(profiles);
    let now = Duration::ZERO;
    client.refresh_web_session(now);
    let request = datagram::decode_ownership_request(&outgoing(&mut client, now), 1024).unwrap();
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

    assert_eq!(apply(&mut client, &session, now), vec![Change::Session]);
    client.accept_subscription_grant(9);
    client
}

fn poll(client: &mut NativeState, now: Duration) -> wire::ResourceRequest {
    datagram::decode_resource_request(&outgoing(client, now), 1024).unwrap()
}

fn reply(
    client: &mut NativeState,
    now: Duration,
    intent: &wire::ControlIntent,
    epoch: u64,
    version: u64,
    outcome: Outcome,
) -> Vec<Change> {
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

    apply(client, &body, now)
}

fn participant() -> wire::Participant {
    wire::Participant {
        participant_id: "self".into(),
        room_id: "room".into(),
    }
}

fn audio_parameters(cname: String) -> wire::RtpParameters {
    wire::RtpParameters {
        extmap_allow_mixed: None,
        mid: "receive".into(),
        codec: Some(wire::RtpCodecParameters {
            payload_type: Some(111),
            format: Some(
                wire::CodecFormat::from(wire::codec_format::Codec::Opus(
                    wire::OpusParameters::default(),
                ))
                .into(),
            ),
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
fn session_retries_and_fences_old_queries_after_renewal_and_close() {
    let mut client = client(Vec::new());
    let query = |client: &mut NativeState, now| {
        datagram::decode_ownership_request(&outgoing(client, now), 1024)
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
                    revision: if closed.is_some() { 3 } else { 2 },
                    expires_at_unix_seconds: if closed.is_some() { 350 } else { 400 },
                }),
                closed,
            },
            1024,
        )
        .unwrap();

        apply(client, &body, now)
    };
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

    assert!(apply(&mut client, &lite_result, retry).is_empty());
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

    let renewed = datagram::encode_ownership_result(
        &wire::ControlOwnershipResult {
            request: latest,
            authorization: Some(wire::Authorization {
                revision: 3,
                expires_at_unix_seconds: 350,
            }),
            ..Default::default()
        },
        1024,
    )
    .unwrap();
    assert_eq!(apply(&mut client, &renewed, refresh), vec![Change::Session]);
    assert_eq!(
        client
            .session()
            .unwrap()
            .authorization
            .as_ref()
            .unwrap()
            .expires_at_unix_seconds,
        350
    );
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
fn selector_commits_only_a_completed_current_cut_and_reopens_on_renewal() {
    use wire::control_selector_page_result::Outcome as Page;
    let mut client = authorized(vec![]);
    let now = Duration::ZERO;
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

    let desired = poll(&mut client, now);
    assert!(desired.attachment.is_none());
    let desired = desired.intent.unwrap();
    assert!(matches!(
        desired.action,
        Some(wire::control_intent::Action::Selector(_))
    ));

    assert_eq!(
        reply(
            &mut client,
            now,
            &desired,
            17,
            1,
            Outcome::Selector(wire::control_result::SelectorAccepted {})
        )
        .len(),
        1
    );
    assert!(client.selector_snapshot(5).unwrap().matches.is_empty());

    let query = |client: &mut NativeState, now| {
        datagram::decode_selector_page_request(&outgoing(client, now), 1024).unwrap()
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
        Page::Page(wire::ControlSelectorPage {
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
    assert!(answer(&mut client, second.request, 9, Page::Restart(true), retry).is_empty());
    let after = client.control_deadline().unwrap();
    let fresh = query(&mut client, after);
    assert_eq!((fresh.cut, fresh.offset), (0, 0));
    assert!(answer(&mut client, second.request, 9, page(11, 1, "stale"), after).is_empty());

    let chunk = |offset: u32| {
        Page::Page(wire::ControlSelectorPage {
            cut: 12,
            offset,
            total: 100,
            status: wire::SelectorMatchStatus::Complete.into(),
            matches: (offset..(offset + 16).min(100))
                .map(|i| wire::LogicalSourceAddress {
                    room: "room".into(),
                    participant_id: "peer".into(),
                    track_id: format!("camera-{i:03}"),
                    kind: wire::TrackKind::Video.into(),
                })
                .collect(),
        })
    };
    let mut next = fresh;
    for offset in (0..100).step_by(16) {
        assert_eq!(next.offset, offset);
        assert!(client.selector_snapshot(5).unwrap().matches.is_empty());
        let changes = answer(&mut client, next.request, 9, chunk(offset), after);
        if offset < 96 {
            assert!(changes.is_empty());
            next = query(&mut client, after);
            assert_eq!(next.cut, 12);
        } else {
            assert_eq!(changes.len(), 1);
        }
    }
    let rows = &client.selector_snapshot(5).unwrap().matches;
    assert_eq!(rows.len(), 100);
    assert!(
        rows.iter()
            .enumerate()
            .all(|(i, row)| row.track_id == format!("camera-{i:03}"))
    );
    let denial = Outcome::Gone(wire::Failure {
        code: wire::FailureCode::PermissionDenied.into(),
        diagnostic: String::new(),
    });
    // A broken continuation cannot displace a complete set.
    let after = client.control_deadline().unwrap();
    let first = query(&mut client, after);
    assert!(
        answer(
            &mut client,
            first.request,
            9,
            page(13, 0, "duplicate"),
            after
        )
        .is_empty()
    );
    let next = query(&mut client, after);
    assert!(
        answer(
            &mut client,
            next.request,
            9,
            page(13, 1, "duplicate"),
            after
        )
        .is_empty()
    );
    assert_eq!(client.selector_snapshot(5).unwrap().matches.len(), 100);
    let after = client.control_deadline().unwrap();
    assert_eq!(poll(&mut client, after).intent.as_ref(), Some(&desired));
    assert!(
        reply(
            &mut client,
            after,
            &desired,
            17,
            1,
            Outcome::Selector(wire::control_result::SelectorAccepted {})
        )
        .is_empty()
    );
    assert_eq!(client.selector_snapshot(5).unwrap().matches.len(), 100);
    let after = client.control_deadline().unwrap();
    let reset = query(&mut client, after);
    assert_eq!((reset.cut, reset.offset), (0, 0));
    let empty = Page::Page(wire::ControlSelectorPage {
        cut: 14,
        status: wire::SelectorMatchStatus::Complete.into(),
        ..Default::default()
    });
    assert_eq!(answer(&mut client, reset.request, 9, empty, after).len(), 1);
    assert!(client.selector_snapshot(5).unwrap().matches.is_empty());
    // Renewal can precede the old grant's terminal observation.
    client.accept_subscription_grant(10);
    assert!(client.poll_web(after).unwrap().is_none());
    assert_eq!(reply(&mut client, after, &desired, 17, 2, denial).len(), 1);
    assert!(client.selector_snapshot(5).is_none());
    let reopened = poll(&mut client, after).intent.unwrap();
    assert_ne!(reopened.resource, desired.resource);
    assert!(reopened.revision > desired.revision);
    client.stage(resource, None).unwrap();
    assert!(matches!(
        poll(&mut client, after).intent.unwrap().action,
        Some(Action::Retire(_))
    ));
}

#[test]
fn exact_lookup_fences_withdrawn_and_retired_sources() {
    use wire::control_source_lookup_result::Outcome;
    let mut client = authorized(vec![]);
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

    let lookup = |client: &mut NativeState, now| {
        datagram::decode_source_lookup_request(&outgoing(client, now), 1024).unwrap()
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
        kind: Some(wire::track::Kind::Data(wire::DataTrack::topic(
            wire::DataDelivery::Ordered,
        ))),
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

        apply(client, &data, now)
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

    apply(&mut client, &denied, refresh);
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

    assert!(client.poll_web(refresh).unwrap().is_none());
    assert!(reply(&mut client, replacement.request, 9, "peer", refresh).is_empty());
    assert!(client.logical_offer(&resource).is_none());
}

#[test]
fn publication_keeps_exact_binding_and_fences_delayed_ready() {
    let parameters = audio_parameters("carrier".into());
    let profile = RtpProfile::from_applied_media(
        17,
        Direction::ClientToEdge,
        ResourceCarrier::Web,
        ExtensionForm::OneByte,
        &parameters,
    )
    .unwrap();
    let format = parameters.codec.as_ref().unwrap().media_format().cloned();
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

    let mut client = authorized(vec![profile]);
    client.stage(resource.clone(), Some(spec(false))).unwrap();
    client.stage(resource.clone(), Some(spec(true))).unwrap();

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
            retry_at,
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
        assert!(
            reply(
                &mut client,
                retry_at,
                &request,
                17,
                99,
                Outcome::Live(stale)
            )
            .is_empty()
        );
    }
    assert!(client.eligible(&resource).is_none());
    assert_eq!(
        reply(
            &mut client,
            retry_at,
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
        matches!(&intent.action, Some(Action::Publication(value)) if value.binding_id == Some(request.resource) && value.profile_id == 17)
    );
    assert!(client.eligible(&resource).is_none());

    let rejection = Outcome::Failure(wire::Failure {
        code: wire::FailureCode::CapacityExceeded.into(),
        diagnostic: String::new(),
    });
    assert_eq!(
        reply(&mut client, retry_at, &intent, 17, 2, rejection.clone()).len(),
        1
    );
    assert!(reply(&mut client, retry_at, &intent, 17, 2, rejection).is_empty());
    assert!(client.evaluation(&resource).unwrap().rejection.is_some());
    assert!(client.eligible(&resource).is_none());
    assert!(matches!(
        client.confirmed(&resource).unwrap().value,
        Some(wire::confirmed_state::Value::Owned(_))
    ));
    client.stage(resource.clone(), None).unwrap();
    let retire = poll(&mut client, retry_at).intent.unwrap();
    assert!(matches!(retire.action, Some(Action::Retire(_))));
    assert!(
        reply(
            &mut client,
            retry_at,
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
            retry_at,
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

fn resource() -> Resource {
    Resource::Publication {
        kind: wire::TrackKind::Data,
        track_id: "updates".into(),
    }
}

fn binding(stream: u32) -> wire::TrackBinding {
    wire::SctpRtpInstance {
        stream_id: stream,
        primary: stream,
        rtcp_sender: 99,
    }
    .install(90_000, 1058)
    .track_binding()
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
                    opaque: Some(wire::OpaqueOptions::topic(wire::DataDelivery::Ordered)),
                    binding: Some(binding(stream)),
                })),
            },
        )),
    }
}

#[test]
fn replacement_waits_for_cutoff_and_releases_its_memory() {
    let mut client = authorized(vec![RtpProfile::sctp_opaque(
        3,
        Direction::ClientToEdge,
        pulsebeam_proto::native_lite::OpaqueClock::Khz90,
    )]);
    let now = Duration::ZERO;
    let session_bytes = client.session().unwrap().encoded_len();
    client.stage(resource(), Some(spec(true, 3))).unwrap();
    client.stage(resource(), None).unwrap();
    assert!(client.poll_web(now).unwrap().is_none());
    assert_eq!(client.retained_bytes, session_bytes);
    client.stage(resource(), Some(spec(true, 3))).unwrap();
    let first = poll(&mut client, now).intent.unwrap();
    assert_eq!(first.revision, 1);
    client.stage(resource(), Some(spec(true, 4))).unwrap();
    assert!(client.retaining(&resource()));
    assert_eq!(client.reference(&resource()), None);
    let retire = poll(&mut client, now).intent.unwrap();
    assert_eq!(retire.resource, first.resource);
    assert!(matches!(retire.action, Some(Action::Retire(_))));
    client.stage(resource(), None).unwrap();
    assert!(client.retaining(&resource()));
    client.stage(resource(), Some(spec(false, 3))).unwrap();
    client.stage(resource(), Some(spec(true, 4))).unwrap();
    assert_eq!(client.reference(&resource()), None);
    assert!(client.poll_web(now).unwrap().is_none());
    let retired = Outcome::Retired(wire::control_result::Retired {});
    assert_eq!(
        reply(&mut client, now, &retire, 17, 1, retired.clone()).len(),
        1
    );
    let replacement = poll(&mut client, now);
    assert!(matches!(
        replacement.attachment,
        Some(wire::resource_request::Attachment::Sctp(
            wire::SctpRtpInstance {
                stream_id: 4,
                primary: 4,
                rtcp_sender: 99
            }
        ))
    ));
    let replacement = replacement.intent.unwrap();
    assert_ne!(replacement.resource, first.resource);
    assert!(reply(&mut client, now, &retire, 17, 2, retired.clone()).is_empty());
    assert_eq!(client.reference(&resource()), Some(replacement.resource));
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

    let retire = poll(&mut client, now).intent.unwrap();
    assert_eq!(retire.resource, replacement.resource);
    assert_eq!(reply(&mut client, now, &retire, 17, 1, retired).len(), 1);
    assert_eq!(client.retained_bytes, session_bytes);
    assert!(client.targets.is_empty());
    assert!(client.predecessors.is_empty());
    assert!(client.pending_retirements.is_empty());
    assert!(client.owned.is_empty());
}
