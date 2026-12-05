use super::*;
use crate::{
    ice_tcp::{self, FlowRoute, TcpIngress, fixture_ingress::Inbox},
    route::NodeTransportAddress,
    shard::core::ShardCore,
};
use pulsebeam_runtime::net::tcp;
use std::num::NonZeroUsize;

pub(super) fn start(
    actor: &mut ControllerActor<'_>,
    room: ProjectRoomKey,
    participant: ParticipantId,
    shard: ShardId,
    connection: ConnectionId,
) -> (
    NodeTransportAddress,
    crate::control::ufrag::IceUfrag,
    oneshot::Receiver<Result<CreateParticipantReply, ControllerError>>,
) {
    let now = Instant::now();
    let transport = actor.core.reserve_transport(shard, now);
    let ufrag = actor
        .core
        .reserve_ice_ufrag(
            0,
            0,
            crate::ice_aliases::Target {
                address: transport,
                connection,
            },
            now,
        )
        .unwrap();
    let (ack, received) = oneshot::channel();
    let (reply, response) = oneshot::channel();
    let profile = SignalingProtocol::Whip;
    actor.start_materialization(RequiredAction::Materialize {
        pending: PendingMaterialization {
            native: None,
            shard,
            request: Some(MaterializationRequest::Rtc(
                ShardCommand::MaterializeParticipant {
                    transport,
                    ingress: actor.core.ice_ingress(crate::ice_aliases::Target {
                        address: transport,
                        connection,
                    }),
                    config: Box::new(crate::participant::ConnectionConfig {
                        residence: None,
                        scope: room.into(),
                        participant_id: participant,
                        connection_id: connection,
                        profile,
                        authorization_expiry: None,
                        rtc: crate::control::application_only_test_connection(),
                        resources: crate::control::NegotiatedResources::empty_for_test(),
                    }),
                    defer_install: false,
                    ack,
                    installed: None,
                },
            )),
            ack: Some(received),
            participant,
            claim: ownership::ClaimRank::root(connection),
            authorization: None,
            profile,
            transport,
            scope: room.into(),
            answer: "answer".to_owned(),
            whep_bindings: Default::default(),
            owned: None,
        },
        reply: MaterializationReply::Create(reply),
    });
    (transport, ufrag, response)
}

struct HeldWriter {
    route: FlowRoute,
    adopted: oneshot::Sender<bool>,
    retirement: ice_tcp::WriterRetirement,
    stale: ice_tcp::PreparedTcpWrite,
    queued: crate::participant::batcher::Handoff,
    _peer: tcp::Reader,
    _peer_writer: tcp::Writer,
}

async fn hold_writer(
    original: &mut ShardCore,
    address: NodeTransportAddress,
    alias: &crate::control::ufrag::IceUfrag,
    listener: std::net::SocketAddr,
    inbox: &mut Inbox,
) -> HeldWriter {
    let peer = tcp::TcpStream::connect(listener).await.unwrap();
    let (reader, mut writer) = tcp::split(peer, 128).unwrap();
    let username = pulsebeam_steer::IceUfrag::new(0, 0, alias.token(), alias.epoch());
    writer
        .send(&crate::ice_aliases::fixture_stun_request(username))
        .await
        .unwrap();
    let Some(TcpIngress::Adopt {
        flow,
        first_stun,
        reply,
    }) = inbox.receiver.recv().await
    else {
        panic!("missing ICE-TCP adoption");
    };
    let route = flow.route;
    assert_eq!(route.address, address);
    let ticket = crate::participant::batcher::Handoff {
        destination: address,
        branch: crate::shard::router::FabricLocalBranch::from_scope(
            pulsebeam_rtc::MediaScope::new(std::num::NonZeroU128::MIN),
        )
        .unwrap(),
        ingress: None,
        id: 1,
    };
    let stale = flow.prepare_write(b"pre-cutoff", ticket).unwrap();
    let queued = crate::participant::batcher::Handoff { id: 2, ..ticket };
    let retirement = flow
        .prepare_write(b"queued", queued)
        .unwrap()
        .submit()
        .unwrap();
    // The shard adopts this real socket. Hold delivery of its positive reply so the
    // TCP task cannot close its I/O just because the predecessor requests cancellation.
    let (adopted, accepted) = oneshot::channel();
    original.on_tcp_ingress(TcpIngress::Adopt {
        flow,
        first_stun,
        reply: adopted,
    });
    assert!(accepted.await.unwrap());
    HeldWriter {
        route,
        retirement,
        adopted: reply,
        stale,
        queued,
        _peer: reader,
        _peer_writer: writer,
    }
}

