use super::*;
use crate::control::lifecycle::TrackLifecycleOperation;
use crate::control::permissions::ResourcePermissions;
use crate::control::topology::TrackAncestry;
use crate::entity::{ParticipantId, TrackKind};
use crate::track::{Track, TrackMeta};
use pulsebeam_core::auth::grants::{Action, Grant, GrantSet, TrackKind as GrantKind};

fn permissions(
    actions: Vec<Action>,
    publisher: Option<&str>,
    kind: Option<GrantKind>,
    label: Option<&str>,
) -> ResourcePermissions {
    ResourcePermissions::Grants {
        joined_room: Some(RoomId::new("sdp-scope").unwrap()),
        grants: GrantSet::new(vec![
            Grant::new(
                vec!["sdp-scope".into()],
                vec![Action::Join],
                None,
                None,
                None,
            )
            .unwrap(),
            Grant::new(
                vec!["sdp-scope".into()],
                actions,
                publisher.map(str::to_owned),
                kind,
                label.map(str::to_owned),
            )
            .unwrap(),
        ])
        .unwrap(),
    }
}

#[test]
fn current_room_join_is_checked_before_preparation_and_commit() {
    let mut actor = actor();
    let room_external = RoomId::new("sdp-scope").unwrap();
    let room = room_external;
    let participant = crate::entity::fixture_participant_id();
    let now = pulsebeam_runtime::time::Instant::now();
    let wall = SystemTime::now();
    let previous = authorization_lease(i64::MAX as u64, wall, now, "sdp-scope", room, participant);
    assert!(previous.allows_current_room());
    let transport = actor.core.reserve_transport(SocketId::new(0));
    actor
        .commit_reserved_candidate(
            participant,
            room,
            transport,
            connection_id(1),
            previous.clone(),
            SignalingProtocol::State,
            wall,
        )
        .unwrap();
    let grant_set = |rooms: &str, action| {
        GrantSet::new(vec![
            Grant::new(vec![rooms.into()], vec![action], None, None, None).unwrap(),
        ])
        .unwrap()
    };
    for permissions in [
        ResourcePermissions::Denied,
        ResourcePermissions::Grants {
            joined_room: Some(room_external),
            grants: GrantSet::default(),
        },
        ResourcePermissions::Grants {
            joined_room: Some(room_external),
            grants: grant_set("sdp-scope", Action::Publish),
        },
        ResourcePermissions::Grants {
            joined_room: Some(room_external),
            grants: grant_set("other", Action::Join),
        },
        ResourcePermissions::Grants {
            joined_room: Some(RoomId::new("other").unwrap()),
            grants: grant_set("*", Action::Join),
        },
    ] {
        let mut lease = previous.clone();
        lease.permissions = permissions;
        assert!(!lease.allows_current_room());
        assert!(matches!(
            actor.begin_create_participant(CreateParticipant {
                state: ParticipantState {
                    connection_id: connection_id(2),
                    authorization: lease.clone(),
                },
                selection: crate::control::sdp::Selection::Whip(Default::default()),
                offer: Negotiator::parse_offer(publishing_offer()).unwrap()
            }),
            Err(ControllerError::AuthorizationRejected)
        ));
        let candidate_transport = actor.core.reserve_transport(SocketId::new(0));
        assert!(matches!(
            actor.commit_reserved_candidate(
                participant,
                room,
                candidate_transport,
                connection_id(2),
                lease,
                SignalingProtocol::State,
                wall
            ),
            Err(ControllerError::AuthorizationRejected)
        ));
        actor.core.release_transport(candidate_transport);
        let current = actor.core.registry.get_participant(&participant).unwrap();
        assert_eq!(current.connection_id, connection_id(1));
        assert_eq!(current.authorization, previous);
        assert_eq!(actor.authorization_expiries.len(), 1);
        assert!(actor.command_backlog.is_empty());
        assert!(actor.native_connections.is_empty());
    }
}

fn publishing_offer() -> String {
    sdp_offer(str0m::media::Direction::SendOnly)
}

