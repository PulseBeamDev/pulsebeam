use std::time::Duration;

use pulsebeam_core::{
    fabric::{Header, OwnedPacket, Profile},
    identity::NodeId,
};
use pulsebeam_link::{
    LinkTime, NetworkPeer,
    wan::{self, LocalIdentity},
};

use crate::route::fabric::local::Emission;
use crate::{
    entity::{ConnectionId, ProjectId, RoomId, TrackKind},
    route::RouteId,
    shard_update::PublisherAnchor,
};

use super::*;
use crate::id::ShardId;
use pulsebeam_runtime::rt::ManagedService;

impl WanSourceWindow {
    pub(in crate::control) fn export_fixture(
        self,
        tx: wan_host::WanTx,
        packet: OwnedPacket,
    ) -> Option<(
        crate::fabric::PublicationActor,
        crate::fabric::Publisher,
        ManagedService<crate::fabric::Driver>,
    )> {
        let (_, origin, driver) = crate::fabric::Control::fixture(self.publisher.publication);
        let publisher = origin.create_publisher(
            self.publisher.emission,
            Some(self.publisher.incarnation),
            None,
            pulsebeam_core::fabric::MAX_GCM_RTP_BYTES,
            None,
            None,
        )?;
        let mut outgoing = ManagedService::without_socket(driver);
        let (install, mut receipt) = oneshot::channel();
        let primary = crate::fabric::Packet::local(packet, self.window_start, Instant::now());
        assert!(!tx.accepts_live(Instant::now(), &primary));
        publisher.source().export(tx, install);
        crate::fabric::turn(&mut outgoing);
        assert!(matches!(receipt.try_recv(), Ok(true)));
        publisher.publish(primary.into());
        crate::fabric::turn(&mut outgoing);
        Some((origin, publisher, outgoing))
    }
}

impl Links {
    pub(in crate::control) fn wan_receive_pending_for_test(&self, peer: NetworkId) -> bool {
        self.wan.get(&peer).is_some_and(|peer| {
            peer.receives
                .values()
                .any(|receive| receive.pending.is_some())
        })
    }
}