async fn settle_writer(held: HeldWriter, original: &mut ShardCore, inbox: &mut Inbox) -> FlowRoute {
    assert!(!held.retirement.is_retired());
    assert!(
        held.stale.submit().is_none(),
        "cutoff must already exclude new writes"
    );
    held.adopted.send(true).unwrap();
    let closed = inbox.receiver.recv().await.unwrap();
    assert!(matches!(&closed, TcpIngress::Closed { route, completions }
    if *route == held.route && completions.as_slice() == [tcp::WriteCompletion {
        ticket: held.queued,
        outcome: tcp::WriteOutcome::Cancelled,
    }]));
    assert!(held.retirement.is_retired());
    original.on_tcp_ingress(closed);
    held.route
}

// Service both residences to idle without withholding controller or shard work.
fn drive(actor: &mut ControllerActor<'_>, cores: &mut [ShardCore; 2]) -> usize {
    let mut commands = 0;
    for _ in 0..8 {
        actor.advance_materializations();
        let mut progress = false;
        while let Some((shard, command)) = actor.command_backlog.pop_front() {
            cores[shard.index()].on_command(command);
            progress = true;
            commands += 1;
        }
        for (index, core) in cores.iter_mut().enumerate() {
            progress |= core.apply_updates(usize::MAX) != 0;
            while let Some(event) = core.pop_shard_event() {
                actor.handle_shard_event((ShardId::new(index), event));
                progress = true;
            }
        }
        // Completing a parked writer fence can release a receipt without applying a new generation.
        actor.advance_materializations();
        if !progress && actor.command_backlog.is_empty() {
            return commands;
        }
    }
    panic!("RTC replacement did not reach an idle turn");
}

