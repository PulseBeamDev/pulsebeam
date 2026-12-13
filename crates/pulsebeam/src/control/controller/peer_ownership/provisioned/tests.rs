#![cfg(all(target_os = "linux", not(feature = "sim")))]

use std::{net::SocketAddr, num::NonZeroUsize, path::Path};

use chitchat::transport::{Socket, UdpSocket};
use pulsebeam_core::{
    auth::ApiSigningKey,
    fabric::{self, FabricPacket, Header, Profile},
};
use pulsebeam_link::{LinkControl, LinkError};
use pulsebeam_proto::data_record::{Header as DataHeader, Record};
use pulsebeam_runtime::{net::tcp, sync::CancellationToken, task, time};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};

use crate::{
    cluster::{self, RegionTree, RegionalControlConfig, regional::Adjacency},
    control::{
        core::RoomPartitionPlacement,
        link::{Links, LiveReceiveSpec, RouteScope, wan::WanLiveReceiveSpec},
    },
    entity::{ConnectionId, ProjectId, RoomId, TrackKind},
    id::ShardId,
    link::wan_host,
    route::{NodeRouteAddress, RouteId, fabric::local::Emission},
    shard::{ShardContext, metrics::ShardMetrics, worker::ShardFrame},
    shard_update::TrackRouteAction,
};

use super::*;

const REGION: &str = "regional-lanes";
const EPOCH: [u8; 16] = [9; 16];
const HOSTNAMES: [&str; 2] = ["regional-edge.test", "regional-router.test"];
const ROLES: [Role; 2] = [Role::Edge, Role::Router];

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn regional_control_is_ready_before_pinned_wan_media_delivery() {
    time::timeout(Duration::from_secs(5), prove_regional_lanes())
        .await
        .expect("regional control and pinned WAN delivery deadline");
}