fn sdp_offer(direction: str0m::media::Direction) -> String {
    let mut rtc = str0m::RtcConfig::new().build(std::time::Instant::now());
    rtc.add_local_candidate(
        str0m::Candidate::builder()
            .udp()
            .host("127.0.0.1:5000".parse().unwrap())
            .build()
            .unwrap(),
    );
    let mut change = rtc.sdp_api();
    change.add_media(str0m::media::MediaKind::Audio, direction, None, None, None);
    change.add_media(str0m::media::MediaKind::Video, direction, None, None, None);
    change.apply().unwrap().0.to_sdp_string()
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn whip_checks_all_canonical_publications_before_materialization_and_retains_scope_on_refresh()
 {
    let mut actor = actor();
    actor.negotiator = Negotiator::new(vec![pulsebeam_rtc::LocalCandidate::Udp(
        "127.0.0.1:6000".parse().unwrap(),
    )]);
    let room = RoomId::new("sdp-scope").unwrap();
    let participant = crate::entity::fixture_participant_id();
    let now = pulsebeam_runtime::time::Instant::now();
    let wall = SystemTime::now();
    let mut lease = authorization_lease(i64::MAX as u64, wall, now, "sdp-scope", room, participant);
    lease.permissions = permissions(
        vec![Action::Publish],
        None,
        Some(GrantKind::Video),
        Some("video"),
    );
    let refreshed = lease.refresh_at(wall, now).unwrap();
    assert_eq!(refreshed.permissions(), lease.permissions());
    let (_, names) =
        crate::control::sdp::whip_query(Some("room=sdp-scope&track=video.camera&track=audio.mic"))
            .unwrap();
    let message = |lease| CreateParticipant {
        selection: crate::control::sdp::Selection::Whip(names.clone()),
        state: ParticipantState {
            connection_id: connection_id(1),
            authorization: lease,
        },
        offer: Negotiator::parse_offer(publishing_offer()).unwrap(),
    };
    let rejected = actor
        .begin_create_participant(message(refreshed))
        .err()
        .expect("disallowed offer must not materialize");
    assert!(
        matches!(rejected, ControllerError::AuthorizationRejected),
        "{rejected:?}"
    );
    assert!(actor.core.registry.get_participant(&participant).is_none());
    assert!(!actor.core.registry.has_room(&ProjectRoomKey::fixture(room)));
    assert_eq!(
        actor
            .lifecycle
            .sources_in_room(ProjectRoomKey::fixture(room))
            .count(),
        0
    );
    assert!(actor.command_backlog.is_empty());
    lease.permissions = ResourcePermissions::Grants {
        joined_room: Some(RoomId::new("sdp-scope").unwrap()),
        grants: GrantSet::new(
            [(GrantKind::Audio, "mic"), (GrantKind::Video, "camera")]
                .into_iter()
                .map(|(kind, label)| {
                    Grant::new(
                        vec!["sdp-scope".into()],
                        vec![Action::Publish],
                        None,
                        Some(kind),
                        Some(label.into()),
                    )
                    .unwrap()
                })
                .chain(std::iter::once(
                    Grant::new(
                        vec!["sdp-scope".into()],
                        vec![Action::Join],
                        None,
                        None,
                        None,
                    )
                    .unwrap(),
                ))
                .collect(),
        )
        .unwrap(),
    };
    let pending = actor.begin_create_participant(message(lease)).unwrap();
    assert!(actor.core.reserved(pending.transport));
    let Some(SocketCommand::MaterializeParticipant { config, .. }) = pending.command.as_ref()
    else {
        panic!("authorized materialization")
    };
    assert_eq!(config.resources.media_sections().len(), 2);
    for media in config.resources.media_sections() {
        assert!(matches!(
            media
                .publish_name
                .as_ref()
                .map(crate::entity::TrackId::as_str),
            Some("mic" | "camera")
        ));
    }
    actor.core.release_transport(pending.transport);
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn whep_authorizes_the_complete_roomless_selection_and_routes_only_exact_publications() {
    use crate::control::sdp::{self, Selection};
    let mut actor = actor();
    let socket = SocketId::new(0);
    actor.negotiator = Negotiator::new(vec![pulsebeam_rtc::LocalCandidate::Udp(
        "127.0.0.1:6000".parse().unwrap(),
    )]);
    let audio_room = RoomId::new("studio").unwrap();
    let video_room = RoomId::new("stage").unwrap();
    let audio_owner = ParticipantId::new("audio-owner").unwrap();
    let video_owner = ParticipantId::new("video-owner").unwrap();
    let listener = ParticipantId::new("listener").unwrap();
    let listener_connection = connection_id(3);
    let now = pulsebeam_runtime::time::Instant::now();
    let wall = SystemTime::now();
    let offer = sdp_offer(str0m::media::Direction::RecvOnly);
    let codec_probe = actor.core.reserve_transport(socket);
    let (rtc, _, _) = actor
        .negotiator
        .create_answer(
            offer.clone(),
            crate::control::ufrag::credentials(0, 0, codec_probe),
            now,
            None,
        )
        .unwrap();
    actor.core.release_transport(codec_probe);

    let mut publications = Vec::new();
    for (index, room, owner, kind, labels) in [
        (
            1,
            audio_room,
            audio_owner,
            TrackKind::Audio,
            ["ambience", "mic"],
        ),
        (
            2,
            video_room,
            video_owner,
            TrackKind::Video,
            ["backdrop", "camera"],
        ),
    ] {
        let address = actor.core.reserve_transport(socket);
        let connection = connection_id(index);
        let expiry = wall.duration_since(UNIX_EPOCH).unwrap().as_secs() + 60;
        let publisher = authorization_lease(expiry, wall, now, room.as_str(), room, owner);
        actor
            .commit_reserved_candidate(
                owner,
                room,
                address,
                connection,
                publisher,
                SignalingProtocol::State,
                wall,
            )
            .unwrap();
        let media_kind = if kind == TrackKind::Audio {
            pulsebeam_rtc::MediaKind::Audio
        } else {
            pulsebeam_rtc::MediaKind::Video
        };
        let format = sdp::codec_format(
            rtc.session
                .senders
                .iter()
                .find(|sender| sender.kind == media_kind)
                .unwrap()
                .codec,
        )
        .unwrap();
        for label in labels {
            let mut track = source(room, owner, connection, kind, label);
            match &mut track {
                Track::Audio(audio) => audio.format = Some(format.clone()),
                Track::Video(video) => video.format = Some(format.clone()),
                Track::Data(_) => unreachable!(),
            }
            publications.push(track.id());
            actor.handle_endpoint_event((connection, EndpointEvent::TrackPublished(track)));
        }
    }

    let grant = |room: RoomId, publisher: ParticipantId, kind, label: &str| {
        Grant::new(
            vec![room.as_str().to_owned()],
            vec![Action::Subscribe],
            Some(publisher.as_str().to_owned()),
            Some(kind),
            Some(label.to_owned()),
        )
        .unwrap()
    };
    let message = |selector: &str| {
        let authorization = VerifiedAuthorization {
            token_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
            grants: GrantSet::new(vec![
                grant(audio_room, audio_owner, GrantKind::Audio, "mic"),
                grant(video_room, video_owner, GrantKind::Video, "camera"),
            ])
            .unwrap(),
            project_id: *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID,
            room_id: None,
            participant_id: listener,
            expiry: AuthorizationExpiry::from_unix_seconds(
                wall.duration_since(UNIX_EPOCH).unwrap().as_secs() + 60,
            ),
        };
        CreateParticipant {
            state: ParticipantState {
                connection_id: listener_connection,
                authorization: AuthorizationLease::from_verified(authorization, wall, now).unwrap(),
            },
            selection: Selection::Whep(sdp::whep_query(Some(selector)).unwrap()),
            offer: Negotiator::parse_offer(offer.clone()).unwrap(),
        }
    };
    let selection = "track=studio.audio-owner.audio.mic&track=stage.video-owner.video.camera";
    assert!(matches!(
        actor.begin_create_participant(message(
            "track=studio.audio-owner.audio.mic&track=stage.video-owner.video.secret"
        )),
        Err(ControllerError::AuthorizationRejected)
    ));
    assert!(
        actor
            .core
            .registry
            .get_connection(listener_connection)
            .is_none()
    );
    let pending = actor.begin_create_participant(message(selection)).unwrap();
    assert!(pending.scope.room.is_none());
    let Some(SocketCommand::MaterializeParticipant { config, .. }) = pending.command.as_ref()
    else {
        panic!("authorized WHEP materialization")
    };
    for (media, expected) in config
        .resources
        .media_sections()
        .iter()
        .zip([publications[1], publications[3]])
    {
        assert_eq!(media.receive_publication, Some(expected));
    }
    actor.commit_materialization(pending, wall).unwrap();
    let forwarded: Vec<_> = publications
        .iter()
        .copied()
        .filter(|publication| {
            actor.lifecycle.viewers(*publication).any(|grant| {
                grant.connection() == listener_connection
                    && actor.lifecycle.is_current_fabric_grant(grant)
            })
        })
        .collect();
    assert_eq!(forwarded, [publications[1], publications[3]]);
    let (_, receiver) = actor
        .core
        .registry
        .get_connection(listener_connection)
        .unwrap();
    assert!(receiver.scope.room.is_none());
    assert_eq!(receiver.profile, SignalingProtocol::Whep);
}

pub(super) fn source(
    room: RoomId,
    origin: ParticipantId,
    connection: ConnectionId,
    kind: TrackKind,
    label: &str,
) -> Track {
    let meta = TrackMeta {
        room: crate::entity::ProjectRoomKey::fixture(room),
        id: crate::entity::fixture_publication(connection, kind, label),
        origin,
        connection_id: connection,
        track_id: Some(crate::entity::TrackId::new(label).unwrap()),
    };
    match kind {
        TrackKind::Audio => Track::audio(meta),
        TrackKind::Video => Track::video(meta, Vec::new()),
        TrackKind::Data => {
            Track::data_publication(meta, pulsebeam_proto::state::DataDelivery::Ordered)
        }
    }
}

fn selector_viewer(
    actor: &mut ControllerActor,
    subscriber: ParticipantId,
    connection: ConnectionId,
    publisher: &str,
    spec: pulsebeam_proto::state::SubscriptionSelectorSpec,
) -> crate::control::native::handoff::EndpointHandoff {
    use crate::control::native::handoff;
    use pulsebeam_proto::state as wire;
    let room = RoomId::new("sdp-scope").unwrap();
    let scope = ProjectRoomKey::fixture(room);
    let mut lease = AuthorizationLease::fixture(scope.into(), subscriber);
    lease.permissions = permissions(vec![Action::Subscribe], Some(publisher), None, None);
    let request = wire::ResourceRequest {
        generation: 1,
        intent: Some(wire::ControlIntent {
            resource: RECEIVER,
            revision: 1,
            action: Some(wire::control_intent::Action::Selector(
                wire::ControlSelector {
                    spec: Some(spec),
                    enabled: Some(true),
                },
            )),
        }),
        attachment: None,
    };
    let transport = actor.core.reserve_transport(SocketId::new(0));
    actor
        .commit_reserved_candidate(
            subscriber,
            room,
            transport,
            connection,
            lease.clone(),
            SignalingProtocol::State,
            SystemTime::now(),
        )
        .unwrap();
    let (controller, endpoint) = handoff::pair(
        connection,
        actor.native_ready_tx.clone(),
        crate::entity::fixture_authorization_expiry(),
    );
    let mut handler = StateProtocolHandler::new(
        subscriber,
        Some(room),
        None,
        controller,
        receiver_resources(),
    );
    handler.model.identify(scope.project, connection);
    handler
        .model
        .authorization(i64::MAX, 1, lease.permissions)
        .unwrap();
    actor.native_connections.insert(
        connection,
        NativeService {
            handler,
            deadline: None,
        },
    );
    request_receiver(actor, &endpoint, &request);
    endpoint
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn replacing_whip_with_different_names_withdraws_a_completed_selector_match() {
    use pulsebeam_proto::state::{self as wire, control_selector_page_result::Outcome, datagram};
    let (mut actor, _receivers) = actor_with_receivers(1);
    let room = RoomId::new("sdp-scope").unwrap();
    let writer = ParticipantId::new("writer").unwrap();
    let publish = |actor: &mut ControllerActor, id, label: &str| {
        let transport = actor.core.reserve_transport(SocketId::new(0));
        actor
            .commit_reserved_candidate(
                writer,
                room,
                transport,
                id,
                AuthorizationLease::fixture(ProjectRoomKey::fixture(room).into(), writer),
                SignalingProtocol::Whip,
                SystemTime::now(),
            )
            .unwrap();
        let track = source(room, writer, id, TrackKind::Audio, label);
        actor
            .lifecycle
            .publish(track.clone(), &actor.core.registry)
            .unwrap();
        actor.observe_native_source(track.meta(), true);
    };
    publish(&mut actor, connection_id(1), "mic");
    let mut endpoint = selector_viewer(
        &mut actor,
        ParticipantId::new("viewer").unwrap(),
        connection_id(2),
        "writer",
        wire::SubscriptionSelectorSpec {
            track_id: Some("mic".into()),
            ..Default::default()
        },
    );
    assert!(matches!(
        receiver_result(&mut endpoint).outcome,
        Some(wire::control_result::Outcome::Selector(_))
    ));
    let mut page = |actor: &mut ControllerActor, request| {
        actor.service_native_connections();
        let query = wire::ControlSelectorPageRequest {
            request,
            grant_revision: 1,
            resource: RECEIVER,
            revision: 1,
            cut: 0,
            offset: 0,
        };
        assert!(endpoint.input_datagram(
            &datagram::encode_selector_page_request(&query, datagram::MAX_CONTROL_BYTES).unwrap()
        ));
        actor.service_native_connections();
        let result = datagram::decode_selector_page_result(
            &endpoint.output_datagram().unwrap(),
            datagram::MAX_CONTROL_BYTES,
        )
        .unwrap();
        let Some(Outcome::Page(page)) = result.outcome else {
            panic!("missing completed page")
        };
        page
    };
    let before = page(&mut actor, 1);
    assert_eq!(before.total, 1);
    publish(&mut actor, connection_id(3), "ambient");
    let after = page(&mut actor, 2);
    assert_eq!(after.total, 0);
    assert_ne!(before.cut, after.cut);
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn direct_interest_renews_while_other_publications_scan_sparse_selectors() {
    use crate::control::controller::{
        ownership::{
            ClaimRank,
            observations::{EndpointFact, PublicationFact},
        },
        peer_ownership::provisioned,
    };
    use crate::entity::{ConnectionId, EndpointKey};
    use std::num::NonZeroU64;
    let (mut actor, _receivers) = actor_with_receivers(1);
    let room = RoomId::new("sdp-scope").unwrap();
    let viewer = ParticipantId::new("listener").unwrap();
    let _live = selector_viewer(
        &mut actor,
        viewer,
        connection_id(1),
        "writer",
        Default::default(),
    );
    let other = ParticipantId::new("other-listener").unwrap();
    let _misses: Vec<_> = (2..768)
        .map(|i| {
            selector_viewer(
                &mut actor,
                ParticipantId::new(&format!("v{i}")).unwrap(),
                ConnectionId::new(),
                "other",
                Default::default(),
            )
        })
        .collect();
    let successor = ConnectionId::new();
    let _other = selector_viewer(&mut actor, other, successor, "writer", Default::default());
    let network = pulsebeam_link::LinkControl::new()
        .unwrap()
        .reserve_network_id()
        .unwrap();
    let session = actor
        .peer_ownership
        .open(
            pulsebeam_core::identity::NodeId::new(),
            NonZeroU64::MIN,
            Some(network),
        )
        .unwrap();
    let mut facts = Vec::new();
    for i in 0..=64 {
        let name = if i == 0 {
            "writer".to_string()
        } else {
            format!("z{i}")
        };
        let participant = ParticipantId::new(&name).unwrap();
        let id = ConnectionId::new();
        let track = crate::control::native::fixture::audio_track(TrackMeta {
            room: ProjectRoomKey::fixture(room),
            id: crate::entity::fixture_publication(id, TrackKind::Audio, "mic"),
            origin: participant,
            connection_id: id,
            track_id: Some(crate::entity::TrackId::new("mic").unwrap()),
        });
        facts.push((
            EndpointKey {
                room: track.meta().room,
                participant,
            },
            EndpointFact {
                claim: ClaimRank::root(id),
                publications: Box::new([PublicationFact::from_track(&track).unwrap()]),
            },
        ));
        actor
            .lifecycle
            .publish_ingress(track, network, &actor.core.registry)
            .unwrap();
    }
    let now = pulsebeam_runtime::time::Instant::now();
    actor
        .peer_ownership
        .snapshot(
            session,
            NonZeroU64::MIN,
            facts.into_boxed_slice(),
            now,
            now + Duration::from_secs(15),
        )
        .unwrap();
    let mut viewers = [(viewer, connection_id(1)), (other, successor)].into_iter();
    provisioned::check_direct_renewal(&mut actor, session, network, |actor| {
        let (viewer, connection) = viewers.next().unwrap();
        let mut revoked = AuthorizationLease::fixture(ProjectRoomKey::fixture(room).into(), viewer);
        revoked.permissions = ResourcePermissions::Denied;
        actor
            .core
            .registry
            .update_authorization(&viewer, connection, revoked);
    })
    .await;
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn direct_interest_reaches_the_authorized_tail_of_a_shared_selector() {
    let (mut actor, _receivers) = actor_with_receivers(1);
    let room = RoomId::new("sdp-scope").unwrap();
    let scope = ProjectRoomKey::fixture(room);
    let wall = SystemTime::now();
    let track = source(
        room,
        ParticipantId::new("writer").unwrap(),
        connection_id(1),
        TrackKind::Audio,
        "mic",
    );
    let transport = actor.core.reserve_transport(SocketId::new(0));
    actor
        .core
        .registry
        .commit_candidate(
            track.meta().origin,
            scope,
            transport,
            connection_id(1),
            SignalingProtocol::State,
        )
        .unwrap();
    actor
        .lifecycle
        .publish(track.clone(), &actor.core.registry)
        .unwrap();
    let mut endpoints = Vec::new();
    for index in 1..=33 {
        let subscriber = ParticipantId::new(&format!("viewer-{index}")).unwrap();
        let connection = connection_id(index + 1);
        endpoints.push(selector_viewer(
            &mut actor,
            subscriber,
            connection,
            if index == 33 { "writer" } else { "other" },
            Default::default(),
        ));
        actor
            .lifecycle
            .set_owned_subscription(
                connection,
                crate::control::topology::OwnedSubscription {
                    source_room: scope,
                    subscriber,
                    reference: RECEIVER + 1,
                    track: track.id(),
                    lifetime: actor.lifecycle.lifetime(track.id()),
                    enabled: false,
                },
                &actor.core.registry,
            )
            .unwrap();
    }
    // The first 33 positions are disabled receivers. The next 32 selectors
    // intersect a grant, but only the last selector permits this publisher.
    let limit = u64::try_from(wall.duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap() + 3000;
    let mut cursor = None;
    for _ in 0..2 {
        let mut remaining = 32;
        assert_eq!(
            actor.direct_media_interest_expiry(&track, wall, limit, &mut cursor, &mut remaining),
            None
        );
        assert!(cursor.is_some());
        assert_eq!(remaining, 0);
    }
    let mut remaining = 32;
    assert_eq!(
        actor.direct_media_interest_expiry(&track, wall, limit, &mut cursor, &mut remaining),
        Some(limit)
    );
    assert!(cursor.take().is_some());
    assert_eq!(remaining, 30);

    // A saved position is not a grant. Recheck the last viewer after withdrawal.
    let mut remaining = 65;
    assert_eq!(
        actor.direct_media_interest_expiry(&track, wall, limit, &mut cursor, &mut remaining),
        None
    );
    assert!(cursor.is_some());
    let tail = ParticipantId::new("viewer-33").unwrap();
    let mut narrowed = AuthorizationLease::fixture(scope.into(), tail);
    narrowed.permissions = permissions(vec![Action::Subscribe], Some("other"), None, None);
    actor
        .core
        .registry
        .update_authorization(&tail, connection_id(34), narrowed);
    let mut remaining = 1;
    assert_eq!(
        actor.direct_media_interest_expiry(&track, wall, limit, &mut cursor, &mut remaining),
        None
    );
    assert!(cursor.is_none());
    assert_eq!(remaining, 0);
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn publisher_renewal_fences_held_writes_before_worker_cleanup() {
    use crate::fabric::{
        Control, Emission, RtpSourceEncoding, WritePermit, subscriber::Subscriber,
    };
    use pulsebeam_runtime::rt::ManagedService;
    let mut actor = actor();
    let room = RoomId::new("sdp-scope").unwrap();
    let scope = ProjectRoomKey::fixture(room);
    let publisher = ParticipantId::new("publisher").unwrap();
    let connection = connection_id(1);
    let wall = SystemTime::now();
    let now = pulsebeam_runtime::time::Instant::now();
    let lease = AuthorizationLease::fixture(scope.into(), publisher);
    let mut replacement = *lease.authority.clone();
    let transport = actor.core.reserve_transport(SocketId::new(0));
    actor
        .commit_reserved_candidate(
            publisher,
            room,
            transport,
            connection,
            lease,
            SignalingProtocol::State,
            wall,
        )
        .unwrap();
    let mut endpoint = native_endpoint(&mut actor, connection, publisher, room);
    let mut install = |label, primary: u32| {
        let track = source(room, publisher, connection, TrackKind::Audio, label);
        let meta = track.meta().clone();
        actor.handle_endpoint_event((connection, EndpointEvent::TrackPublished(track)));
        let (control, origin, driver) = Control::fixture(meta.id);
        let sender = origin
            .publisher(
                Emission::new(pulsebeam_core::fabric::Profile::Opus, &[]).unwrap(),
                None,
            )
            .unwrap();
        actor.handle_endpoint_event((
            connection,
            EndpointEvent::LocalFabricRtpSourceReady {
                meta: meta.clone(),
                encoding: RtpSourceEncoding {
                    primary: primary.into(),
                    rid: None,
                    payload_type: 111_u8.into(),
                },
                source: sender.source(),
            },
        ));
        assert!(
            actor
                .lifecycle
                .network_publisher(scope, meta.id, &actor.core.registry)
                .is_some()
        );
        let viewer = connection_id(2);
        let (sink, receiver) = control.subscriber(viewer, None).unwrap();
        let authority = control
            .try_install(sender.origin(), &sink, Subscriber::new(viewer, meta.id))
            .unwrap();
        let mut service = ManagedService::without_socket(driver);
        crate::fabric::turn(&mut service);
        let permit = WritePermit {
            authority,
            parent: None,
            expires: None,
        };
        assert!(permit.is_live());
        (meta.id, permit, (origin, sender, receiver, service))
    };
    let (mic, kept, _mic) = install("mic", 1);
    let (fx, removed, _fx) = install("fx", 2);
    let ResourcePermissions::Grants { grants, .. } = permissions(
        vec![Action::Publish],
        None,
        Some(GrantKind::Audio),
        Some("mic"),
    ) else {
        unreachable!()
    };
    replacement.grants = grants;
    let renew = |actor: &mut ControllerActor, authorization, expected_revision| {
        actor.replace_authorization(
            ReplaceAuthorization {
                authorization,
                connection_id: connection,
                expected_revision,
            },
            wall,
            now,
        )
    };
    assert!(renew(&mut actor, replacement.clone(), 2).is_err());
    assert!(kept.is_live() && removed.is_live());
    assert_eq!(renew(&mut actor, replacement.clone(), 1).unwrap(), 2);
    assert!(removed.authority.grant().is_live());
    assert!(!removed.is_live());
    assert!(kept.is_live());
    assert_eq!(endpoint.grant_update(), Some((2, replacement.expiry)));
    replacement.grants = full_grants("*");
    assert_eq!(renew(&mut actor, replacement, 2).unwrap(), 3);
    assert!(!removed.is_live());
    assert!(
        actor
            .lifecycle
            .network_publisher(scope, fx, &actor.core.registry)
            .is_none()
    );
    actor
        .lifecycle
        .unpublish(
            EndpointKey {
                room: scope,
                participant: publisher,
            },
            mic,
            &actor.core.registry,
        )
        .unwrap();
    assert!(!kept.is_live());
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn exact_subscriptions_revoke_only_denied_grants_and_never_reopen_them() {
    let mut actor = actor_with_sockets(2);
    let room = RoomId::new("sdp-scope").unwrap();
    let publisher = ParticipantId::new("publisher").unwrap();
    let other = ParticipantId::new("other").unwrap();
    let subscriber = ParticipantId::new("alice").unwrap();
    let now = pulsebeam_runtime::time::Instant::now();
    let wall = SystemTime::now();
    let mut lease = authorization_lease(i64::MAX as u64, wall, now, "sdp-scope", room, subscriber);
    lease.permissions = permissions(
        vec![Action::Subscribe],
        Some("publisher"),
        Some(GrantKind::Audio),
        None,
    );
    for (index, (participant, socket)) in [(publisher, 0), (other, 0), (subscriber, 1)]
        .into_iter()
        .enumerate()
    {
        let socket = SocketId::try_from(socket).unwrap();
        let transport = actor.core.reserve_transport(socket);
        actor
            .commit_reserved_candidate(
                participant,
                room,
                transport,
                connection_id(u8::try_from(index + 1).unwrap()),
                if participant == subscriber {
                    lease.clone()
                } else {
                    AuthorizationLease::fixture(ProjectRoomKey::fixture(room).into(), participant)
                },
                if participant == subscriber {
                    SignalingProtocol::Whep
                } else {
                    SignalingProtocol::Whip
                },
                wall,
            )
            .unwrap();
    }
    let connection = connection_id(1);
    let sources = [
        source(room, publisher, connection, TrackKind::Audio, "mic"),
        source(room, publisher, connection, TrackKind::Audio, "fx"),
        source(room, other, connection_id(2), TrackKind::Audio, "mic"),
        source(room, publisher, connection, TrackKind::Video, "camera"),
    ];
    for (index, track) in sources.iter().enumerate() {
        actor
            .lifecycle
            .publish(track.clone(), &actor.core.registry)
            .unwrap();
        actor.lifecycle.set_owned_subscription(
            connection_id(3),
            crate::control::topology::OwnedSubscription {
                source_room: ProjectRoomKey::fixture(room),
                subscriber,
                reference: u64::try_from(index + 1).unwrap(),
                track: track.id(),
                lifetime: actor.lifecycle.lifetime(track.id()),
                enabled: true,
            },
            &actor.core.registry,
        );
        assert_eq!(
            actor.lifecycle.viewers(track.id()).count(),
            usize::from(index < 2)
        );
    }
    let first = actor
        .lifecycle
        .viewers(sources[0].id())
        .next()
        .unwrap()
        .clone();
    let second = actor
        .lifecycle
        .viewers(sources[1].id())
        .next()
        .unwrap()
        .clone();
    lease.permissions = permissions(
        vec![Action::Subscribe],
        Some("publisher"),
        Some(GrantKind::Audio),
        Some("mic"),
    );
    lease.revision += 1;
    actor
        .core
        .registry
        .update_authorization(&subscriber, connection_id(3), lease.clone());
    assert_eq!(
        actor
            .core
            .registry
            .get_participant(&subscriber)
            .unwrap()
            .authorization,
        lease
    );
    let removed = actor
        .lifecycle
        .reconcile(TrackAncestry::from_track(&sources[1]), &actor.core.registry);
    assert!(
        matches!(removed.operations.as_slice(),[TrackLifecycleOperation::Revoke(grant, _)] if grant.same_grant(&second))
    );
    assert!(!second.is_live());
    let preserved = actor
        .lifecycle
        .reconcile(TrackAncestry::from_track(&sources[0]), &actor.core.registry);
    assert!(preserved.operations.is_empty());
    assert!(actor.lifecycle.is_current_fabric_grant(&first));
    lease.permissions = permissions(
        vec![Action::Subscribe],
        Some("publisher"),
        Some(GrantKind::Audio),
        None,
    );
    lease.revision += 1;
    actor
        .core
        .registry
        .update_authorization(&subscriber, connection_id(3), lease.clone());
    assert_eq!(
        actor
            .core
            .registry
            .get_participant(&subscriber)
            .unwrap()
            .authorization,
        lease
    );
    actor
        .lifecycle
        .reconcile(TrackAncestry::from_track(&sources[1]), &actor.core.registry);
    let restored = actor
        .lifecycle
        .viewers(sources[1].id())
        .next()
        .unwrap()
        .clone();
    assert!(restored.is_live() && !restored.same_grant(&second));
    assert!(!second.is_live());

    // Publisher authority can narrow while the worker still owns the track.
    let mut writer = actor
        .core
        .registry
        .get_incarnation(publisher, connection)
        .unwrap()
        .authorization
        .clone();
    writer.permissions = permissions(
        vec![Action::Publish],
        None,
        Some(GrantKind::Audio),
        Some("mic"),
    );
    writer.revision += 1;
    actor
        .core
        .registry
        .update_authorization(&publisher, connection, writer);
    for (track, allowed) in [
        (&sources[0], true),
        (&sources[1], false),
        (&sources[2], true),
        (&sources[3], false),
    ] {
        let meta = track.meta();
        let registry = &actor.core.registry;
        let lifecycle = &actor.lifecycle;
        let endpoint = EndpointKey {
            room: meta.room,
            participant: meta.origin,
        };
        assert_eq!(
            lifecycle
                .network_source(meta.room, meta.id, registry)
                .is_some(),
            allowed
        );
        assert_eq!(
            lifecycle
                .current_named_source(endpoint, track.kind(), meta.track_id.unwrap(), registry)
                .is_some(),
            allowed
        );
        assert_eq!(
            lifecycle
                .source_for_connection(meta.room, connection_id(3), meta.id, registry)
                .is_some(),
            allowed
        );
    }
    let removed = actor
        .lifecycle
        .reconcile(TrackAncestry::from_track(&sources[1]), &actor.core.registry);
    assert!(
        matches!(removed.operations.as_slice(), [TrackLifecycleOperation::Revoke(grant, _)] if grant.same_grant(&restored))
    );
    assert!(!restored.is_live());
    assert!(actor.lifecycle.is_current_fabric_grant(&first));
}
