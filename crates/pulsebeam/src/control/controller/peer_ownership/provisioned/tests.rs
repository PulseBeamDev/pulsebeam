#![cfg(all(target_os = "linux", not(feature = "sim")))]

use std::{net::SocketAddr, num::NonZeroUsize, path::Path};

use chitchat::transport::{Socket, UdpSocket};
use pulsebeam_core::{
    auth::ApiSigningKey,
    fabric::{self, FabricPacket, Header, Profile},
};
use pulsebeam_link::{LinkControl, LinkError};
use pulsebeam_runtime::{net::tcp, sync::CancellationToken, task, time};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};

use crate::{
    cluster::{self, RegionTree, RegionalControlConfig, regional::Adjacency},
    control::link::{
        Links,
        wan::ImportScope,
        wan::{ReceivePath, WanLiveReceiveSpec},
    },
    entity::{ConnectionId, ProjectId, RoomId, TrackKind},
    fabric::Emission,
    link::wan_host,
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

pub(crate) async fn ownership_members(
    dirs: [&Path; 2],
    namespace: String,
    enrolled: bool,
    ports: [cluster::OwnershipTls; 2],
) -> anyhow::Result<[cluster::ActiveDeployment; 2]> {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use cluster::{MembershipOptions, fabric::session::fixture::loopback_config};
    let gossip_a = std::net::UdpSocket::bind("[::1]:0")?;
    let gossip_b = std::net::UdpSocket::bind("[::1]:0")?;
    let [(a, first), (b, second)] =
        loopback_config(dirs, namespace, NonZeroUsize::new(8).unwrap(), false).await?;
    // Provision the next startup, never inject the fixture's live boot.
    let slots = [first, second].map(|boot| {
        (
            boot.node_id(),
            NonZeroU64::new(boot.generation())
                .unwrap()
                .checked_add(1)
                .unwrap(),
        )
    });
    let keys = [11, 12].map(|n| ApiSigningKey::from_seed([n; 32]));
    let start = async |i: usize,
                       config: cluster::fabric::provision::MemberConfig,
                       reserved: std::net::UdpSocket| {
        let receipt_key_file = dirs[i].join("issuer.key");
        std::fs::write(&receipt_key_file, keys[i].to_secret_string())?;
        let input = &config.credentials[0];
        let tls = &ports[i];
        let mut document = format!(
            r#"
boot_admission = {enrolled}
[ownership]
local_node = "{}"
local_generation = {}
authority_epoch = "09090909090909090909090909090909"
receipt_key_file = {receipt_key_file:?}
[[ownership.peers]]
node = "{}"
generation = {}
receipt_key = "{}"
[ownership.peers.tls]
listen = "{}"
endpoint = "{}"
peer_name = {:?}
certificate_pem = {:?}
private_key_pem = {:?}
peer_ca_pem = {:?}
peer_certificate_der = {:?}
[[fabric.credentials]]
router = "{}"
certificate_pem = {:?}
private_key_pem = {:?}
peer_ca_pem = {:?}
[fabric.roster]
ceiling = 1232
namespaces = {:?}
normal_bps = 100000000
failover_bps = 100000000
interests = 8
declarations = 2
repair = true
gateways = []
"#,
            slots[i].0,
            slots[i].1,
            slots[1 - i].0,
            slots[1 - i].1,
            keys[1 - i].public_key(),
            tls.listen,
            tls.endpoint,
            tls.peer_name,
            tls.certificate_pem,
            tls.private_key_pem,
            tls.peer_ca_pem,
            tls.peer_certificate_der,
            input.router.0,
            input.certificate_pem,
            input.private_key_pem,
            input.peer_ca_pem,
            config.roster.namespaces
        );
        for r in &config.roster.routers {
            document.push_str(&format!(
                r#"
[[fabric.roster.routers]]
id = "{}"
member = "{}"
edge = true
region = 1
name = {:?}
certificate_der = "{}"
"#,
                r.id.0,
                r.member,
                r.name,
                URL_SAFE_NO_PAD.encode(&r.certificate_der)
            ));
        }
        document.push_str(
            r#"
[[fabric.roster.links]]
session_bps = 100000000
feedback_ms = 40
feedback_age_ms = 1000
setup_ms = 3000
active_ssrcs = 2
epoch_ssrcs = 4
"#,
        );
        for end in config.roster.links[0].ends {
            document.push_str(&format!(
                r#"
[[fabric.roster.links.ends]]
router = "{}"
tcp = "{}"
udp_port = {}
qualified_payload = 1232
egress = 1
qualified_bps = 100000000
"#,
                end.router.0, end.tcp, end.udp_port
            ));
        }
        let config: cluster::Deployment = toml::from_str(&document)?;
        let mut ambiguous = config.clone();
        ambiguous.transit_member = Some(slots[i].0);
        assert!(ambiguous.prepare().await.is_err());
        let mut broken = config.clone();
        broken.ownership.as_mut().unwrap().peers[0]
            .tls
            .private_key_pem = ports[1 - i].private_key_pem.clone();
        assert!(broken.prepare().await.is_err());
        let listen = reserved.local_addr()?;
        let options = MembershipOptions {
            cluster_id: REGION.into(),
            listen,
            advertise: listen,
            seeds: vec![],
            data_dir: dirs[i].to_owned(),
        };
        let prepared = config.clone().prepare().await?;
        if enrolled {
            prepared.enroll(options.data_dir.clone()).await?;
        } else {
            assert!(prepared.enroll(options.data_dir.clone()).await.is_err());
            let end = config.fabric.roster.links[0].ends[i];
            let udp = SocketAddr::new(end.tcp.ip(), end.udp_port.get());
            for (listen, advertise, expected) in [
                (udp, udp, "membership and Fabric UDP listeners overlap"),
                (
                    listen,
                    "[::]:1".parse()?,
                    "invalid gossip advertised address",
                ),
                (listen, listen, "binding gossip UDP"),
            ] {
                let bad = MembershipOptions {
                    listen,
                    advertise,
                    ..options.clone()
                };
                let result = config.clone().prepare().await?.start(bad).await;
                assert_eq!(result.err().unwrap().to_string(), expected);
            }
        }
        drop(reserved);
        let busy = cluster::handoff::Store::open(dirs[i])?;
        let locked = config.clone().prepare().await?.start(options.clone()).await;
        assert_eq!(
            locked.err().unwrap().to_string(),
            "locking publisher handoff checkpoint"
        );
        drop(busy);
        if enrolled && i == 0 {
            // A later incarnation must work with the original enrollment.
            let first = config.prepare().await?.start(options.clone()).await?;
            assert_eq!(first.host.boot().generation(), slots[i].1.get());
            first.membership.finish().await?;
            drop(first.host);
        }
        let active = prepared.start(options).await?;
        assert_eq!(
            active.host.boot().generation(),
            slots[i].1.get() + u64::from(enrolled && i == 0)
        );
        anyhow::Ok(active)
    };
    Ok([start(0, a, gossip_a).await?, start(1, b, gossip_b).await?])
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn admitted_ownership_boot_fences_the_old_lane_even_if_the_new_lane_closed() {
    use cluster::admission::BootSession;
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let paths = dirs.each_ref().map(tempfile::TempDir::path);
    issue_control_identities(paths[0], paths);
    let [
        cluster::ActiveDeployment {
            membership: mut service,
            host: local,
            mut peers,
        },
        cluster::ActiveDeployment {
            membership: other,
            host: remote,
            ..
        },
    ] = ownership_members(
        paths,
        "test".into(),
        true,
        control_ports(
            paths[0],
            paths,
            ["[::1]:9001".parse().unwrap(), "[::1]:9002".parse().unwrap()],
        ),
    )
    .await
    .unwrap();
    let node = remote.boot().node_id();
    let first = NonZeroU64::new(remote.boot().generation()).unwrap();
    let next = first.checked_add(1).unwrap();
    let boot = service.boot.take().unwrap();
    let (peer, _) = peers.pop().unwrap();
    let mut roster = [(peer, ())];
    let minimum = roster[0].0.local.1;
    roster[0].0.authority_epoch = [3; 16];
    assert!(boot.bind_ownership(&mut roster).is_err());
    assert_eq!(roster[0].0.local.1, minimum);
    roster[0].0.authority_epoch = EPOCH;
    roster[0].0.local.1 = boot.member.generation.checked_add(1).unwrap();
    assert!(boot.bind_ownership(&mut roster).is_err());
    roster[0].0.local.1 = minimum;
    boot.bind_ownership(&mut roster).unwrap();
    let [(peer, ())] = roster;
    assert_eq!(peer.local.1, boot.member.generation);
    assert!(peer.local.1 > minimum);
    let (tx, candidates) = mpsc::channel(4);
    let (proofs, mut admissions) = mpsc::channel(4);
    let offer = |generation, pin| {
        let (control, stream) =
            pulsebeam_link::StreamControl::new_authenticated(NonZeroUsize::new(32 * 1024).unwrap());
        assert!(
            tx.try_send(BootSession {
                peer: mesh::Member { node, generation },
                boot_id: [pin; 32],
                session: [pin; 32],
                control
            })
            .is_ok()
        );
        stream
    };
    let _old = offer(first, 1);
    drop(offer(next, 2));
    let _stale = offer(first, 1);
    let _current = offer(next, 2);
    drop(tx);
    boot.admit_sessions(candidates, proofs, None, CancellationToken::new())
        .await
        .unwrap();

    let mut actor = actor(Some(local.registrar().unwrap()));
    actor.set_links(LinkControl::new().unwrap(), Instant::now());
    actor.add_ownership_peer(peer, None).unwrap();
    let sibling = actor
        .open_ownership_peer(NodeId::new(), first, None)
        .unwrap();
    let now = Instant::now();
    actor
        .admit_ownership_boot(admissions.try_recv().unwrap(), now)
        .unwrap();
    actor.drive_provisioned_peers(now);
    actor.drive_provisioned_peers(now + transfer::RETRY);
    let old = actor.peer_ownership.active_session(node, first).unwrap();
    assert!(actor.peer_ownership.media_route(old).is_none());

    let later = now + REOPEN;
    actor
        .admit_ownership_boot(admissions.try_recv().unwrap(), later)
        .unwrap();
    assert!(actor.peer_ownership.session_origin(old).is_err());
    assert!(actor.peer_ownership.active_session(node, next).is_none());
    let Some(Authority::Provisioned(trust)) = &actor.receipt_trust else {
        panic!("missing trust")
    };
    assert_eq!(trust.pinned_origins().collect::<Vec<_>>(), [(node, next)]);
    actor
        .admit_ownership_boot(admissions.try_recv().unwrap(), later)
        .unwrap();
    assert!(admissions.try_recv().is_err());
    actor.drive_provisioned_peers(later);
    actor.drive_provisioned_peers(later + transfer::RETRY);
    assert!(actor.peer_ownership.active_session(node, next).is_some());
    assert!(actor.peer_ownership.session_origin(sibling).is_ok());
    service.finish().await.unwrap();
    other.finish().await.unwrap();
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
        let (service, member) = cluster::Service::start(options.clone()).await.unwrap();
        nodes.push(member.node_id());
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

    let (edge_media, edge_port) =
        wan_host::Service::bind(loopback, origin, None, crate::fabric::Control::new())
            .await
            .unwrap();
    let mut fabric = crate::fabric::Control::new();
    let mut imports = fabric.capture_publication_actor();
    let (router_media, router_port) = wan_host::Service::bind(loopback, origin, None, fabric)
        .await
        .unwrap();
    let media_addr = [edge_media.local_addr(), router_media.local_addr()];
    let edge_reservation = tcp::bind(loopback).await.unwrap();
    let router_reservation = tcp::bind(loopback).await.unwrap();
    let control_addr = [
        edge_reservation.local_addr().unwrap(),
        router_reservation.local_addr().unwrap(),
    ];
    let ports = control_ports(
        root.path(),
        options.each_ref().map(|o| o.data_dir.as_path()),
        control_addr,
    );
    let stop = CancellationToken::new();
    let mut actors = [actor(None), actor(None)];
    let [edge, router] = &mut actors;
    edge.set_links(LinkControl::new().unwrap(), origin);
    router.set_links(LinkControl::new().unwrap(), origin);
    let mut services = Vec::new();
    let mut admissions = Vec::new();
    let mut control_tasks = Vec::new();
    let mut media_pins = Vec::new();
    let mut adjacencies = Vec::new();
    for (i, (actor, wan)) in actors.iter_mut().zip([edge_port, router_port]).enumerate() {
        let other = 1 - i;
        let config = RegionalControlConfig {
            region: REGION.into(),
            role: ROLES[i],
            peer_role: ROLES[other],
            link_cost: NonZeroU16::MIN,
            tls: ports[i].clone(),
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
        let (mut service, member) = cluster::Service::start(options.clone()).await.unwrap();
        let boot = service.boot.take().unwrap();
        assert_eq!(member.node_id(), boot.member.node);
        assert_eq!(member.generation(), boot.member.generation.get());
        assert_eq!(boot.member.generation, generation);
        let identity = pulsebeam_link::wan::LocalIdentity::generate().unwrap();
        let pin = identity.fingerprint();
        media_pins.push(pin);
        let credentials = MediaCredentials::new(spec.transport, identity, nodes[i], nodes[other]);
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
        let peer = &mut actor.provisioned_peers[0];
        assert!(matches!(
            peer.transport
                .open(actor.links.as_mut().unwrap(), peer.mesh_member()),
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
        let adjacency = Adjacency::open_boot(config, member, remote, EPOCH, pin.to_bytes(), &tree)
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
    let edge_task = task::spawn(edge_media.activate(stop.child_token()).unwrap());
    let router_task = task::spawn(router_media.activate(stop.child_token()).unwrap());
    let (source, tx, media_binding) = open_data(
        edge.links.as_mut().unwrap(),
        router.links.as_mut().unwrap(),
        [sender, receiver],
        room,
        &mut imports,
    )
    .await;
    let mut import = imports.try_recv().unwrap();
    let packet = FabricPacket::new(
        Header {
            profile: Profile::Opaque,
            marker: true,
            position: pulsebeam_core::fabric::canonical::Position::new(0x1_8000).unwrap(),
            timestamp: 1,
        },
        &[],
        bytes::Bytes::from_static(b"regional data delivery"),
    )
    .unwrap();
    let _export = source.export_fixture(tx, packet.clone()).unwrap();
    let image = time::timeout(Duration::from_secs(2), import.next_import())
        .await
        .expect("pinned WAN media did not reach the imported publication");
    assert!(
        image
            .parent()
            .is_some_and(|p| p.ingress.association == receiver && p.media_binding == media_binding)
    );
    assert_eq!(image.position, 0x1_8000);
    assert!(image.image.same_content(&packet));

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

pub(crate) fn control_ports(
    root: &Path,
    dirs: [&Path; 2],
    control_addr: [SocketAddr; 2],
) -> [cluster::OwnershipTls; 2] {
    [0, 1].map(|i| {
        let other = 1 - i;
        let dir = dirs[i];
        cluster::OwnershipTls {
            listen: control_addr[i],
            endpoint: control_addr[other],
            peer_name: HOSTNAMES[other].into(),
            certificate_pem: dir.join("control.pem"),
            private_key_pem: dir.join("control-key.pem"),
            peer_ca_pem: root.join("ca.pem"),
            peer_certificate_der: dirs[other].join("control.der"),
        }
    })
}

pub(crate) fn issue_control_identities(root: &Path, dirs: [&Path; 2]) {
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate().unwrap();
    std::fs::write(root.join("ca.pem"), ca.self_signed(&key).unwrap().pem()).unwrap();
    let issuer = Issuer::from_params(&ca, key);
    for (dir, hostname) in dirs.into_iter().zip(HOSTNAMES) {
        std::fs::create_dir_all(dir).unwrap();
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

pub(crate) fn actor(publishers: Option<cluster::fabric::provision::Registrar>) -> ControllerActor {
    let (command_tx, _commands) = pulsebeam_queue::bounded(NonZeroUsize::MIN);
    ControllerActor::new(
        pulsebeam_runtime::rand::seeded_rng(50),
        vec![command_tx],
        vec![],
        publishers,
    )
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
    let (network, lane) = peer.transport.open(links, peer.mesh_member()).unwrap();
    let network = network.unwrap();
    assert!(lane.is_ready());
    assert!(links.is_wan_peer(network));
    (network, lane)
}

async fn open_data(
    sender: &mut Links,
    receiver: &mut Links,
    [sender_peer, receiver_peer]: [NetworkId; 2],
    room: ProjectRoomKey,
    imports: &mut pulsebeam_queue::Receiver<crate::fabric::Driver>,
) -> (WanSource, wan_host::WanTx, fabric::wan::MediaBinding) {
    let now = Instant::now();
    let deadline = now + Duration::from_secs(5);
    let start = 0x1_8000;
    let connection = ConnectionId::from_bytes([7; 16]);
    let publication =
        crate::entity::fixture_publication(connection, TrackKind::Data, "regional-data");
    let publisher = PublisherAnchor {
        publication,
        connection,
        incarnation: NonZeroU64::MIN,
        emission: Emission::OPAQUE,
    };
    let scope = ImportScope {
        room,
        publication,
        publisher: connection,
        ingress: receiver_peer,
    };
    let source = WanSource {
        room,
        publisher,
        sequence_anchor: start,
        timing: None,
        ladder: None,
        origin: None,
        lineage: None,
        offer_cut: None,
    };
    let spec = || WanLiveReceiveSpec {
        peer: receiver_peer,
        source,
        canonical_ingress: receiver_peer,
        path: ReceivePath::Provisioned(None),
        expires: deadline,
    };
    // The socket owner rejects receive installs until its DTLS path has a lease.
    // Retry only after a rejected install is reaped, not while one is pending.
    let ack = time::timeout(Duration::from_secs(2), async {
        loop {
            let staged = receiver
                .stage_wan_live_receive(Instant::now(), spec(), Some(scope))
                .unwrap();
            loop {
                if let Some(ack) = receiver.wan_offers(receiver_peer).first() {
                    assert_eq!(staged, *ack);
                    return *ack;
                }
                if !receiver.wan_receive_pending_for_test(receiver_peer) {
                    drop(imports.try_recv().unwrap());
                    break;
                }
                time::sleep(Duration::from_millis(1)).await;
            }
        }
    })
    .await
    .expect("pinned WAN receive media_binding was not accepted");
    // The receiver's lease does not order the sender's socket task.
    let tx = time::timeout(Duration::from_secs(2), async {
        loop {
            let (_cutoff, mut pending) = sender
                .stage_wan_publisher_transport(
                    sender_peer,
                    crate::control::link::wan::PublisherSendSpec {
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
    .expect("pinned WAN send media_binding was not accepted");
    (source, tx, ack.media_binding)
}