async fn prove_regional_lanes() {
    let origin = Instant::now();
    let root = tempfile::tempdir().unwrap();
    let dirs = [root.path().join("edge"), root.path().join("router")];
    issue_control_identities(root.path(), [&dirs[0], &dirs[1]]);

    let loopback: SocketAddr = "[::1]:0".parse().unwrap();
    let mut options = dirs.map(|data_dir| cluster::Options {
        cluster_id: REGION.into(),
        topology: cluster::Topology::SingleNode,
        listen: loopback,
        advertise: loopback,
        seeds: vec![],
        data_dir,
        ownership_peers: vec![],
        enrolled_peers: vec![],
        region_tree: None,
        protected_base_stream_bps: None,
    });
    let gossip = [
        UdpSocket::open(loopback).await.unwrap(),
        UdpSocket::open(loopback).await.unwrap(),
    ];
    let mut nodes = Vec::new();
    for (options, gossip) in options.iter_mut().zip(gossip) {
        options.listen = gossip.local_addr().unwrap();
        options.advertise = options.listen;
        drop(gossip);
        let service = cluster::Service::start(options.clone()).await.unwrap();
        nodes.push(service.incarnation().node_id);
        service.finish().await.unwrap();
    }
    let keys = [17, 18].map(|seed| ApiSigningKey::from_seed([seed; 32]));
    let generation = NonZeroU64::new(2).unwrap();
    let members: Vec<_> = (0..2)
        .map(|i| serde_json::json!({"node": nodes[i], "generation": generation, "role": ROLES[i], "boot_key": keys[i].public_key()}))
        .collect();
    let tree: RegionTree = serde_json::from_value(serde_json::json!({
        "regions": [{"name": REGION, "members": members}], "borders": []
    }))
    .unwrap();

    let (edge_media, edge_port) = wan_host::Service::bind(loopback, origin, None)
        .await
        .unwrap();
    let (router_media, router_port) = wan_host::Service::bind(loopback, origin, None)
        .await
        .unwrap();
    let media_addr = [edge_media.local_addr(), router_media.local_addr()];
    let edge_reservation = tcp::bind(loopback).await.unwrap();
    let router_reservation = tcp::bind(loopback).await.unwrap();
    let control_addr = [
        edge_reservation.local_addr().unwrap(),
        router_reservation.local_addr().unwrap(),
    ];
    let stop = CancellationToken::new();
    let (port, mut mailbox, router_links) = {
        let mut control = link_control(origin);
        let (port, mailbox) = control.create_port().unwrap();
        (port, mailbox, control)
    };
    let mut actors = [actor(), actor()];
    let [edge, router] = &mut actors;
    edge.set_links(link_control(origin), vec![], vec![], origin);
    router.set_links(router_links, vec![port], vec![], origin);
    let mut services = Vec::new();
    let mut admissions = Vec::new();
    let mut control_tasks = Vec::new();
    let mut media_pins = Vec::new();
    let mut adjacencies = Vec::new();
    for (i, (actor, wan)) in actors.iter_mut().zip([edge_port, router_port]).enumerate() {
        let other = 1 - i;
        let dir = &options[i].data_dir;
        let config = RegionalControlConfig {
            region: REGION.into(),
            role: ROLES[i],
            peer_role: ROLES[other],
            link_cost: NonZeroU16::MIN,
            listen: control_addr[i],
            endpoint: control_addr[other],
            peer_name: HOSTNAMES[other].into(),
            certificate_pem: dir.join("control.pem"),
            private_key_pem: dir.join("control-key.pem"),
            peer_ca_pem: root.path().join("ca.pem"),
            peer_certificate_der: options[other].data_dir.join("control.der"),
        };
        let mut spec = EnrolledPeer {
            local: (nodes[i], generation),
            remote: (nodes[other], generation),
            listen: media_addr[i],
            transport: media_addr[other],
            regional_control: Some(config.clone()),
            relay_from: None,
            protected_egress_bps: None,
            authority_epoch: EPOCH,
            receipt_key: keys[i].clone(),
            peer_receipt_key: keys[other].public_key(),
        };
        let options = &mut options[i];
        options.topology = cluster::Topology::MultiNode;
        options.enrolled_peers.push(spec.clone());
        options.region_tree = Some(tree.clone());
        options.clone().enroll_regional_boots().await.unwrap();
        let mut service = cluster::Service::start(options.clone()).await.unwrap();
        let boot = service.boot.take().unwrap();
        assert_eq!(boot.member.generation, generation);
        let pin = boot.media.fingerprint();
        media_pins.push(pin);
        let credentials =
            MediaCredentials::new(spec.transport, boot.media.clone(), nodes[i], nodes[other]);
        spec.local.1 = boot.member.generation;
        actor
            .add_enrolled_ownership_peer(
                spec,
                wan,
                credentials,
                (ROLES[i], ROLES[other]),
                mesh::LinkCost::Fixed(config.link_cost),
            )
            .unwrap();
        assert!(matches!(
            actor.provisioned_peers[0]
                .transport
                .open(actor.links.as_mut().unwrap(), nodes[other]),
            Err(LinkError::Closed)
        ));
        let (candidate, candidates) = mpsc::channel(1);
        let (admitted, admission) = mpsc::channel(1);
        adjacencies.push((config, boot.member, nodes[other], pin, candidate));
        control_tasks.push(task::spawn(boot.admit_sessions(
            candidates,
            admitted,
            None,
            stop.child_token(),
        )));
        admissions.push(admission);
        services.push(service);
    }

    drop((edge_reservation, router_reservation));
    // Open the listener before starting either control driver.
    let mut drivers = Vec::new();
    for (config, member, remote, pin, candidate) in adjacencies {
        let adjacency = Adjacency::open_boot(config, member, remote, EPOCH, pin, &tree)
            .await
            .unwrap();
        drivers.push((adjacency, candidate));
    }
    for (adjacency, candidate) in drivers {
        control_tasks.push(task::spawn(adjacency.run_boot(
            origin,
            candidate,
            stop.child_token(),
        )));
    }

    for (i, (actor, admissions)) in actors.iter_mut().zip(&mut admissions).enumerate() {
        let admitted = admissions.recv().await.expect("durably admitted mTLS boot");
        actor
            .admit_ownership_boot(admitted, Instant::now())
            .unwrap();
        let Transport::Regional { media, .. } = &actor.provisioned_peers[0].transport else {
            panic!("expected enrolled regional transport");
        };
        let peer = media.peer.as_ref().unwrap();
        assert_eq!(peer.expected_peer, media_pins[1 - i]);
        assert_eq!(peer.credential.fingerprint(), media_pins[i]);
    }
    assert_ne!(media_pins[0], media_pins[1]);
    let room = ProjectRoomKey {
        project: ProjectId::new(),
        room: RoomId::new(REGION).unwrap(),
    };
    let [edge, router] = &mut actors;
    prove_control_round_trip(lane(edge), lane(router), room).await;

    let (sender, edge_control) = open_media(edge);
    let (receiver, router_control) = open_media(router);
    let edge_task = task::spawn(edge_media.run(stop.child_token()));
    let router_task = task::spawn(router_media.run(stop.child_token()));
    let (packet, expected_ingress, window) = send_data(
        edge.links.as_mut().unwrap(),
        router.links.as_mut().unwrap(),
        [sender, receiver],
        room,
    )
    .await;
    assert!(
        time::timeout(Duration::from_secs(2), mailbox.readable())
            .await
            .expect("pinned WAN media did not reach the receiving shard")
    );
    let mut received = Vec::new();
    assert_eq!(mailbox.try_recv_batch(&mut received, 1), 1);
    assert!(matches!(
        received.pop().unwrap().packet,
        ShardFrame::FabricWanImage { ingress, image } if ingress.association == expected_ingress
            && image.window == window && image.position == window.start() && image.packet.same_content(&packet)
    ));

    assert!(edge_control.is_ready() && router_control.is_ready());
    stop.cancel();
    edge_task.await.unwrap().unwrap();
    router_task.await.unwrap().unwrap();
    for task in control_tasks {
        task.await.unwrap().unwrap();
    }
    for service in services {
        service.finish().await.unwrap();
    }
}