#[test]
fn cross_residence_rejoin_waits_for_last_original_writer_and_shutdown_drains_successor() {
    pulsebeam_runtime::testing::run_local(
        pulsebeam_runtime::testing::test_host_ip("192.168.250.101"),
        async {
            let mut actor_fabric = fixture_fabric(2);
            let mut actor = actor_with_shards(&mut actor_fabric, 2);
            actor.set_max_connections(NonZeroUsize::new(2));
            let aliases = crate::ice_aliases::IceAliases::new();
            actor.set_ice_aliases(aliases.clone());
            let mut cores = std::array::from_fn(|index| {
                let shard = ShardId::new(index);
                let (writer, updates) = new_shard_update(shard);
                actor.peer.updates[index] = writer;
                ShardCore::new(
                    shard,
                    4,
                    2,
                    crate::clock::WallAnchor::new(UNIX_EPOCH, Instant::now()),
                    updates,
                )
            });
            let room = ProjectRoomKey::fixture(RoomId::new("cross-residence").unwrap());
            let participant = crate::entity::fixture_participant_id();
            let original = connection_id(1);
            let successor = connection_id(2);
            let (address, old_alias, mut installed) =
                start(&mut actor, room, participant, ShardId::new(0), original);
            drive(&mut actor, &mut cores);
            assert!(installed.try_recv().unwrap().is_ok());
            assert_eq!(cores[0].participant_count(), 1);
            assert_eq!(
                aliases
                    .lookup(old_alias.token(), old_alias.epoch())
                    .unwrap()
                    .address,
                address
            );

            cores[0].set_ice_aliases(aliases.clone());
            let limits = ice_tcp::Limits::default();
            let port = actor
                .core
                .ice_ingress(crate::ice_aliases::Target {
                    address,
                    connection: original,
                })
                .unwrap();
            let inbox_capacity = limits.inbox_capacity;
            let mut inbox = Inbox::attach(inbox_capacity, vec![port]).await;
            let shutdown = pulsebeam_runtime::sync::CancellationToken::new();
            let tcp_shutdown = pulsebeam_runtime::sync::CancellationToken::new();
            let (service, listener) = ice_tcp::Service::start(
                "127.0.0.1:0".parse().unwrap(),
                vec![],
                ice_tcp::Routing {
                    cluster_id: 0,
                    node_id: 0,
                    aliases: aliases.clone(),
                },
                limits,
                1,
                None,
                shutdown.clone(),
                tcp_shutdown.clone(),
            )
            .await
            .unwrap();
            let first = hold_writer(&mut cores[0], address, &old_alias, listener, &mut inbox).await;
            let last = hold_writer(&mut cores[0], address, &old_alias, listener, &mut inbox).await;
            assert_ne!(first.route.id, last.route.id);

            actor.remove_incarnation(participant, original);
            let (next_address, alias, mut response) =
                start(&mut actor, room, participant, ShardId::new(1), successor);
            drive(&mut actor, &mut cores);
            assert_eq!(aliases.lookup(old_alias.token(), old_alias.epoch()), None);

            // Deliver a genuine controller-facing cutoff for a different transport of
            // the same participant while the original's writer obligations are live.
            let unrelated = ownership::Incarnation {
                participant,
                connection: connection_id(3),
                transport: actor
                    .core
                    .reserve_transport(ShardId::new(1), Instant::now()),
            };
            let (applied, confirmed) = oneshot::channel();
            let mut cutoffs = MaterializationCutoffs::new();
            cutoffs.push(applied);
            actor.cleanup_materialization(unrelated, ShardId::new(1), cutoffs, None);
            drive(&mut actor, &mut cores);
            confirmed.await.unwrap();

            let closed = settle_writer(first, &mut cores[0], &mut inbox).await;
            cores[0].on_tcp_ingress(TcpIngress::Closed {
                route: closed,
                completions: vec![],
            });
            drive(&mut actor, &mut cores);
            assert!(!last.retirement.is_retired());
            let before_last_close = (
                cores[1].participant_count(),
                aliases.lookup(alias.token(), alias.epoch()).is_some(),
                !response.is_empty(),
                actor.check_connection_capacity().is_ok(),
            );
            assert_eq!(
                before_last_close,
                (0, false, false, false),
                "(installed successors, advertised, replied, spare capacity) while the last original TCP writer was still live"
            );

            let closed = settle_writer(last, &mut cores[0], &mut inbox).await;
            assert_eq!(
                drive(&mut actor, &mut cores),
                1,
                "exactly one successor activation"
            );
            assert!(response.try_recv().unwrap().is_ok());
            assert!(actor.current_incarnation(participant, successor));
            assert_eq!(
                aliases
                    .lookup(alias.token(), alias.epoch())
                    .unwrap()
                    .address,
                next_address
            );
            assert_eq!(cores[0].participant_count(), 0);
            assert_eq!(cores[1].participant_count(), 1);
            assert!(actor.check_connection_capacity().is_ok());

            cores[0].on_tcp_ingress(TcpIngress::Closed {
                route: closed,
                completions: vec![],
            });
            assert_eq!(
                drive(&mut actor, &mut cores),
                0,
                "duplicate close reissued activation"
            );
            assert_eq!(cores[1].participant_count(), 1);
            actor.set_max_connections(NonZeroUsize::new(1));
            assert!(matches!(
                actor.check_connection_capacity(),
                Err(ControllerError::ConnectionCapacity)
            ));
            cores[1].set_ice_aliases(aliases.clone());
            let successor_port = actor
                .core
                .ice_ingress(crate::ice_aliases::Target {
                    address: next_address,
                    connection: successor,
                })
                .unwrap();
            let mut successor_inbox = Inbox::attach(inbox_capacity, vec![successor_port]).await;
            let held = hold_writer(
                &mut cores[1],
                next_address,
                &alias,
                listener,
                &mut successor_inbox,
            )
            .await;

            let capacity = NonZeroUsize::new(4).unwrap();
            let (commands, command_rx) = mailbox::bounded(capacity);
            let (events, mut event_rx) = mailbox::bounded(capacity);
            let (reply, mut response) = oneshot::channel();
            let probe = |reply| ControllerCommand::InspectMediaProtection {
                room,
                publication: successor
                    .fixture_publication(crate::entity::TrackKind::Data, "shutdown-probe"),
                reply,
            };
            commands.try_send(probe(reply)).unwrap();
            let mut controller = std::pin::pin!(FabricRuntime::run_edge(
                actor,
                command_rx,
                &mut event_rx,
                shutdown.clone(),
            ));
            shutdown.cancel();
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(controller.as_mut().poll(&mut cx).is_pending());
            assert!(matches!(
                response.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ));
            assert!(matches!(
                commands.try_send(probe(oneshot::channel().0)),
                Err(mailbox::TrySendError::Closed(_))
            ));
            assert_eq!(aliases.lookup(alias.token(), alias.epoch()), None);

            cores[1].apply_updates(usize::MAX);
            assert!(controller.as_mut().poll(&mut cx).is_pending());
            assert!(!tcp_shutdown.is_cancelled());
            settle_writer(held, &mut cores[1], &mut successor_inbox).await;
            cores[1].apply_updates(usize::MAX);
            pulsebeam_runtime::time::timeout(Duration::from_secs(1), controller)
                .await
                .unwrap();
            assert_eq!(cores[1].participant_count(), 0);
            assert!(
                events
                    .try_send((
                        ShardId::new(1),
                        ShardEvent::ParticipantClosed {
                            participant,
                            connection_id: successor,
                        }
                    ))
                    .is_ok(),
                "late worker events must not observe a closed mailbox after drain"
            );
            service.finish().await.unwrap();
        },
    );
}
