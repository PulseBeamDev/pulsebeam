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

fn ingress() -> Ingress {
    let cert = rcgen::generate_simple_self_signed(vec!["edge.example".into()]).unwrap();
    let tls = ServerTls::from_der([cert.cert.der()], &cert.signing_key.serialize_der()).unwrap();
    let port = crate::socket_ingress::SocketAddress::prepare(NonZeroUsize::MIN).unwrap();
    Ingress::new(&tls, port.key(), crate::quic_routes::QuicRoutes::new()).unwrap()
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
    let mut quic = QuicShard::new(ingress(), commands, None);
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
    let session = |serial, connection, transport, endpoint| {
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
        Session {
            serial,
            response: None,
            installed: Some(Box::new(installed)),
            admitted: true,
            denying: false,
            data_runnable: false,
        }
    };

    // Start at the admitted local state. The socket-level admission and
    // reconnect are exercised by the mixed native owner witness.
    assert!(core.register_quic_owner(old_connection, old_transport, old_serial, grant));
    let mut old = session(old_serial, old_connection, old_transport, old_handoff);
    quic.links.insert(
        old_handle,
        owner::Link::attached_for_test(InstallIdentity {
            connection: old_connection,
            participant,
            transport: old_transport,
        }),
    );
    quic.connections.insert(old_connection, old_handle);
    assert!(old_control.wake_endpoint());
    assert!(
        core.current_quic_grant(old_connection, old_transport, old_serial)
            .is_some()
    );
    old_control.stop_execution();
    core.retire_quic_owner(old_connection, old_transport, old_serial);
    assert!(core.register_quic_owner(live_connection, live_transport, live_serial, grant));
    let mut live = session(live_serial, live_connection, live_transport, live_handoff);
    quic.links.insert(
        live_handle,
        owner::Link::attached_for_test(InstallIdentity {
            connection: live_connection,
            participant,
            transport: live_transport,
        }),
    );
    quic.connections.insert(live_connection, live_handle);
    assert!(live_control.wake_endpoint());

    // A delayed close for the old QUIC handle runs after its route slot has
    // been used again. It emits the old identity and must leave the new owner.
    let mut events = VecDeque::new();
    quic.closed(old_handle, old.installed.take(), &mut events, &mut core);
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
    fn renewal_result(session: &Session) -> Option<&RenewResult> {
        session
            .installed
            .as_ref()
            .unwrap()
            .renewal
            .as_ref()
            .unwrap()
            .result
            .as_ref()
    }
    assert_eq!(renewal_result(&live), None);
    assert!(!live.installed.as_ref().unwrap().handoff.execution_stopped());

    assert!(quic.native_ready(live_connection));
    for control in quic.links.get_mut(&live_handle).unwrap().controls.drain(..) {
        live.control(control);
    }
    assert!(live_control.wake_endpoint());
    let old_authority = OutputAuthority {
        revision: 1,
        resource: OutputResource::Connection,
    };
    assert!(live.authorizes(old_authority, now, core.quic_execution()));
    core.update_quic_grant(live_connection, 2, Some(300));
    assert!(!live.authorizes(old_authority, now, core.quic_execution()));
    let fresh_authority = OutputAuthority {
        revision: 2,
        ..old_authority
    };
    assert!(live.authorizes(fresh_authority, now, core.quic_execution()));
    assert!(!old.authorizes(old_authority, now, core.quic_execution()));
    assert!(quic.authorization_result(live_connection, 2, Some(300)));
    for control in quic.links.get_mut(&live_handle).unwrap().controls.drain(..) {
        live.control(control);
    }
    assert_eq!(
        renewal_result(&live),
        Some(&RenewResult {
            request: NonZeroU64::MIN,
            accepted: Some(Lease {
                revision: NonZeroU64::new(2).unwrap(),
                expires_unix_seconds: NonZeroU64::new(300).unwrap(),
            }),
        })
    );
}