fn issue_control_identities(root: &Path, dirs: [&Path; 2]) {
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate().unwrap();
    std::fs::write(root.join("ca.pem"), ca.self_signed(&key).unwrap().pem()).unwrap();
    let issuer = Issuer::from_params(&ca, key);
    for (dir, hostname) in dirs.into_iter().zip(HOSTNAMES) {
        std::fs::create_dir(dir).unwrap();
        let mut params = CertificateParams::new(vec![hostname.into()]).unwrap();
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let key = KeyPair::generate().unwrap();
        let certificate = params.signed_by(&key, &issuer).unwrap();
        std::fs::write(dir.join("control.pem"), certificate.pem()).unwrap();
        std::fs::write(dir.join("control.der"), certificate.der()).unwrap();
        std::fs::write(dir.join("control-key.pem"), key.serialize_pem()).unwrap();
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "the production ShardContext owns a shared occupancy counter"
)]
fn actor() -> ControllerActor {
    let (command_tx, _commands) = pulsebeam_queue::bounded(NonZeroUsize::MIN);
    let (update, _updates) = crate::shard_update::new_shard_update(ShardId::new(0));
    ControllerActor::with_placement(
        pulsebeam_runtime::rand::seeded_rng(50),
        vec![ShardContext {
            command_tx,
            metrics: std::sync::Arc::new(ShardMetrics::new()),
        }],
        vec![],
        1,
        RoomPartitionPlacement::Balanced,
        vec![update],
    )
}

fn link_control(origin: Instant) -> LinkControl<ShardFrame> {
    LinkControl::new(move || {
        LinkTime::from_nanos(u64::try_from(origin.elapsed().as_nanos()).unwrap())
    })
    .unwrap()
}

fn lane(actor: &mut ControllerActor) -> &mut PeerControl {
    let Transport::Regional { port, .. } = &mut actor.provisioned_peers[0].transport else {
        panic!("expected regional control");
    };
    let ControlSessions::Enrolled {
        lane: Some(lane), ..
    } = &mut port.sessions
    else {
        panic!("expected ready, admitted control before opening the WAN data association");
    };
    assert!(lane.is_ready());
    lane
}

async fn prove_control_round_trip(
    edge: &mut PeerControl,
    router: &mut PeerControl,
    room: ProjectRoomKey,
) {
    let wanted = Declaration {
        project: room.project,
        room: room.room,
        kind: Kind::Queryable,
    };
    let mut requesting = Exchange::new(Role::Edge, Role::Router);
    let mut answering = Exchange::new(Role::Router, Role::Edge);
    let now = Instant::now();
    let live = LinkTime::from_nanos(u64::MAX);
    requesting.step(&[wanted].into(), |_| false, edge, live, now);
    assert!(answering.receive(&router.recv().await.unwrap(), now));
    answering.step(&Default::default(), |key| key == wanted, router, live, now);
    assert!(requesting.receive(&edge.recv().await.unwrap(), now));
    assert!(requesting.ready(wanted, now).unwrap().present);
}

