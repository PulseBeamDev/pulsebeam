use std::{num::NonZeroUsize, time::SystemTime};

use pulsebeam_core::{auth::AuthorizationExpiry, identity::RoomId};

use super::*;
use crate::{
    clock::WallAnchor,
    control::native::handoff,
    entity::ProjectRoomKey,
    fabric_node::fabric_owner::revision::revision_channel,
    fabric_node::{core::RoutingFixture, participants::QuicGrant},
    route::RoutePartition,
    route::TransportRoute,
};

fn lifecycle() -> (
    bootstrap::lifetimes::Associations,
    bootstrap::NativeLifecycle,
) {
    let (associations, retired) = bootstrap::lifetimes::Associations::new();
    (
        associations,
        bootstrap::NativeLifecycle {
            starts: mailbox::bounded(NonZeroUsize::MIN).1,
            retired,
        },
    )
}

#[test]
fn cutoff_waits_for_the_revoked_offer_not_other_live_offers() {
    let shard = RoutePartition::new(0);
    let now = Instant::now();
    let (_writer, updates) = revision_channel(shard);
    let mut core = RoutingFixture::new(
        shard,
        8,
        1,
        WallAnchor::new(SystemTime::UNIX_EPOCH, now),
        updates,
    );
    let (_work, requests) = mailbox::bounded(NonZeroUsize::MIN);
    let (_associations, lifecycle) = lifecycle();
    let mut quic = NativeProjection::new(lifecycle, requests);
    let (wake, _ready) = mailbox::bounded(NonZeroUsize::MIN);
    let mut offer = |id| {
        let handle = NonZeroU64::new(u64::from(id)).unwrap();
        let connection = ConnectionId::from_bytes([id; 16]);
        let participant = ParticipantId::new("owner").unwrap();
        let transport = NodeTransportAddress::new(TransportRoute::new(shard, u32::from(id)), 1);
        let scope = ProjectRoomKey::fixture(RoomId::new("stage").unwrap()).into();
        let (control, endpoint) = handoff::pair(connection, wake.clone());
        assert!(core.register_quic_owner(
            connection,
            transport,
            handle,
            QuicGrant {
                revision: 1,
                expiry: AuthorizationExpiry::from_unix_seconds(u64::MAX),
            }
        ));
        let mut link = Link::attached_for_test(InstallIdentity {
            connection,
            participant,
            transport,
        });
        let installed = Installed::new(
            connection,
            participant,
            transport,
            scope,
            Box::new(endpoint),
        );
        let tag = OutputAuthority {
            revision: 1,
            resource: OutputResource::Connection,
        };
        let grant = installed
            .bind_output(handle, tag, now, core.quic_execution())
            .unwrap();
        link.installed = Some(Box::new(installed));
        let permit = link.output.offer().unwrap();
        quic.links.insert(handle, link);
        quic.protected
            .insert(handle, OutputGrants::new(vec![(tag, grant)]));
        (control, permit, handle)
    };
    let (owner, previous, handle) = offer(1_u8);
    let (_live_owner, unrelated, _) = offer(2);
    assert!(quic.fence_output(core.quic_execution()).is_none());

    owner.stop_execution();
    let mut receipt = quic.fence_output(core.quic_execution()).unwrap();
    assert!(!previous.is_current());
    assert!(unrelated.is_current());
    quic.fenced(handle, Some(previous.attempt()));
    assert!(receipt.try_recv().is_err());

    let current = quic.links[&handle].output.offer().unwrap();
    quic.fenced(handle, Some(current.attempt()));
    assert_eq!(receipt.try_recv().unwrap(), ());
    assert!(unrelated.is_current());
}

#[test]
fn retiring_association_waits_for_owner_and_unprotected_udp_disposition() {
    use pulsebeam_runtime::testing::{run_local, test_host_ip};

    run_local(
        test_host_ip("192.168.250.14"),
        check_exact_quic_retirement(),
    );
}

