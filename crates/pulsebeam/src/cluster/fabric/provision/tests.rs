use super::*;
use crate::cluster::fabric::{
    edge::Grant,
    routing::{Error, Input},
};
use pulsebeam_core::fabric::selector::Selector;
use pulsebeam_core::{fabric::Profile, identity::PublicationId};
use rustls::{RootCertStore, pki_types::PrivatePkcs8KeyDer};

fn id(n: u64) -> Id {
    Id(NonZeroU64::new(n).unwrap())
}
fn router(member: NodeId, n: u64, region: u64) -> (Router, rcgen::KeyPair) {
    let name = format!("router-{n}.test");
    let cert = rcgen::generate_simple_self_signed(vec![name.clone()]).unwrap();
    (
        Router {
            id: id(n),
            member,
            edge: true,
            region: NonZeroU64::new(region).unwrap(),
            name,
            certificate_der: cert.cert.der().clone(),
        },
        cert.signing_key,
    )
}
fn manifest() -> (Manifest, rcgen::KeyPair) {
    let (low, key) = router(NodeId::new(), 1, 1);
    let gateway = NodeId::new();
    let (high, _) = router(gateway, u64::MAX, 1);
    let (mut other, _) = router(gateway, 3, 2);
    other.edge = false;
    let bps = NonZeroU64::new(100_000_000).unwrap();
    let end = |router, tcp: &str, udp| End {
        router,
        tcp: tcp.parse().unwrap(),
        udp_port: NonZeroU16::new(udp).unwrap(),
        cost: 0,
        qualified_payload: 1232,
        egress: NonZeroU64::MIN,
        qualified_bps: bps,
    };
    let link = Link {
        ends: [
            end(low.id, "[::1]:3000", 5000),
            end(high.id, "[::1]:3001", 5001),
        ],
        session_bps: bps,
        reorder_ms: None,
        feedback_ms: NonZeroU32::new(40).unwrap(),
        feedback_age_ms: NonZeroU32::new(120).unwrap(),
        setup_ms: default_silence(),
        idle_ms: default_idle(),
        silence_ms: default_silence(),
        active_ssrcs: NonZeroUsize::new(4).unwrap(),
        epoch_ssrcs: NonZeroUsize::new(8).unwrap(),
    };
    (
        Manifest {
            ceiling: 1232,
            namespaces: vec!["allowed".into()],
            gateways: vec![[high.id, other.id]],
            routers: vec![low, high, other],
            links: vec![link],
            normal_bps: NonZeroU64::new(500_000).unwrap(),
            failover_bps: bps,
            interests: NonZeroUsize::new(4).unwrap(),
            declarations: NonZeroUsize::new(2).unwrap(),
            repair: true,
        },
        key,
    )
}
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn member_config_preserves_unsigned_router_ids_and_requires_the_committed_member() {
    use crate::cluster::{MemberBoot, identity::Identity};
    let dir = tempfile::tempdir().unwrap();
    let boot = Identity::allocate(dir.path()).unwrap();
    let (router, _) = router(boot.node_id, u64::MAX, 1);
    let document = format!(
        r#"
credentials = []
[roster]
ceiling = 1232
namespaces = ["allowed"]
normal_bps = 500000
failover_bps = 500000
interests = 4
declarations = 2
repair = false
links = []
gateways = []
[[roster.routers]]
id = "18446744073709551615"
member = "{}"
edge = true
region = 1
name = "{}"
certificate_der = "{}"
"#,
        router.member,
        router.name,
        URL_SAFE_NO_PAD.encode(router.certificate_der)
    );
    let config: MemberConfig = toml::from_str(&document).unwrap();
    let other = tempfile::tempdir().unwrap();
    let wrong = Identity::allocate(other.path()).unwrap();
    let ready = config.clone().prepare(boot.node_id).await.unwrap();
    assert!(ready.activate(MemberBoot(wrong)).is_err());
    assert!(Identity::allocate(other.path()).is_ok());
    let host = config.start(MemberBoot(boot)).await.unwrap();
    assert!(host.router(id(u64::MAX)).is_some());
    assert!(host.registrar().is_ok());
    assert!(host.neighbors().next().is_none());
    drop(host);
    let deployment = format!(
        "transit_member = '{}'\n[fabric]\n{}",
        router.member,
        document.replace("[roster", "[fabric.roster")
    );
    let parse = |input: &str| toml::from_str::<crate::cluster::Deployment>(input).unwrap();
    assert!(parse(&deployment).prepare().await.is_err());
    let transit = deployment.replace("edge = true", "edge = false");
    assert!(
        parse(&format!("boot_admission = true\n{transit}"))
            .prepare()
            .await
            .is_err()
    );
    assert!(
        toml::from_str::<crate::cluster::Deployment>(&format!("adjacency = []\n{transit}"))
            .is_err()
    );
    let ready = parse(&transit).prepare().await.unwrap();
    let listen = std::net::UdpSocket::bind("[::1]:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let active = ready
        .start(crate::cluster::MembershipOptions {
            cluster_id: "transit".into(),
            listen,
            advertise: listen,
            seeds: vec![],
            data_dir: dir.path().to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(active.host.boot().generation(), 2);
    assert!(active.membership.edge_directory.is_none());
    assert!(active.peers.is_empty());
    assert!(active.host.router(id(u64::MAX)).is_some());
    assert!(matches!(
        active.host.registrar(),
        Err(Error::PublisherDenied)
    ));
    let shutdown = pulsebeam_runtime::sync::CancellationToken::new();
    let operator = active.host.operator();
    let (result, ()) = pulsebeam_runtime::join!(
        active
            .membership
            .run_transit(&active.host, shutdown.clone(), |_, event| panic!(
                "{event:?}"
            )),
        async {
            assert_eq!(
                operator.status(u64::MAX, 1).await.unwrap_err().to_string(),
                "unknown Fabric neighbor"
            );
            shutdown.cancel();
        },
    );
    result.unwrap();
    assert!(operator.status(u64::MAX, 1).await.is_err());
    drop(active.host);
    assert_eq!(Identity::allocate(dir.path()).unwrap().generation, 3);
    assert!(toml::from_str::<MemberConfig>(&format!("{document}media_pin = 'legacy'")).is_err());
}

#[test]
fn ownership_requires_distinct_application_edges_and_independent_endpoints() {
    use crate::cluster::OwnershipConfig;
    use pulsebeam_core::auth::ApiSigningKey;
    let (mut roster, _) = manifest();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("issuer.key");
    let local = ApiSigningKey::from_seed([17; 32]);
    std::fs::write(&path, local.to_secret_string()).unwrap();
    let peer = ApiSigningKey::from_seed([18; 32]).public_key();
    let issuer = roster.routers[0].member;
    let remote = roster.routers[1].member;
    let text = format!(
        r#"
        local_node = "{issuer}"
        local_generation = 7
        authority_epoch = "0123456789abcdef0123456789abcdef"
        receipt_key_file = {path:?}
        [[peers]]
        node = "{remote}"
        generation = 9
        receipt_key = "{peer}"
        [peers.tls]
        listen = "[::1]:9100"
        endpoint = "[::1]:9101"
        peer_name = "peer.test"
        certificate_pem = "/owner.pem"
        private_key_pem = "/key.pem"
        peer_ca_pem = "/ca.pem"
        peer_certificate_der = "/peer.der"
    "#
    );
    let parse = |doc: &str| toml::from_str::<OwnershipConfig>(doc).unwrap();
    let peers = parse(&text).load(&roster).unwrap();
    assert_eq!(peers.len(), 1);
    let (receipt, _) = &peers[0];
    assert_eq!(receipt.local, (issuer, NonZeroU64::new(7).unwrap()));
    assert_eq!(receipt.remote, (remote, NonZeroU64::new(9).unwrap()));
    assert!(receipt.receipt_key.public_key() == local.public_key());
    assert!(receipt.peer_receipt_key == peer);
    for bad in [
        text.replace(&remote.to_string(), &issuer.to_string()),
        text.replace(&peer.to_string(), &local.public_key().to_string()),
        text.replace("]:9100", "]:3000"),
        text.replace("[::1]:9100", "[::]:3000"),
        text.replace("]:9101", "]:3001"),
        text.replace("0123456789abcdef", "0000000000000000"),
    ] {
        assert!(parse(&bad).load(&roster).is_err());
    }
    let another = NodeId::new();
    roster.routers.push(router(another, 4, 1).0);
    let second = text
        .split_once("[[peers]]")
        .unwrap()
        .1
        .replace("]:910", "]:920");
    let duplicate = format!("{text}\n[[peers]]{second}");
    assert!(parse(&duplicate).load(&roster).is_err());
    let reused = format!(
        "{text}\n[[peers]]{}",
        second.replace(&remote.to_string(), &another.to_string())
    );
    assert!(parse(&reused).load(&roster).is_err());
    let independent = format!(
        "{text}\n[[peers]]{}",
        second
            .replace(&remote.to_string(), &another.to_string())
            .replace(
                &peer.to_string(),
                &ApiSigningKey::from_seed([19; 32]).public_key().to_string()
            )
    );
    assert_eq!(parse(&independent).load(&roster).unwrap().len(), 2);
    roster.routers[1].edge = false;
    assert!(parse(&text).load(&roster).is_err());
}

#[test]
fn high_bit_router_ids_are_not_membership_ids_and_gateway_tables_are_independent() {
    let (config, key) = manifest();
    let low = &config.routers[0];
    let high = &config.routers[1];
    let identity = || {
        let mut roots = RootCertStore::empty();
        roots.add(high.certificate_der.clone()).unwrap();
        session::Identity {
            chain: vec![low.certificate_der.clone()],
            key: PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            roots,
            peer_leaf: high.certificate_der.clone(),
        }
    };
    let plan = config.clone().validate().unwrap();
    let max: Id = serde_json::from_str("\"18446744073709551615\"").unwrap();
    assert!(serde_json::from_str::<Id>("\"0\"").is_err());
    let adjacency = plan
        .adjacency(id(1), max, identity())
        .unwrap()
        .activate(&mut BTreeMap::new())
        .unwrap();
    assert_eq!(adjacency.local, config.links[0].ends[0].tcp);
    assert_eq!(adjacency.limits.cost, config.links[0].ends[0].cost);
    assert!(plan.adjacency(id(1), id(3), identity()).is_err());
    assert!(plan.adjacency(max, id(1), identity()).is_err());
    let generation = NonZeroU64::new(17).unwrap();
    assert!(plan.start(max, low.member, generation).is_err());
    let mut a = plan.start(max, high.member, generation).unwrap();
    let b = plan.start(id(3), high.member, generation).unwrap();
    let _ = a.apply(Input::Attachments(vec![3])).unwrap();
    assert_eq!(a.region().local().owner, u64::MAX);
    assert_eq!(a.region().local().incarnation, 17);
    assert_eq!(b.region().local().serial, 1);
    assert!(b.region().local().attachment.is_empty());
}

pub(crate) async fn gateways(directory: &std::path::Path, namespace: String) -> (Host, u64) {
    let member = crate::cluster::identity::Identity::allocate(directory)
        .unwrap()
        .node_id;
    let (mut config, _) = manifest();
    config.namespaces = vec![namespace];
    config.routers = [1, 2, 3]
        .map(|n| Router {
            edge: n == 1,
            ..router(member, n, n).0
        })
        .to_vec();
    config.links.clear();
    config.interests = NonZeroUsize::new(8).unwrap();
    config.gateways = vec![[id(1), id(2)], [id(2), id(3)]];
    let setup = MemberConfig {
        roster: config,
        credentials: vec![],
    };

    let boot = crate::cluster::identity::Identity::allocate_enrolled(directory, member).unwrap();
    let generation = boot.generation;
    let host = setup.start(crate::cluster::MemberBoot(boot)).await.unwrap();
    (host, generation)
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn member_projects_and_forwards_across_two_boundaries_in_both_directions() {
    use crate::cluster::fabric::{
        edge::{Change, Target},
        routing::Output,
    };
    use pulsebeam_core::fabric::{FabricPacket, Header};
    let dir = tempfile::tempdir().unwrap();
    for (origin, leaf) in [(1, 3), (3, 1)] {
        let (host, generation) = gateways(dir.path(), "allowed".into()).await;
        for router in 1..=3 {
            assert_eq!(
                host.router(id(router))
                    .unwrap()
                    .region()
                    .local()
                    .incarnation,
                generation
            );
        }
        assert!(crate::cluster::identity::Identity::allocate(dir.path()).is_err());
        let publication = PublicationId::mint();
        let selector = Selector::new("allowed".into(), "**".into(), None).unwrap();
        let observer = NonZeroU64::MIN;
        let viewer = NonZeroU64::new(2).unwrap();
        let later = NonZeroU64::new(3).unwrap();
        let late_join = NonZeroU64::new(4).unwrap();
        let target = Target {
            connection: pulsebeam_core::identity::ConnectionId::new(),
            receiver: Some(viewer.get()),
        };
        let image = |position: u32, marker| {
            FabricPacket::new(
                Header {
                    profile: Profile::Opaque,
                    position: position.into(),
                    marker,
                    timestamp: 4,
                },
                &[pulsebeam_core::fabric::Extension {
                    kind: pulsebeam_core::fabric::ExtensionKind::AbsoluteCaptureTime,
                    value: &[1; 8],
                }],
                b"first".as_slice(),
            )
            .unwrap()
            .copy_payload()
        };
        let packet = image(1, true);
        let mask = std::cell::Cell::new(0);
        let visible = std::cell::Cell::new(false);
        let subscribe = |output: NonZeroU64| {
            Grant::subscribe(
                selector.clone(),
                Target {
                    receiver: Some(output.get()),
                    ..target
                },
                1,
                |_| true,
            )
        };
        let mut delivered = Vec::new();
        let mut timestamps = Vec::new();
        let mut held = Vec::new();
        let mut emit = |owner, event: Event<'_>| match event {
            Event::Control(Output::Publisher(p, m)) => {
                assert_eq!((owner, p), (origin, publication));
                mask.set(m);
            }
            Event::Control(Output::Local(_)) if owner == origin => {}
            Event::Control(Output::Local(change)) => {
                assert_eq!(owner, leaf);
                match change {
                    Change::Available(ticket) if ticket.handle == observer => visible.set(true),
                    Change::Unavailable(ticket) if ticket.handle == observer => visible.set(false),
                    Change::Incomplete(_) => panic!(),
                    _ => {}
                }
            }
            Event::Delivery(_, actual) if owner == origin => {
                timestamps.push(actual.header().timestamp);
                held.push(actual.clone());
                // A join downstream during this callback starts with the next original.
                host.submit(
                    leaf,
                    Input::Acquire(late_join, subscribe(late_join)),
                    |_, _| {},
                )
                .unwrap();
            }
            Event::Delivery(delivery, actual) => {
                assert_eq!(
                    (owner, delivery.target.connection),
                    (leaf, target.connection)
                );
                assert_eq!(actual.payload(), packet.payload());
                assert!(actual.wan_received_bytes().is_none());
                timestamps.push(actual.header().timestamp);
                delivered.push((delivery.target.receiver.unwrap(), actual.header().position));
                held.push(actual.clone());
                if actual.header().position == 1u32.into() {
                    // The other output was eligible at admission. Revoke it while
                    // the same packet is waiting behind the first callback.
                    host.submit(leaf, Input::Release(later), |_, _| {}).unwrap();
                }
            }
            other => panic!("{other:?}"),
        };
        let (_guard, grant) = pulsebeam_runtime::sync::watch::channel(true);
        let ingress = host
            .publish(
                id(origin),
                Authority(grant, publication, "events/x", packet.header().profile),
                &mut emit,
            )
            .unwrap();
        let publisher = ingress.registration().clone();
        host.submit(
            leaf,
            Input::Acquire(observer, Grant::observe(selector.clone(), |_| true)),
            &mut emit,
        )
        .unwrap();
        assert!(visible.get());
        assert_eq!(mask.get(), 0);
        // A subscriber can release immediately on discovery. Its withdrawal
        // must not overtake the initial Demand at either gateway.
        let mut released = false;
        host.submit(
            leaf,
            Input::Acquire(viewer, subscribe(viewer)),
            |owner, event| {
                if let Event::Control(Output::Local(Change::Available(ticket))) = event {
                    assert_eq!((owner, ticket.handle), (leaf, viewer));
                    host.submit(leaf, Input::Release(viewer), &mut emit)
                        .unwrap();
                    released = true;
                } else if let Event::Control(Output::Local(Change::Install(_))) = event {
                    panic!("nested release left a stale installation in the outer queue");
                } else {
                    emit(owner, event);
                }
            },
        )
        .unwrap();
        assert!(released && visible.get());
        for router in 1..=3 {
            assert!(
                host.router(id(router))
                    .unwrap()
                    .demands()
                    .upstream(publication)
                    .is_none(),
                "stale Demand at {router}"
            );
        }
        assert_eq!(mask.get(), 0);
        let idle = host
            .router(id(origin))
            .unwrap()
            .demands()
            .installations
            .current();
        host.submit(leaf, Input::Acquire(viewer, subscribe(viewer)), &mut emit)
            .unwrap();
        host.submit(leaf, Input::Acquire(later, subscribe(later)), &mut emit)
            .unwrap();
        host.submit(origin, Input::Acquire(viewer, subscribe(viewer)), &mut emit)
            .unwrap();
        assert_eq!(mask.get(), 1);
        // A client fragment is not an opaque Fabric datagram. Refuse it
        // before either branch spends the position of the next valid image.
        assert!(matches!(
            host.originate_at(
                u64::MAX,
                origin,
                &publisher,
                &image(1, false),
                None,
                &mut emit
            ),
            Err(crate::cluster::fabric::routing::Error::InvalidPacket(
                pulsebeam_core::fabric::WireError::Header
            ))
        ));
        for (payload, expected) in [
            (&[][..], pulsebeam_core::fabric::WireError::PayloadLength),
            (&[0; 1193][..], pulsebeam_core::fabric::WireError::Oversize),
        ] {
            assert_eq!(
                ingress.offer_datagram(
                    1u32.into(),
                    payload,
                    pulsebeam_runtime::time::Instant::now()
                ),
                Err(Refusal::Invalid(expected))
            );
        }
        host.originate_at(
            idle,
            origin,
            &publisher,
            &image(0, true),
            None,
            |_, event| panic!("pre-join {event:?}"),
        )
        .unwrap();
        host.originate_at(
            u64::MAX,
            origin,
            &publisher,
            &image(0, true),
            None,
            |_, event| panic!("duplicate {event:?}"),
        )
        .unwrap();
        host.originate_at(u64::MAX, origin, &publisher, &packet, None, &mut emit)
            .unwrap();
        host.submit(origin, Input::Release(viewer), &mut emit)
            .unwrap();
        assert!(host.attachment(origin, leaf, false, &mut emit).is_err());
        host.attachment(origin, 2, false, &mut emit).unwrap();
        assert!(!visible.get());
        assert_eq!(mask.get(), 0);
        host.attachment(origin, 2, true, &mut emit).unwrap();
        assert!(visible.get());
        assert_eq!(mask.get(), 1);
        host.originate_at(u64::MAX, origin, &publisher, &packet, None, &mut emit)
            .unwrap();
        let second = image(2, true);
        host.originate_at(u64::MAX, origin, &publisher, &second, None, &mut emit)
            .unwrap();
        host.submit(leaf, Input::Release(late_join), &mut emit)
            .unwrap();
        host.submit(leaf, Input::Release(viewer), &mut emit)
            .unwrap();
        assert!(visible.get());
        assert_eq!(mask.get(), 0);
        host.submit(leaf, Input::Release(observer), &mut emit)
            .unwrap();
        assert!(
            host.router(id(2))
                .unwrap()
                .declarations()
                .supply(publication)
                .is_none()
        );
        assert_eq!(held[0].payload().as_ptr(), held[1].payload().as_ptr());
        assert_eq!(held[2].payload().as_ptr(), held[3].payload().as_ptr());
        assert_eq!(held[2].payload().as_ptr(), second.payload().as_ptr());
        assert_eq!(second.extensions().count(), 1);
        assert!(held.iter().all(|image| image.extensions().next().is_none()));
        assert_eq!(timestamps[0], timestamps[1]);
        assert_eq!(timestamps[2], timestamps[3]);
        assert_eq!(
            delivered,
            [
                (viewer.get(), 1u32.into()),
                (viewer.get(), 2u32.into()),
                (late_join.get(), 2u32.into())
            ]
        );
    }
}

pub(crate) async fn isolated(
    directory: &std::path::Path,
    namespace: String,
) -> anyhow::Result<Host> {
    isolated_with_limit(directory, NonZeroUsize::MIN, namespace).await
}
async fn isolated_with_limit(
    directory: &std::path::Path,
    limit: NonZeroUsize,
    namespace: String,
) -> anyhow::Result<Host> {
    isolated_roster(directory, limit, namespace, &[]).await
}

pub(crate) async fn isolated_roster(
    directory: &std::path::Path,
    limit: NonZeroUsize,
    namespace: String,
    peers: &[(NodeId, Id)],
) -> anyhow::Result<Host> {
    let boot = crate::cluster::identity::Identity::allocate(directory)?;
    let (mut roster, _) = manifest();
    roster.routers = vec![router(boot.node_id, 1, 1).0];
    roster.routers.extend(
        peers
            .iter()
            .map(|&(member, id)| router(member, id.0.get(), 1).0),
    );
    roster.links.clear();
    roster.gateways.clear();
    roster.declarations = limit;
    roster.namespaces = vec![namespace];
    MemberConfig {
        roster,
        credentials: vec![],
    }
    .start(crate::cluster::MemberBoot(boot))
    .await
}

pub(crate) struct Authority(
    pub(crate) pulsebeam_runtime::sync::watch::Receiver<bool>,
    pub(crate) PublicationId,
    pub(crate) &'static str,
    pub(crate) Profile,
);
impl crate::cluster::fabric::routing::PublishingEdge for Authority {
    fn publisher_picture(&self, _: crate::cluster::fabric::routing::PublisherPicture) -> bool {
        panic!("unexpected picture request for non-video publication")
    }
}

impl OriginAuthority for Authority {
    fn declaration(&self) -> Option<Input<'static>> {
        Some(Input::Publish {
            id: self.1,
            namespace: "allowed".into(),
            key: self.2.into(),
            profile: self.3,
        })
    }
    fn can_publish(&self, _: PublicationId, _: Profile) -> bool {
        *self.0.borrow()
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn interest_leases_fence_held_work_and_release_despite_a_full_controller_queue() {
    use crate::cluster::fabric::{edge::Change, interest, routing::Output};
    use pulsebeam_runtime::sync::{CancellationToken, watch};
    use std::cell::{Cell, RefCell};

    let dir = tempfile::tempdir().unwrap();
    let host = isolated(dir.path(), "allowed".into()).await.unwrap();
    let local = id(1);
    let p = PublicationId::mint();
    let (_allowed, authority) = watch::channel(true);
    let _publisher = host
        .publish(
            local,
            Authority(authority, p, "data", Profile::Opaque),
            |_, _| {},
        )
        .unwrap();
    let registrar = host.registrar().unwrap();
    let handle = NonZeroU64::MIN;
    let target = pulsebeam_core::identity::ConnectionId::new().into();
    let authorize = move |_: crate::cluster::fabric::routing::InterestScope<'_>| {
        Ok(crate::cluster::fabric::edge::Grant::subscribe(
            Selector::new("allowed".into(), "data".into(), Some(p))?,
            target,
            1,
            |_| true,
        ))
    };
    let subscribe = || registrar.acquire(handle, authorize);
    let mask = || {
        host.router(local)
            .unwrap()
            .demands()
            .upstream(p)
            .map_or(0, |(_, request)| request.selection)
    };
    let ticket = Cell::new(None);
    let installed = RefCell::new(None);
    let refused = Cell::new(false);
    let stop = CancellationToken::new();
    let driver = host.run(stop.clone(), |_, event| match event {
        Event::Control(Output::Local(Change::Available(t))) => ticket.set(Some(t)),
        Event::Control(Output::Local(Change::Install(d))) => {
            *installed.borrow_mut() = host.router(local).unwrap().edge().cutoff(d);
        }
        Event::Control(Output::Local(_) | Output::Publisher(..)) => {}
        Event::InterestRefused {
            handle: h,
            error: Error::Interest(interest::Error::DuplicateHandle),
        } if h == handle => refused.set(true),
        other => panic!("{other:?}"),
    });
    let (result, ()) = pulsebeam_runtime::join!(driver, async {
        let settle = || pulsebeam_runtime::time::sleep(Duration::from_millis(1));
        drop(subscribe().unwrap());
        settle().await;
        assert!(ticket.get().is_none());
        let (first, prepared) = registrar.prepare(handle);
        let directory = prepared.directory();
        prepared.submit(authorize).unwrap();
        settle().await;
        let original = ticket.get().unwrap();
        assert_eq!(directory.relay(installed.borrow().as_ref().unwrap()), None);
        assert_eq!(mask(), 1);
        let duplicate = subscribe().unwrap();
        settle().await;
        assert!(refused.get());
        duplicate.select(original, 0).unwrap();
        settle().await;
        assert_eq!(mask(), 1);
        first.select(original, 0).unwrap();
        settle().await;
        assert_eq!(mask(), 0);
        first.select(original, 1).unwrap();
        settle().await;
        let held = installed.take().unwrap();
        assert!(held.is_live());
        let replacement = subscribe().unwrap();
        while let Ok(canceled) = subscribe() {
            drop(canceled);
        }
        assert!(matches!(subscribe(), Err(Refusal::Full)));
        drop(first);
        assert!(!held.is_live());
        assert!(
            host.router(local)
                .unwrap()
                .edge()
                .resolve(original)
                .is_none()
        );
        settle().await;
        let current = ticket.get().unwrap();
        assert_ne!(current, original);
        replacement.select(original, 0).unwrap();
        settle().await;
        assert_eq!(mask(), 1);
        assert!(installed.borrow().as_ref().unwrap().is_live());
        replacement.select(current, 0).unwrap();
        drop(replacement);
        settle().await;
        assert_eq!(mask(), 0);
        assert!(
            host.router(local)
                .unwrap()
                .edge()
                .resolve(current)
                .is_none()
        );
        stop.cancel();
    });
    result.unwrap();
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn dropped_ports_withdraw_silent_and_queued_publishers_despite_full_ingress() {
    use crate::cluster::fabric::{edge::Change, routing::Output};
    use pulsebeam_runtime::{
        sync::{CancellationToken, watch},
        time::Instant,
    };
    let dir = tempfile::tempdir().unwrap();
    let host = isolated_with_limit(dir.path(), NonZeroUsize::new(3).unwrap(), "allowed".into())
        .await
        .unwrap();
    let (_allowed, grant) = watch::channel(true);
    let register = || {
        host.publish(
            id(1),
            Authority(
                grant.clone(),
                PublicationId::mint(),
                "data",
                Profile::Opaque,
            ),
            |_, _| {},
        )
        .unwrap()
    };
    let active = register();
    let silent = register();
    let continuing = register();
    let subscription = Grant::subscribe(
        Selector::new("allowed".into(), "data".into(), None).unwrap(),
        pulsebeam_core::identity::ConnectionId::new().into(),
        1,
        |_| true,
    );
    host.submit(1, Input::Acquire(NonZeroU64::MIN, subscription), |_, _| {})
        .unwrap();
    for n in 0..24u32 {
        active
            .offer_datagram(n.into(), b"queued", Instant::now())
            .unwrap();
    }
    assert_eq!(
        continuing.offer_datagram(1u32.into(), b"full", Instant::now()),
        Err(Refusal::Full)
    );
    let ended = [active.registration().clone(), silent.registration().clone()];
    drop((active, silent));
    let stop = CancellationToken::new();
    let mut retired = Vec::new();
    let mut cleared = Vec::new();
    let driver = host.run(stop.clone(), |_, event| match event {
        Event::Control(Output::Local(Change::Retired(ticket))) => retired.push(ticket.publication),
        Event::Control(Output::Local(Change::Uninstall(_))) => {}
        Event::Control(Output::Publisher(p, 0)) => cleared.push(p),
        other => panic!("{other:?}"),
    });
    let (result, ()) = pulsebeam_runtime::join!(driver, async {
        pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        assert!(continuing.registration().is_live());
        assert_eq!(
            host.router(id(1))
                .unwrap()
                .demands()
                .upstream(continuing.registration().publication())
                .unwrap()
                .1
                .selection,
            1
        );
        stop.cancel();
    });
    result.unwrap();
    assert_eq!(retired.len(), 2);
    assert_eq!(cleared.len(), 2);
    for p in ended {
        assert!(!p.is_live());
        assert!(retired.contains(&p.publication()));
        assert!(cleared.contains(&p.publication()));
    }
    assert!(!continuing.registration().is_live());
    assert!(
        host.router(id(1))
            .unwrap()
            .demands()
            .upstream(continuing.registration().publication())
            .is_none()
    );
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn worker_ingress_rechecks_queued_authority_and_age_before_admission() {
    use pulsebeam_core::fabric::{FabricPacket, Header};
    use pulsebeam_runtime::{
        sync::{CancellationToken, watch},
        time::Instant,
    };
    let dir = tempfile::tempdir().unwrap();
    let host = isolated(dir.path(), "allowed".into()).await.unwrap();
    let publication = PublicationId::mint();

    let (allowed, grant) = watch::channel(false);
    let authority = || Authority(grant.clone(), publication, "voice", Profile::Opus);
    let register = || host.publish(id(1), authority(), |_, _| {});
    assert!(matches!(
        host.submit(1, authority().declaration().unwrap(), |_, _| {}),
        Err(Error::UnexpectedRecord)
    ));
    assert!(matches!(register(), Err(Error::PublisherDenied)));
    assert!(
        host.router(id(1))
            .unwrap()
            .declarations()
            .publisher(publication)
            .is_none()
    );
    allowed.send_replace(true);
    let packet = |n: u32| {
        FabricPacket::new(
            Header {
                position: n.into(),
                profile: Profile::Opus,
                marker: true,
                timestamp: n,
            },
            &[],
            b"voice".as_slice(),
        )
        .unwrap()
        .copy_payload()
    };
    let retired = register().unwrap();
    let old = retired.registration().clone();
    pulsebeam_runtime::time::sleep(MAX_AGE).await;
    retired.offer(packet(1), Instant::now()).unwrap();
    host.submit(1, Input::Unpublish(old), |_, _| {}).unwrap();
    assert_eq!(
        retired.offer(packet(1), Instant::now()),
        Err(Refusal::Inactive)
    );
    let subscribe = || {
        host.submit(
            1,
            Input::Acquire(
                NonZeroU64::MIN,
                Grant::subscribe(
                    Selector::new("allowed".into(), "voice".into(), Some(publication)).unwrap(),
                    pulsebeam_core::identity::ConnectionId::new().into(),
                    1,
                    |_| true,
                ),
            ),
            |_, _| {},
        )
        .unwrap();
    };
    subscribe();
    let mut replacement = None;
    let interrupted = host
        .publish(id(1), authority(), |owner, event| {
            use crate::cluster::fabric::{edge::Change, routing::Output};
            if let Event::Control(Output::Local(Change::Available(_))) = event {
                let first = host
                    .router(id(owner))
                    .unwrap()
                    .declarations()
                    .publisher(publication)
                    .unwrap();
                host.submit(owner, Input::Unpublish(first), |_, _| {})
                    .unwrap();
                replacement = Some(register().unwrap());
            }
        })
        .unwrap();
    let port = replacement.unwrap();
    assert_eq!(
        interrupted.offer(packet(2), Instant::now()),
        Err(Refusal::Inactive)
    );
    assert_eq!(
        port.offer_datagram(2u32.into(), b"wrong profile", Instant::now()),
        Err(Refusal::Inactive)
    );
    let age = MAX_AGE - Duration::from_millis(1);
    port.offer(packet(2), Instant::now() - age).unwrap();
    pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
    // No time passes between the offer, reinstallation and duplicate.
    port.offer(packet(3), Instant::now()).unwrap();
    host.submit(1, Input::Release(NonZeroU64::MIN), |_, _| {})
        .unwrap();
    subscribe();
    for n in 3..=7 {
        port.offer(packet(n), Instant::now()).unwrap();
    }
    assert_eq!(port.offer(packet(9), Instant::now()), Err(Refusal::Full));
    let stop = CancellationToken::new();
    let mut delivered = Vec::new();
    let driver = host.run(stop.clone(), |_, event| {
        let Event::Delivery(_, packet) = event else {
            panic!("{event:?}")
        };
        delivered.push(packet.header().timestamp);
        if packet.header().timestamp == 6 {
            allowed.send_replace(false);
        }
    });
    let (result, ()) = pulsebeam_runtime::join!(driver, async {
        pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        stop.cancel();
    });
    result.unwrap();
    assert_eq!(delivered, [4, 5, 6]);
    allowed.send_replace(true);
    assert_eq!(
        port.offer(packet(9), Instant::now()),
        Err(Refusal::Inactive)
    );
    drop(allowed);
}

#[test]
fn shared_egress_reserves_the_sum_across_gateway_routers() {
    let (mut config, _) = manifest();
    let (neighbor, _) = router(NodeId::new(), 4, 2);
    config.routers.push(neighbor);
    let mut link = config.links[0];
    link.ends[0].router = id(3);
    link.ends[1].router = id(4);
    for end in &mut link.ends {
        end.tcp.set_port(end.tcp.port() + 10);
        end.udp_port = NonZeroU16::new(end.udp_port.get() + 10).unwrap();
    }
    config.links.push(link);
    assert!(config.clone().validate().is_err());
    let both = NonZeroU64::new(200_000_000).unwrap();
    config.links[1].ends[0].qualified_bps = both;
    assert!(config.clone().validate().is_err());
    config.links[0].ends[1].qualified_bps = both;
    assert!(config.validate().is_ok());
}

#[test]
fn ordered_queue_fits_the_largest_regional_replay_before_the_first_write() {
    let (mut config, _) = manifest();
    assert_eq!(
        config.clone().validate().unwrap().ordered_limit.get(),
        2 + 4 + 2
    );
    config.interests = NonZeroUsize::new(65_531).unwrap();
    assert_eq!(
        config.clone().validate().unwrap().ordered_limit,
        NonZeroU16::MAX
    );
    config.declarations = NonZeroUsize::new(3).unwrap();
    assert!(config.clone().validate().is_err());
    config.declarations = NonZeroUsize::MAX;
    assert!(config.validate().is_err());
}

#[test]
fn invalid_rosters_and_underprovisioned_paths_fail_before_use() {
    let (config, _) = manifest();
    let reject = |change: fn(&mut Manifest)| {
        let mut candidate = config.clone();
        change(&mut candidate);
        assert!(candidate.validate().is_err());
    };
    reject(|c| c.ceiling = 511);
    reject(|c| c.namespaces.clear());
    reject(|c| c.namespaces.push("allowed".into()));
    reject(|c| c.routers[2].id = id(1));
    reject(|c| c.routers[2].edge = true);
    reject(|c| c.routers[1].name = "other.test".into());
    reject(|c| c.routers[1].certificate_der = c.routers[0].certificate_der.clone());
    reject(|c| c.routers[2].member = NodeId::new());
    reject(|c| c.gateways.clear());
    reject(|c| c.gateways.push(c.gateways[0]));
    reject(|c| c.links[0].ends[1].router = id(3));
    reject(|c| c.links[0].ends[1].tcp = c.links[0].ends[0].tcp);
    reject(|c| c.links[0].ends[1].udp_port = c.links[0].ends[0].udp_port);
    reject(|c| c.links[0].ends[1].qualified_payload = 1231);
    reject(|c| c.links[0].ends[0].qualified_bps = c.normal_bps);
    reject(|c| c.links[0].session_bps = c.normal_bps);
    reject(|c| c.links[0].feedback_age_ms = c.links[0].feedback_ms);
    reject(|c| c.links[0].reorder_ms = Some(c.links[0].feedback_age_ms));
    reject(|c| {
        c.failover_bps = c.normal_bps;
        c.links[0].session_bps = c.normal_bps;
    });
    reject(|c| c.links[0].idle_ms = c.links[0].silence_ms);
    reject(|c| c.links[0].epoch_ssrcs = NonZeroUsize::MIN);
    reject(|c| c.links[0].epoch_ssrcs = NonZeroUsize::new(64).unwrap());
}

#[test]
fn transit_scope_is_checked_before_local_or_handoff_installation() {
    let (config, _) = manifest();
    let host = config.routers[2].member;
    let plan = config.validate().unwrap();
    let mut router = plan.start(id(3), host, NonZeroU64::MIN).unwrap();
    let selector = Selector::new("Allowed".into(), "**".into(), None).unwrap();
    let grant = Grant::observe(selector, |_| true);
    assert!(matches!(
        router.apply(Input::Acquire(NonZeroU64::MIN, grant)),
        Err(Error::UnauthorizedNamespace)
    ));
    let publication = PublicationId::mint();
    assert!(matches!(
        router.apply(Input::Publish {
            id: publication,
            namespace: "other".into(),
            key: "x".into(),
            profile: Profile::Opus
        }),
        Err(Error::UnauthorizedNamespace)
    ));
    let _ = router.apply(Input::Attachments(vec![u64::MAX])).unwrap();
    let key = router.handoff(u64::MAX).unwrap();
    let interest = super::super::Interest {
        owner: u64::MAX,
        namespace_id: "other".into(),
        expression: "**".into(),
        present: true,
        ..Default::default()
    };
    assert!(matches!(
        router.apply(Input::Handoff(
            key,
            super::super::routing::Handoff::Interest(interest)
        )),
        Err(Error::UnauthorizedNamespace)
    ));
    let _ = router
        .apply(Input::Publish {
            id: publication,
            namespace: "allowed".into(),
            key: "x".into(),
            profile: Profile::Opus,
        })
        .unwrap();
    assert!(router.declarations().supply(publication).is_none());
}