fn member() -> Member {
    Member {
        node: NodeId::new(),
        generation: NonZeroU64::MIN,
    }
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn border_media_network_cannot_back_an_ownership_session() {
    let origin = Instant::now();
    let control = LinkControl::new(|| LinkTime::from_nanos(0)).unwrap();
    let mut links = Links::new(control, Vec::new(), origin);
    let (_host, provisioner) = wan_host::Service::bind("[::1]:0".parse().unwrap(), origin, None)
        .await
        .unwrap();
    let network = links.reserve_wan_peer().unwrap();
    let boot = member();
    let remote = LocalIdentity::generate().unwrap();
    let peer = NetworkPeer {
        endpoint: "[::1]:9".parse().unwrap(),
        expected_peer: remote.fingerprint(),
        credential: LocalIdentity::generate().unwrap(),
        role: wan::Role::Client,
    };
    links
        .attach_wan_host(
            provisioner
                .open_media(peer, network, NonZeroU64::MIN)
                .unwrap(),
            boot,
            Carriage::Border,
        )
        .unwrap();
    assert!(links.is_wan_peer(network));
    assert!(!links.accepts_ownership(network, boot));
    assert!(links.wan_offers(network).is_empty());
}

#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn wan_host_receives_only_controller_scoped_commits_and_fences_on_peer_close() {
    let origin = Instant::now();
    let mut control = LinkControl::new(move || {
        LinkTime::from_nanos(u64::try_from(origin.elapsed().as_nanos()).unwrap())
    })
    .unwrap();
    let (port, mut mailbox) = control.create_port().unwrap();
    let mut links = Links::new(control, vec![port], origin);
    let address = "127.0.0.1:0".parse().unwrap();
    let (sender_host, sender) = wan_host::Service::bind(address, origin, None)
        .await
        .unwrap();
    let (receiver_host, provisioner) = wan_host::Service::bind(address, origin, None)
        .await
        .unwrap();
    let left = LocalIdentity::generate().unwrap();
    let right = LocalIdentity::generate().unwrap();
    let outbound = NetworkPeer {
        endpoint: receiver_host.local_addr(),
        expected_peer: right.fingerprint(),
        credential: left.clone(),
        role: wan::Role::Client,
    };
    let inbound = NetworkPeer {
        endpoint: sender_host.local_addr(),
        expected_peer: left.fingerprint(),
        credential: right,
        role: wan::Role::Server,
    };
    let (sender_boot, receiver_member) = (member(), member());
    let initiate = |links: &mut Links| {
        let left = links.reserve_wan_peer().unwrap();
        let right = links.reserve_wan_peer().unwrap();
        let (sender_commands, sender_lane) = sender
            .open(outbound.clone(), left, NonZeroU64::MIN, origin)
            .unwrap();
        let (commands, receiver_lane) = provisioner
            .open(inbound.clone(), right, NonZeroU64::MIN, origin)
            .unwrap();
        links
            .attach_wan_host(sender_commands, receiver_member, Carriage::Ownership)
            .unwrap();
        links
            .attach_wan_host(commands, sender_boot, Carriage::Ownership)
            .unwrap();
        (left, sender_lane, right, receiver_lane)
    };
    let (sender_peer, sender_lane, peer, mut receiver_lane) = initiate(&mut links);
    assert!(links.accepts_ownership(peer, sender_boot));
    assert!(!links.accepts_ownership(peer, receiver_member));
    let other_boot = Member {
        generation: NonZeroU64::new(2).unwrap(),
        ..sender_boot
    };
    assert!(!links.accepts_ownership(peer, other_boot));
    let refused = links.reserve_wan_peer().unwrap();
    assert!(matches!(
        sender.open(outbound.clone(), refused, NonZeroU64::MIN, origin),
        Err(pulsebeam_link::LinkError::Capacity)
    ));
    assert!(!links.is_wan_peer(refused));
    links.close_peer(refused);
    let shutdown = pulsebeam_runtime::sync::CancellationToken::new();
    let sender_task = pulsebeam_runtime::task::spawn(sender_host.run(shutdown.child_token()));
    let receiver_task = pulsebeam_runtime::task::spawn(receiver_host.run(shutdown.child_token()));
    let timeout = Duration::from_secs(2);
    pulsebeam_runtime::time::timeout(timeout, async {
        while !sender_lane.is_ready() || !receiver_lane.is_ready() {
            pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    let frame = Box::<[u8]>::from([1, 0x0b, 12]);
    sender_lane
        .try_send(
            frame.clone(),
            pulsebeam_link::LinkTime::from_nanos(u64::MAX),
        )
        .unwrap();
    assert_eq!(
        pulsebeam_runtime::time::timeout(timeout, receiver_lane.recv())
            .await
            .unwrap(),
        Some(frame)
    );
    pulsebeam_runtime::time::timeout(timeout, async {
        for id in [sender_peer, peer] {
            let host = &links.wan[&id].commands;
            while !host.check_lease().unwrap().await.unwrap() {
                pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
            }
        }
    })
    .await
    .unwrap();
    let now = Instant::now();
    let room = ProjectRoomKey {
        project: ProjectId::from_bytes([1; 16]),
        room: RoomId::new("wan").unwrap(),
    };
    let receiver = ConnectionId::from_bytes([7; 16]);
    let publication = receiver.fixture_publication(TrackKind::Data, "wan");
    let address = NodeRouteAddress::new(RouteId::new(ShardId::new(0), 1), 1);
    let (committed, receipt) = oneshot::channel();
    links.install_after(
        address,
        publication,
        RouteScope {
            room,
            ingress: peer,
        },
        receipt,
    );
    let start = (1 << 34) | 0x18000;
    let source = WanSourceWindow {
        room,
        publisher: PublisherAnchor {
            publication,
            connection: receiver,
            incarnation: NonZeroU64::MIN,
            emission: Emission::opaque(pulsebeam_proto::state::DataTrack {
                clock_rate: 48_000,
                ..Default::default()
            })
            .unwrap(),
        },
        sequence_anchor: 0,
        window_start: start,
        timing: None,
        ladder: None,
        origin: None,
        lineage: None,
        offer_cut: None,
    };
    let spec = || WanLiveReceiveSpec {
        peer,
        source,
        addresses: vec![address],
        canonical_ingress: peer,
        path: ReceivePath::Provisioned(None),
        ordered: true,
        expires: now + Duration::from_secs(2),
    };
    assert!(matches!(
        links.stage_wan_live_receive(now, spec(), |_, _| panic!("uncommitted route")),
        Err(BindError::Closed)
    ));
    committed.send(()).unwrap();
    let mut unknown = spec();
    unknown
        .addresses
        .push(NodeRouteAddress::new(RouteId::new(ShardId::new(0), 999), 1));
    assert!(matches!(
        links.stage_wan_live_receive(now, unknown, |_, _| panic!("partial receive installed")),
        Err(BindError::Closed)
    ));
    let mut wrong_ingress = spec();
    wrong_ingress.canonical_ingress = sender_peer;
    assert!(matches!(
        links.stage_wan_live_receive(now, wrong_ingress, |_, _| panic!("wrong ingress")),
        Err(BindError::Closed)
    ));
    for wrong_room in [
        ProjectRoomKey {
            project: ProjectId::from_bytes([2; 16]),
            ..room
        },
        ProjectRoomKey {
            room: RoomId::new("other-wan").unwrap(),
            ..room
        },
    ] {
        let mut wrong_scope = spec();
        wrong_scope.source.room = wrong_room;
        assert!(matches!(
            links.stage_wan_live_receive(now, wrong_scope, |_, _| panic!("wrong room scope")),
            Err(BindError::Closed)
        ));
    }
    let mut fabric = crate::fabric::Control::new();
    let mut spawned = fabric.capture_publication_actor();
    links.publications.push(fabric.clone());
    let mut gate = None;
    let live_window = links
        .stage_wan_live_receive(now, spec(), |child, cutoff| {
            let (installed, receipt) = oneshot::channel();
            gate = Some((installed, child, cutoff.cutoff));
            receipt
        })
        .unwrap();
    pulsebeam_runtime::task::yield_now().await;
    assert!(links.wan_offers(peer).is_empty());
    let mut live_import = ManagedService::without_socket(spawned.try_recv().unwrap());
    let (installed, child, live_cutoff) = gate.unwrap();
    installed.send(Some(child)).unwrap();
    let offers = pulsebeam_runtime::time::timeout(timeout, async {
        loop {
            let offers = links.wan_offers(peer);
            if !offers.is_empty() {
                break offers;
            }
            pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    let alias = offers[0].rtx.expect("Ordered alias");
    assert_ne!(alias, live_window.ssrc());
    assert_eq!(
        offers.as_ref(),
        &[WanLiveRouteAck {
            room,
            publication,
            incarnation: child.input.incarnation,
            sequence_anchor: 0,
            offer_cut: None,
            rtx: Some(alias),
            window: live_window
        }]
    );
    assert_eq!(child.input.window, live_window);
    assert_eq!(live_window.start(), start);
    let ack = offers[0];
    let deadline = now + Duration::from_secs(2);
    let publish = PublisherSendSpec {
        source,
        ack,
        expires: deadline,
        protected_wire_bps: None,
    };
    assert!(matches!(
        links.stage_wan_publisher_transport(
            sender_peer,
            PublisherSendSpec {
                ack: WanLiveRouteAck {
                    sequence_anchor: 1 << 32,
                    ..ack
                },
                ..publish
            },
            now,
        ),
        Err(BindError::Closed)
    ));
    assert!(matches!(
        links.stage_wan_publisher_transport(
            sender_peer,
            PublisherSendSpec {
                expires: now,
                ..publish
            },
            now
        ),
        Err(BindError::Closed)
    ));
    let (send_cutoff, mut pending) = links
        .stage_wan_publisher_transport(sender_peer, publish, now)
        .unwrap();
    let tx = pulsebeam_runtime::time::timeout(timeout, async {
        loop {
            if let Poll::Ready(tx) = pending.poll() {
                break tx.unwrap();
            }
            pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    let extended = deadline + Duration::from_secs(1);
    assert!(tx.renew(now, extended));
    assert_eq!(tx.expires(), extended);
    let packet = OwnedPacket::new(
        Header {
            profile: Profile::Opaque,
            marker: true,
            sequence: 0x18000,
            timestamp: 0,
        },
        &[],
        vec![0; 64].into(),
    )
    .unwrap();
    let _first = source.export_fixture(tx.clone(), packet.clone()).unwrap();
    assert!(
        pulsebeam_runtime::time::timeout(timeout, mailbox.readable())
            .await
            .unwrap()
    );
    let mut frames = Vec::new();
    assert_eq!(mailbox.try_recv_batch(&mut frames, 1), 1);
    assert!(
        matches!(frames.pop().unwrap().packet, ShardFrame::FabricWanImage(image)
        if image.parent().is_some_and(|p| p.ingress == child.input.ingress && p.window == live_window)
            && image.position == start && image.image.same_content(&packet))
    );

    // The original reached this ingress, but a downstream consumer missed
    // it. Request it on the exact live parent without a shard repair writer.
    links.wan[&peer]
        .commands
        .upstream(
            child.input,
            live_cutoff.clone(),
            pulsebeam_link::wan::LiveDeadline::new(deadline.into_std()),
        )
        .request(start, deadline, &send_cutoff);
    assert!(
        pulsebeam_runtime::time::timeout(timeout, mailbox.readable())
            .await
            .unwrap()
    );
    assert_eq!(mailbox.try_recv_batch(&mut frames, 1), 1);
    let ShardFrame::FabricWanImage(repaired) = frames.pop().unwrap().packet else {
        panic!("media expected");
    };
    assert_eq!(repaired.position, start);
    assert_eq!(repaired.parent().unwrap().ingress, child.input.ingress);
    assert_eq!(repaired.parent().unwrap().window, live_window);
    assert!(repaired.image.same_content(&packet));

    assert!(live_cutoff.is_live());

    let relay_window = Window::new(
        live_window.profile(),
        start,
        live_window.forms(),
        NonZeroU32::new(90).unwrap(),
        live_window.emission(),
    )
    .unwrap();
    let relay_ack = WanLiveRouteAck {
        window: relay_window,
        rtx: NonZeroU32::new(91),
        ..ack
    };
    let now = Instant::now();
    assert!(matches!(
        links.stage_wan_relay_transport(
            peer,
            child.input,
            relay_ack,
            deadline,
            wan_host::SendPolicy::Fixed,
            now
        ),
        Err(BindError::Closed)
    ));
    assert!(matches!(
        links.stage_wan_relay_transport(
            sender_peer,
            child.input,
            WanLiveRouteAck {
                sequence_anchor: 1,
                ..relay_ack
            },
            deadline,
            wan_host::SendPolicy::Fixed,
            now
        ),
        Err(BindError::Closed)
    ));
    let (_, mut relay_pending, relay_source) = links
        .stage_wan_relay_transport(
            sender_peer,
            child.input,
            relay_ack,
            deadline,
            wan_host::SendPolicy::Fixed,
            now,
        )
        .unwrap();
    let relay_tx = pulsebeam_runtime::time::timeout(timeout, async {
        loop {
            if let Poll::Ready(tx) = relay_pending.poll() {
                break tx.unwrap();
            }
            pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    let (report, mut receipt) = oneshot::channel();
    assert!(!relay_tx.accepts_live(Instant::now(), &repaired));
    relay_source.export(relay_tx.clone(), report);
    crate::fabric::turn(&mut live_import);
    assert!(receipt.try_recv().unwrap());
    assert!(relay_tx.accepts_live(Instant::now(), &repaired));
    assert!(relay_tx.is_live());
    let retired_label = [live_window.ssrc().get().to_be_bytes()];
    assert!(!links.accept_wan_retirements(sender_peer, &retired_label));
    assert!(relay_tx.is_live());
    let renewed = deadline + Duration::from_secs(3);
    links.retain_wan_live_receives(peer, now, renewed, |current, repair, _, _| {
        current == source && repair
    });
    assert_eq!(
        links.wan[&peer].receives[&live_window.ssrc()].expires(),
        renewed
    );
    assert!(live_cutoff.is_live());
    links.retain_wan_live_receives(peer, now, renewed, |current, repair, ingress, children| {
        assert_eq!(current, source);
        assert!(repair);
        assert_eq!(ingress, peer);
        assert_eq!(children, [child.destination]);
        false
    });
    assert!(!live_cutoff.is_live());
    assert!(!relay_tx.is_live());
    assert!(!relay_tx.accepts_live(Instant::now(), &repaired));

    let (origin, sender, other_relay) = (member(), sender_boot, member());
    let routed_source = WanSourceWindow {
        origin: Some(origin),
        ..source
    };
    let mut routed = spec();
    routed.source = routed_source;
    let stream = |member| RegionalStream {
        member,
        stream: NonZeroU64::MIN,
    };
    routed.path = ReceivePath::Routed(stream(other_boot));
    assert!(matches!(
        links.stage_wan_live_receive(now, routed, |_, _| panic!("stale boot installed")),
        Err(BindError::Closed)
    ));
    let mut routed = spec();
    routed.source = routed_source;
    routed.path = ReceivePath::Routed(stream(sender));
    let now = Instant::now();
    let routed_expires = now + timeout;
    routed.expires = routed_expires;
    let mut gate = None;
    let routed_window = links
        .stage_wan_live_receive(now, routed, |child, cutoff| {
            let (installed, receipt) = oneshot::channel();
            gate = Some((installed, child, cutoff.cutoff));
            receipt
        })
        .unwrap();
    let _routed_import = spawned.try_recv().unwrap();
    let (installed, routed_child, routed_cutoff) = gate.unwrap();
    links.reap();
    assert!(links.routed_input(peer, routed_window, now).is_none());
    installed.send(Some(routed_child)).unwrap();
    let routed_ack = pulsebeam_runtime::time::timeout(timeout, async {
        loop {
            links.reap();
            if let Some(route) = links.routed_input(peer, routed_window, Instant::now()) {
                break route.ack();
            }
            pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    let routed_alias = routed_ack.rtx.expect("routed Ordered alias");
    assert_ne!(routed_alias, routed_window.ssrc());
    assert_ne!(routed_alias, alias);
    assert_eq!(
        routed_ack,
        WanLiveRouteAck {
            window: routed_window,
            rtx: Some(routed_alias),
            ..ack
        }
    );
    assert!(
        links
            .routed_input(sender_peer, routed_window, now)
            .is_none()
    );
    assert!(links.routed_input(peer, live_window, now).is_none());
    let path = Lineage::root(origin.node).extend(sender.node).unwrap();
    let competing = Lineage::root(origin.node)
        .extend(other_relay.node)
        .unwrap()
        .extend(sender.node)
        .unwrap();
    let cycle = Lineage::root(origin.node)
        .extend(receiver_member.node)
        .unwrap()
        .extend(sender.node)
        .unwrap();
    let label = routed_window.ssrc();
    let stale = RegionalStream {
        member: sender,
        stream: NonZeroU64::new(2).unwrap(),
    };
    links.retire_routed_label(peer, label, stale);
    assert!(routed_cutoff.is_live());
    for (network, from, lineage) in [
        (sender_peer, stream(sender), path),
        (peer, stream(other_relay), competing),
        (peer, stale, competing),
        (peer, stream(sender), cycle),
    ] {
        links.bind_routed_wan_lineage(network, label, from, receiver_member, lineage, now);
    }
    assert!(
        links
            .routed_input(peer, routed_window, now)
            .and_then(|input| input.transit(routed_source))
            .is_none()
    );
    for announced in [path, competing] {
        links.bind_routed_wan_lineage(peer, label, stream(sender), receiver_member, announced, now);
        assert_eq!(
            links
                .routed_input(peer, routed_window, now)
                .and_then(|input| input.transit(routed_source)),
            Some((routed_child.input, routed_expires, path))
        );
    }
    assert!(
        links
            .routed_input(peer, live_window, now)
            .and_then(|input| input.transit(source))
            .is_none()
    );
    links.retire_routed_wan_receive(peer, live_window);
    assert!(routed_cutoff.is_live());
    for _ in 0..2 {
        links.retire_routed_label(peer, label, stream(sender));
        assert!(!routed_cutoff.is_live());
        assert!(links.routed_input(peer, routed_window, now).is_none());
        assert!(
            links
                .routed_input(peer, routed_window, now)
                .and_then(|input| input.transit(source))
                .is_none()
        );
    }

    use crate::route::fabric::subscriber::{Interests, Target};

    let mut replacement = spec();
    replacement.ordered = false;
    replacement.source.publisher.emission.service = pulsebeam_core::fabric::PacketService::LowDelay;

    replacement.source.publisher.publication =
        receiver.fixture_publication(TrackKind::Data, "replacement");
    replacement.source.publisher.incarnation = NonZeroU64::new(2).unwrap();
    replacement.addresses = vec![NodeRouteAddress::new(RouteId::new(ShardId::new(0), 2), 1)];
    let replacement_source = replacement.source;
    let (committed, receipt) = oneshot::channel();
    links.install_after(
        replacement.addresses[0],
        replacement_source.publisher.publication,
        RouteScope {
            room,
            ingress: peer,
        },
        receipt,
    );
    committed.send(()).unwrap();
    let mut imported = None;
    let replacement_window = links
        .stage_wan_live_receive(now, replacement, |child, binding| {
            imported = Some(binding.source);
            let (installed, receipt) = oneshot::channel();
            installed.send(Some(child)).unwrap();
            receipt
        })
        .unwrap();
    assert_ne!(replacement_window.ssrc(), live_window.ssrc());
    let imported = imported.unwrap();
    assert_eq!(
        imported.data_incarnation(),
        Some(replacement_source.publisher.incarnation)
    );
    let target = Target {
        connection: receiver,
        receiver: Some(7),
    };
    let mut interests = Interests::default();
    let grant = interests
        .replace(replacement_source.publisher.publication, &[target].into())
        .opened
        .pop()
        .unwrap();
    let (sink, mut viewer) = fabric.subscriber(receiver, None).unwrap();
    let authority = fabric.try_install(&imported, &sink, grant).unwrap();
    let mut service = ManagedService::without_socket(spawned.try_recv().unwrap());
    crate::fabric::turn(&mut service);
    assert!(authority.is_live());
    let replacement_ack = pulsebeam_runtime::time::timeout(timeout, async {
        loop {
            if let [ack] = links.wan_offers(peer).as_ref() {
                break *ack;
            }
            pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(replacement_ack.window, replacement_window);
    assert!(!links.accept_wan_retirements(peer, &retired_label));
    let (_, mut flight) = links
        .stage_wan_publisher_transport(
            sender_peer,
            PublisherSendSpec {
                source: replacement_source,
                ack: replacement_ack,
                ..publish
            },
            now,
        )
        .unwrap();
    let replacement_tx = pulsebeam_runtime::time::timeout(timeout, async {
        loop {
            if let Poll::Ready(tx) = flight.poll() {
                break tx.unwrap();
            }
            pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert!(sender_lane.is_ready() && receiver_lane.is_ready());
    let old_packet = OwnedPacket::new(
        Header {
            sequence: packet.header().sequence + 1,
            ..packet.header()
        },
        &[],
        vec![0; 64].into(),
    )
    .unwrap();
    assert!(tx.try_send(Instant::now(), deadline, start + 1, old_packet));
    let opaque = OwnedPacket::new(
        packet.header(),
        &[],
        std::sync::Arc::from(&b"arbitrary bytes"[..]),
    )
    .unwrap();
    let _replacement = replacement_source
        .export_fixture(replacement_tx, opaque.clone())
        .unwrap();
    assert!(
        pulsebeam_runtime::time::timeout(timeout, mailbox.readable())
            .await
            .unwrap()
    );
    assert_eq!(mailbox.try_recv_batch(&mut frames, 2), 1);
    let ShardFrame::FabricWanImage(image) = frames.pop().unwrap().packet else {
        panic!("expected an authenticated primary");
    };
    assert_eq!(image.parent().unwrap().window, replacement_window);
    assert_eq!(image.position, start);
    crate::fabric::turn(&mut service);
    let held = viewer.try_receive().unwrap();
    assert!(std::sync::Arc::ptr_eq(&held.packet, &image));
    assert!(held.packet.image.same_content(&opaque));
    assert!(held.packet.live(Instant::now()));
    assert!(viewer.try_receive().is_none());
    links.close_peer(peer);
    assert!(!held.packet.live(Instant::now()));
    assert!(!relay_tx.try_send(Instant::now(), deadline, start, packet));
    assert!(links.wan_offers(peer).is_empty());
    assert!(!live_cutoff.is_live());
    links.close_peer(sender_peer);
    assert!(!send_cutoff.is_live());
    assert!(!tx.renew(Instant::now(), extended + Duration::from_secs(1)));
    pulsebeam_runtime::time::timeout(timeout, async {
        while !sender_lane.is_closed() || !receiver_lane.is_closed() {
            pulsebeam_runtime::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let (_sender_commands, sender_lane, replacement, receiver_lane) = initiate(&mut links);
    assert_ne!(replacement, peer);
    pulsebeam_runtime::time::timeout(timeout, async {
        while !sender_lane.is_ready() || !receiver_lane.is_ready() {
            pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert!(!live_cutoff.is_live());
    shutdown.cancel();
    sender_task.await.unwrap().unwrap();
    receiver_task.await.unwrap().unwrap();
}