async fn check_exact_quic_retirement() {
    use pulsebeam_runtime::{
        net::{ListenerReceive, TxPath, UdpWindow},
        rt::{
            DataExecutor, ExecutionConfig, ManagedService, RunnableIo, RunnableService, UdpIngress,
            UdpPump,
        },
        sync::CancellationToken,
    };
    use std::{
        task::{Context, Poll},
        time::Duration,
    };

    struct IgnoreIngress;
    impl UdpIngress for IgnoreIngress {
        fn receive(&mut self, _: ListenerReceive<'_>) {}
    }

    struct EndedOwner;
    impl RunnableService for EndedOwner {
        fn poll_runnable(
            &mut self,
            _: &mut RunnableIo,
            _: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    let mut executor = DataExecutor::new(
        ExecutionConfig::on_current_runtime(NonZeroUsize::MIN, NonZeroUsize::MIN),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let socket = pulsebeam_udp::bind(pulsebeam_udp::BindOptions::new(
        "127.0.0.1:0".parse().unwrap(),
    ))
    .await
    .unwrap();
    let source = socket.local_addr();
    let (publish_port, port) = oneshot::channel();
    executor
        .spawn_on(0, 0, move |startup| {
            let (pump, _, port, writer) =
                UdpPump::attach_with_writer(startup, socket.activate()?, IgnoreIngress)?;
            let _ = publish_port.send((port, writer));
            Ok(ManagedService::new(pump))
        })
        .await
        .unwrap();
    let (port, _writer) = port.await.unwrap();
    let mut batch = Box::new(crate::participant::batcher::GsoSendBatch::with_reserved_bytes(64));
    let deadline = Instant::now() + Duration::from_secs(1);
    assert!(batch.stage_image(
        TxPath::from_tuple(source, "127.0.0.1:5000".parse().unwrap()),
        &[0; 64],
        UdpWindow {
            send_at: None,
            deadline: Some(deadline),
        },
    ));
    let (held, mut udp_receipt) = port
        .prepare_scoped(batch, Some(deadline), |permit| permit.is_none())
        .ok()
        .unwrap();
    let observer = udp_receipt.observer();

    let shard = RoutePartition::new(0);
    let (mut writer, updates) = revision_channel(shard);
    let mut core = RoutingFixture::new(
        shard,
        8,
        1,
        WallAnchor::new(SystemTime::UNIX_EPOCH, Instant::now()),
        updates,
    );
    let (work, requests) = mailbox::bounded(NonZeroUsize::MIN);
    let (mut associations, lifecycle) = lifecycle();
    let mut quic = NativeProjection::new(lifecycle, requests);
    let connection = ConnectionId::new();
    let transport = NodeTransportAddress::new(TransportRoute::new(shard, 0), 1);
    let handle = NonZeroU64::MIN;
    let link = Link::attached_for_test(InstallIdentity {
        connection,
        participant: ParticipantId::new("owner").unwrap(),
        transport,
    });
    assert!(
        link.output
            .offer()
            .unwrap()
            .activate_fixture(observer.clone())
    );
    quic.links.insert(handle, link);
    quic.connections.insert(connection, handle);
    assert!(quic.protected.is_empty());
    let grant = QuicGrant {
        revision: 1,
        expiry: AuthorizationExpiry::from_unix_seconds(u64::MAX),
    };
    assert!(core.register_quic_owner(connection, transport, handle, grant));
    let successor = ConnectionId::new();
    let next_transport = NodeTransportAddress::new(transport.route, 2);

    let target = crate::route::TransportCutoffTarget {
        connection,
        transport,
    };
    writer.stage_participant_retirement(1, target);
    let mut cutoff = writer.stage_transport_cutoff(1, target);
    assert_eq!(writer.publish(), Some(1));
    let apply = |core: &mut RoutingFixture, quic: &mut NativeProjection| {
        core.apply_updates_with_retirement(1, None, |update, execution| match update {
            crate::fabric_node::updates::QuicUpdate::Retire(connection, transport) => {
                quic.retire(connection, transport)
            }
            crate::fabric_node::updates::QuicUpdate::FenceOutput => quic.fence_output(execution),
        })
    };
    assert_eq!(apply(&mut core, &mut quic), 1);
    assert!(observer.cutoff_requested());
    assert!(core.quic_owner_handle(transport).is_none());
    assert!(!core.register_quic_owner(successor, next_transport, handle, grant));
    assert_eq!(cutoff.try_recv(), Err(oneshot::error::TryRecvError::Empty));

    let queued = work.try_send(owner::FabricRequest::Application(owner::FabricWork {
        handle,
        response: None,
        datagrams: Default::default(),
        datagram_work: false,
        input: None,
        progress: Default::default(),
        status: owner::TransportStatus {
            application_ready: true,
            datagram_writable: true,
            admitted: true,
            closing: false,
            closed: false,
            authorities: Vec::new(),
            applied: None,
        },
    }));
    assert!(queued.is_ok());
    quic.poll(Instant::now(), &mut core).unwrap();
    assert!(quic.links.contains_key(&handle));
    assert_eq!(apply(&mut core, &mut quic), 0);
    assert_eq!(cutoff.try_recv(), Err(oneshot::error::TryRecvError::Empty));

    let owner = executor
        .runnable_registrar()
        .try_register_on(0, EndedOwner)
        .unwrap();
    associations.track(
        handle,
        owner.into_join(),
        quic.links[&handle].output.clone(),
    );
    pulsebeam_runtime::time::timeout(
        Duration::from_secs(1),
        std::future::poll_fn(|cx| {
            associations.poll(cx).unwrap();
            if associations.awaiting_output(handle) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }),
    )
    .await
    .unwrap();
    quic.poll(Instant::now(), &mut core).unwrap();
    assert_eq!(apply(&mut core, &mut quic), 0);
    assert_eq!(cutoff.try_recv(), Err(oneshot::error::TryRecvError::Empty));

    drop(held);
    assert!(observer.is_settled());
    let drain = udp_receipt.try_receive().unwrap();
    assert!(matches!(&drain.submission.completions[..], [completion]
        if completion.ticket.is_none()
            && completion.permit.is_none()
            && completion.outcome == pulsebeam_runtime::net::UdpOutcome::Cutoff));
    std::future::poll_fn(|cx| Poll::Ready(associations.poll(cx)))
        .await
        .unwrap();
    quic.poll(Instant::now(), &mut core).unwrap();
    assert_eq!(apply(&mut core, &mut quic), 0);
    assert_eq!(cutoff.try_recv(), Ok(target));
    assert!(
        core.pop_shard_event().is_none(),
        "requested retirement must not emit an unsolicited close"
    );
    assert!(core.register_quic_owner(successor, next_transport, handle, grant));
    executor.finish().await.unwrap();
}

#[test]
fn delayed_local_callbacks_leave_the_replacement_quic_session_live() {
    let shard = RoutePartition::new(0);
    let now = Instant::now();
    let (_writer, updates) = revision_channel(shard);
    let mut core = RoutingFixture::new(
        shard,
        8,
        1,
        WallAnchor::new(SystemTime::UNIX_EPOCH, now),
        updates,
    );
    let (work, requests) = mailbox::bounded(NonZeroUsize::MIN);
    let (_associations, lifecycle) = lifecycle();
    let mut quic = NativeProjection::new(lifecycle, requests);
    let (ready, _ready_rx) = mailbox::bounded(NonZeroUsize::MIN);
    let participant = ParticipantId::new("owner").unwrap();
    let scope = ProjectRoomKey::fixture(RoomId::new("stage").unwrap()).into();
    let route = TransportRoute::new(shard, 0);
    let old_transport = NodeTransportAddress::new(route, 1);
    let live_transport = NodeTransportAddress::new(route, 2);
    let old_serial = NonZeroU64::MIN;
    let live_serial = NonZeroU64::new(2).unwrap();
    let old_connection = ConnectionId::from_bytes([1; 16]);
    let live_connection = ConnectionId::from_bytes([2; 16]);
    let old_handle = NonZeroU64::MIN;
    let live_handle = NonZeroU64::new(2).unwrap();
    let grant = QuicGrant {
        expiry: AuthorizationExpiry::from_unix_seconds(100),
        revision: 1,
    };
    let (mut old_control, mut old_handoff) = handoff::pair(old_connection, ready.clone());
    assert!(old_control.reserve_result());
    assert!(old_control.reserve_result());
    let mut old_wake = old_handoff.take_wakeup().unwrap();
    let installation = |connection, transport, endpoint| {
        let mut installed = Installed::new(
            connection,
            participant,
            transport,
            scope,
            Box::new(endpoint),
        );
        installed.renewal = Some(Renewal {
            request: NonZeroU64::MIN,
            result: None,
            staged: false,
        });
        Box::new(installed)
    };

    // Start with an admitted predecessor, then apply the successor's request
    // through the Fabric work lane.
    assert!(core.register_quic_owner(old_connection, old_transport, old_serial, grant));
    let mut old_link = Link::attached_for_test(InstallIdentity {
        connection: old_connection,
        participant,
        transport: old_transport,
    });
    old_link.installed = Some(installation(old_connection, old_transport, old_handoff));
    quic.links.insert(old_handle, old_link);
    quic.connections.insert(old_connection, old_handle);
    assert!(old_control.wake_endpoint());
    assert!(
        core.current_quic_grant(old_connection, old_transport, old_serial)
            .is_some()
    );
    old_control.stop_execution();
    core.retire_quic_owner(old_connection, old_transport, old_serial);
    let bootstrap = crate::quic_routes::BootstrapId::new(live_serial);
    let redeeming_link = || {
        let (activation, resident) = mailbox::bounded(NonZeroUsize::MIN);
        let redeeming = owner::Redemption::default();
        redeeming.store(true, std::sync::atomic::Ordering::Release);
        let channels = owner::Channels {
            ready: mailbox::bounded(NonZeroUsize::MIN).0,
            completion: mailbox::bounded(NonZeroUsize::MIN).0,
            binding: crate::quic_routes::AssociationBinding::new(live_serial, bootstrap).unwrap(),
            frontier: crate::native_quic::output::OutputFrontier::default(),
            redeeming,
            activation,
        };
        (
            Link::from_channels(channels, bootstrap::Admission::fixture()),
            resident,
        )
    };
    let install = |quic: &mut NativeProjection, core: &mut RoutingFixture, offered_bootstrap| {
        let (control, endpoint) = handoff::pair(live_connection, ready.clone());
        let (ack, mut receipt) = oneshot::channel();
        assert!(
            work.try_send(owner::FabricRequest::Install(Box::new(owner::Install {
                association: live_serial,
                bootstrap: offered_bootstrap,
                connection: live_connection,
                participant,
                transport: live_transport,
                handoff: Box::new(endpoint),
                grant,
                scope,
                ack,
            })))
            .is_ok()
        );
        assert!(receipt.try_recv().is_err());
        quic.poll(now, core).unwrap();
        (receipt.try_recv().unwrap(), control)
    };
    let (link, departed) = redeeming_link();
    quic.links.insert(live_handle, link);
    drop(departed);
    assert!(!install(&mut quic, &mut core, bootstrap).0);
    assert!(
        core.current_quic_grant(live_connection, live_transport, live_serial)
            .is_none()
    );
    let (link, mut resident) = redeeming_link();
    quic.links.insert(live_handle, link);
    assert!(
        !install(
            &mut quic,
            &mut core,
            crate::quic_routes::BootstrapId::new(old_serial)
        )
        .0
    );
    assert!(resident.try_recv().is_err());
    let (accepted, mut live_control) = install(&mut quic, &mut core, bootstrap);
    assert!(accepted);
    let Ok(owner::AdmissionStep::Activate(mut live_wake)) = resident.try_recv() else {
        panic!("accepted install did not activate the exact resident");
    };
    quic.links
        .get_mut(&live_handle)
        .unwrap()
        .installed
        .as_mut()
        .unwrap()
        .renewal = Some(Renewal {
        request: NonZeroU64::MIN,
        result: None,
        staged: false,
    });
    assert!(live_control.wake_endpoint());

    // A delayed close for the old QUIC handle runs after its route slot has
    // been used again. It emits the old identity and must leave the new owner.
    quic.closed(old_handle, &mut core);
    assert!(
        matches!(core.pop_shard_event(), Some(RoutingFact::ParticipantClosed {
        participant: closed, connection_id
    }) if closed == participant && connection_id == old_connection)
    );
    assert!(core.pop_shard_event().is_none());
    assert!(
        core.current_quic_grant(old_connection, old_transport, old_serial)
            .is_none()
    );
    assert!(
        core.current_quic_grant(live_connection, live_transport, old_serial)
            .is_none()
    );
    assert_eq!(
        core.current_quic_grant(live_connection, live_transport, live_serial)
            .unwrap()
            .0
            .revision,
        1
    );

    assert_eq!(old_wake.try_recv(), Ok(()));
    assert!(old_control.wake_endpoint());
    old_control.complete_result(TransportResult::Authorization {
        request: Some(NonZeroU64::MIN),
        revision: 2,
        expiry: Some(200),
    });
    old_control.complete_result(TransportResult::PublicationCutoff {
        reference: 1,
        success: false,
    });
    assert!(!old_control.reserve_result());
    assert!(quic.retire(old_connection, old_transport).is_none());
    assert!(
        !live_control.wake_endpoint(),
        "old readiness must not consume the live wake"
    );
    let live = quic.links[&live_handle].installed.as_ref().unwrap();
    assert_eq!(live.renewal.as_ref().unwrap().result, None);
    assert!(!live.handoff.execution_stopped());

    assert_eq!(live_wake.try_recv(), Ok(()));
    assert!(live_control.wake_endpoint());
    let old_authority = OutputAuthority {
        revision: 1,
        resource: OutputResource::Connection,
    };
    let live = quic.links[&live_handle].installed.as_ref().unwrap();
    assert!(live.authorizes_output(live_serial, old_authority, now, core.quic_execution()));
    let old_writer_authority = core
        .quic_execution()
        .quic_connection_authority(live_connection, live_transport, live_serial, 1)
        .unwrap()
        .clone();
    assert!(old_writer_authority.authorizes(1));
    assert!(quic.links[&old_handle].installed.is_none());
    assert_eq!(live_wake.try_recv(), Ok(()));
    assert!(live_control.reserve_result());
    live_control.complete_result(TransportResult::Authorization {
        request: NonZeroU64::new(2),
        revision: 2,
        expiry: Some(200),
    });
    assert_eq!(live_wake.try_recv(), Ok(()));
    let live = quic
        .links
        .get_mut(&live_handle)
        .unwrap()
        .installed
        .as_mut()
        .unwrap();
    live.apply_transport_results(live_serial, &mut core);
    assert!(live.renewal.as_ref().unwrap().result.is_none());
    assert!(live.stage_stream(live_serial, &mut core).unwrap().is_none());
    assert!(old_writer_authority.authorizes(1));

    assert!(live_control.reserve_result());
    live_control.complete_result(TransportResult::Authorization {
        request: Some(NonZeroU64::MIN),
        revision: 2,
        expiry: Some(300),
    });
    assert_eq!(live_wake.try_recv(), Ok(()));
    assert!(
        old_writer_authority.authorizes(1),
        "enqueue alone must not install a grant"
    );
    live.apply_transport_results(live_serial, &mut core);
    assert!(!old_writer_authority.authorizes(1));
    assert!(!live.authorizes_output(live_serial, old_authority, now, core.quic_execution()));
    let fresh_authority = OutputAuthority {
        revision: 2,
        ..old_authority
    };
    assert!(live.authorizes_output(live_serial, fresh_authority, now, core.quic_execution()));
    let (stream::Record::Renew(result), authority) =
        live.stage_stream(live_serial, &mut core).unwrap().unwrap()
    else {
        panic!("expected native renewal ACK");
    };
    assert!(authority == fresh_authority);
    assert_eq!(
        result,
        RenewResult {
            request: NonZeroU64::MIN,
            accepted: Some(Lease {
                revision: NonZeroU64::new(2).unwrap(),
                expires_unix_seconds: NonZeroU64::new(300).unwrap(),
            }),
        }
    );
}