fn open_media(actor: &mut ControllerActor) -> (NetworkId, PeerControl) {
    let peer = &mut actor.provisioned_peers[0];
    let links = actor.links.as_mut().unwrap();
    let (network, lane) = peer.transport.open(links, peer.remote.0).unwrap();
    assert!(lane.is_ready());
    assert!(links.is_wan_peer(network));
    (network, lane)
}

async fn send_data(
    sender: &mut Links,
    receiver: &mut Links,
    [sender_peer, receiver_peer]: [NetworkId; 2],
    room: ProjectRoomKey,
) -> (FabricPacket<Box<[u8]>>, NetworkId, fabric::wan::Window) {
    let now = Instant::now();
    let deadline = now + Duration::from_secs(5);
    let start = fabric::wan::Window::start_for(0x1_8000);
    let connection = ConnectionId::from_bytes([7; 16]);
    let publication = connection.fixture_publication(TrackKind::Data, "regional-data");
    let address = NodeRouteAddress::new(RouteId::new(ShardId::new(0), 1), 1);
    let publisher = PublisherAnchor {
        publication,
        connection,
        incarnation: NonZeroU64::MIN,
        emission: Emission::DATA,
    };
    let (commit, receipt) = oneshot::channel();
    receiver.install_after(
        address,
        TrackRouteAction::Forward {
            publication_id: publication,
        },
        Some(RouteScope {
            room,
            ingress: Some(receiver_peer),
        }),
        receipt,
    );
    commit.send(()).unwrap();
    let spec = || WanLiveReceiveSpec {
        live: LiveReceiveSpec {
            peer: receiver_peer,
            room,
            publication,
            incarnation: publisher.incarnation,
            sequence_anchor: 0,
            emission: publisher.emission,
            addresses: vec![address],
        },
        canonical_ingress: receiver_peer,
        start,
        forms: 0,
        offer_cut: None,
        lineage: None,
        regional: None,
        routed: false,
        protected: false,
        ordered: false,
        expires: deadline,
        timing: None,
    };
    // The socket owner rejects receive installs until its DTLS path has a lease.
    // Retry only after a rejected install is reaped, not while one is pending.
    let (window, ack) = time::timeout(Duration::from_secs(2), async {
        loop {
            let window = receiver
                .stage_wan_live_receive(Instant::now(), spec(), |child, _| {
                    let (install, receipt) = oneshot::channel();
                    install.send(Some(child)).unwrap();
                    receipt
                })
                .unwrap();
            loop {
                if let Some(ack) = receiver.wan_offers(receiver_peer).first() {
                    return (window, *ack);
                }
                if !receiver.wan_receive_pending_for_test(receiver_peer) {
                    break;
                }
                time::sleep(Duration::from_millis(1)).await;
            }
        }
    })
    .await
    .expect("pinned WAN receive window was not accepted");
    let source = WanSourceWindow {
        room,
        publisher,
        sequence_anchor: 0,
        window_start: start,
        timing: None,
        ladder: None,
        origin: None,
        lineage: None,
        offer_cut: None,
    };
    // The receiver's lease does not order the sender's socket task.
    let tx = time::timeout(Duration::from_secs(2), async {
        loop {
            let (_cutoff, mut pending) = sender
                .stage_wan_publisher_transport(
                    sender_peer,
                    crate::control::link::wan::PublisherSendSpec {
                        shard: ShardId::new(0),
                        source,
                        ack,
                        expires: deadline,
                        protected_wire_bps: None,
                    },
                    Instant::now(),
                )
                .unwrap();
            loop {
                match pending.poll() {
                    Poll::Ready(Some(tx)) => return tx,
                    Poll::Ready(None) => break,
                    Poll::Pending => time::sleep(Duration::from_millis(1)).await,
                }
            }
        }
    })
    .await
    .expect("pinned WAN send window was not accepted");
    let payload = b"regional data delivery";
    let record = Record::new(
        DataHeader {
            unit_seq: 1,
            index: 0,
            count: 1,
            unit_len: u32::try_from(payload.len()).unwrap(),
            capture: None,
        },
        payload,
        None,
    )
    .unwrap();
    let mut bytes = vec![0; record.encoded_len()];
    record.write(&mut bytes).unwrap();
    let packet = FabricPacket::new(
        Header {
            profile: Profile::Data,
            marker: true,
            sequence: u32::try_from(start).unwrap(),
            timestamp: 1,
        },
        &[],
        bytes.into_boxed_slice(),
    )
    .unwrap();
    assert!(tx.try_send(Instant::now(), deadline, start, packet.clone()));
    (packet, receiver_peer, window)
}
