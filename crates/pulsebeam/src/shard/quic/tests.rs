use std::{num::NonZeroUsize, time::SystemTime};

use pulsebeam_agent_quic::transport::server_tls::ServerTls;
use pulsebeam_core::{auth::AuthorizationExpiry, identity::RoomId};

use super::*;
use crate::{
    clock::WallAnchor,
    control::native::handoff,
    entity::ProjectRoomKey,
    route::TransportRoute,
    shard::{core::ShardCore, participants::QuicGrant},
    shard_update::new_shard_update,
};

fn ingress() -> Bootstrap {
    let cert = rcgen::generate_simple_self_signed(vec!["edge.example".into()]).unwrap();
    let tls = ServerTls::from_der([cert.cert.der()], &cert.signing_key.serialize_der()).unwrap();
    let port = crate::socket_ingress::SocketAddress::prepare(NonZeroUsize::MIN).unwrap();
    Bootstrap::new(&tls, port.key(), crate::quic_routes::QuicRoutes::new()).unwrap()
}

#[test]
fn cutoff_requires_a_post_fence_application_receipt() {
    let shard = ShardId::new(0);
    let (commands, _rx) = mailbox::bounded(NonZeroUsize::MIN);
    let mut quic = QuicShard::new(shard, ingress(), commands, None);
    let link = Link::attached_for_test(InstallIdentity {
        connection: ConnectionId::from_bytes([1; 16]),
        participant: ParticipantId::new("owner").unwrap(),
        transport: NodeTransportAddress::new(TransportRoute::new(shard, 0), 1),
    });
    let handle = NonZeroU64::MIN;
    let previous = link.output.offer().unwrap();
    quic.links.insert(handle, link);
    quic.protected.insert(handle);

    let mut receipt = quic.fence_output().unwrap();
    assert!(!previous.is_current());
    quic.fenced(handle, Some(previous.attempt()));
    assert!(receipt.try_recv().is_err());

    let current = quic.links[&handle].output.offer().unwrap();
    quic.fenced(handle, Some(current.attempt()));
    assert_eq!(receipt.try_recv().unwrap(), ());
}

#[test]
fn delayed_local_callbacks_leave_the_replacement_quic_session_live() {
    let shard = ShardId::new(0);
    let now = Instant::now();
    let (_writer, updates) = new_shard_update(shard);
    let mut core = ShardCore::new(
        shard,
        8,
        1,
        WallAnchor::new(SystemTime::UNIX_EPOCH, now),
        updates,
    );
    let (commands, _rx) = mailbox::bounded(NonZeroUsize::MIN);
    let mut quic = QuicShard::new(shard, ingress(), commands, None);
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
    let (old_control, old_handoff) = handoff::pair(old_connection, ready.clone());
    let (live_control, live_handoff) = handoff::pair(live_connection, ready);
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

    // Start at the admitted local state. The socket-level admission and
    // reconnect are exercised by the mixed native owner witness.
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
    assert!(core.register_quic_owner(live_connection, live_transport, live_serial, grant));
    let mut live_link = Link::attached_for_test(InstallIdentity {
        connection: live_connection,
        participant,
        transport: live_transport,
    });
    live_link.installed = Some(installation(live_connection, live_transport, live_handoff));
    quic.links.insert(live_handle, live_link);
    quic.connections.insert(live_connection, live_handle);
    assert!(live_control.wake_endpoint());

    // A delayed close for the old QUIC handle runs after its route slot has
    // been used again. It emits the old identity and must leave the new owner.
    let mut events = VecDeque::new();
    quic.closed(old_handle, &mut events, &mut core);
    assert!(
        matches!(events.pop_front(), Some(ShardEvent::ParticipantClosed {
        participant: closed, connection_id
    }) if closed == participant && connection_id == old_connection)
    );
    assert!(events.is_empty());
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

    assert!(!quic.native_ready(old_connection));
    assert!(!quic.authorization_result(old_connection, 2, Some(200)));
    assert!(!quic.publication_cutoff_result(old_connection, 1, true));
    quic.retire(old_connection, old_transport);
    assert!(
        !live_control.wake_endpoint(),
        "old readiness must not consume the live wake"
    );
    let live = quic.links[&live_handle].installed.as_ref().unwrap();
    assert_eq!(live.renewal.as_ref().unwrap().result, None);
    assert!(!live.handoff.execution_stopped());

    assert!(quic.native_ready(live_connection));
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
    core.update_quic_grant(live_connection, 2, Some(300));
    assert!(!old_writer_authority.authorizes(1));
    assert!(!live.authorizes_output(live_serial, old_authority, now, core.quic_execution()));
    let fresh_authority = OutputAuthority {
        revision: 2,
        ..old_authority
    };
    assert!(live.authorizes_output(live_serial, fresh_authority, now, core.quic_execution()));
    assert!(quic.links[&old_handle].installed.is_none());
    assert!(quic.authorization_result(live_connection, 2, Some(300)));
    assert_eq!(
        quic.links[&live_handle]
            .installed
            .as_ref()
            .unwrap()
            .renewal
            .as_ref()
            .unwrap()
            .result
            .as_ref(),
        Some(&RenewResult {
            request: NonZeroU64::MIN,
            accepted: Some(Lease {
                revision: NonZeroU64::new(2).unwrap(),
                expires_unix_seconds: NonZeroU64::new(300).unwrap(),
            }),
        })
    );
}
