use std::{task::Poll, time::Duration};

use pulsebeam_core::{
    fabric::{
        OwnedPacket,
        canonical::{Budget, Dependencies, Position, Repair},
        media_source::NativeSource,
    },
    identity::NodeId,
};
use pulsebeam_link::{
    NetworkPeer,
    wan::{self, LocalIdentity},
};

use crate::fabric::Emission;
use crate::{
    entity::{ConnectionId, ProjectId, RoomId, TrackKind},
    fabric::PublisherAnchor,
};

use super::*;
use pulsebeam_runtime::rt::ManagedService;

impl WanSource {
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
        let publisher = origin.publisher(self.publisher.emission, None)?;
        let mut outgoing = ManagedService::without_socket(driver);
        let (install, mut receipt) = oneshot::channel();
        let position = packet.header().position.get();
        let primary = crate::fabric::Packet::local(packet, position, Instant::now());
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
    let control = LinkControl::new().unwrap();
    let mut links = Links::new(control, origin);
    let (_host, provisioner) = wan_host::Service::bind(
        "[::1]:0".parse().unwrap(),
        origin,
        None,
        crate::fabric::Control::new(),
    )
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
    let control = LinkControl::new().unwrap();
    let mut links = Links::new(control, origin);
    let address = "127.0.0.1:0".parse().unwrap();
    let (sender_host, sender) =
        wan_host::Service::bind(address, origin, None, crate::fabric::Control::new())
            .await
            .unwrap();
    let mut fabric = crate::fabric::Control::new();
    let mut spawned = fabric.capture_publication_actor();
    let (receiver_host, provisioner) =
        wan_host::Service::bind(address, origin, None, fabric.clone())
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
    let sender_task =
        pulsebeam_runtime::task::spawn(sender_host.activate(shutdown.child_token()).unwrap());
    let receiver_task =
        pulsebeam_runtime::task::spawn(receiver_host.activate(shutdown.child_token()).unwrap());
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
    let publication = crate::entity::fixture_publication(receiver, TrackKind::Data, "wan");
    let scope = ImportScope {
        room,
        publication,
        publisher: receiver,
        ingress: peer,
    };
    let start = (1 << 34) | 0x18000;
    let source = WanSource {
        room,
        publisher: PublisherAnchor {
            publication,
            connection: receiver,
            incarnation: NonZeroU64::MIN,
            emission: Emission::opaque(pulsebeam_proto::state::DataTrack {
                clock_rate: 90_000,
                ..Default::default()
            })
            .unwrap(),
        },
        sequence_anchor: start,
        timing: None,
        ladder: None,
        origin: None,
        lineage: None,
        offer_cut: None,
    };
    let spec = || WanLiveReceiveSpec {
        peer,
        source,
        canonical_ingress: peer,
        path: ReceivePath::Provisioned(None),
        expires: now + Duration::from_secs(2),
    };
    assert!(matches!(
        links.stage_wan_live_receive(now, spec(), None),
        Err(BindError::Closed)
    ));
    let mut unknown = spec();
    unknown.source.publisher.connection = ConnectionId::new();
    assert!(matches!(
        links.stage_wan_live_receive(now, unknown, Some(scope)),
        Err(BindError::Closed)
    ));
    let mut wrong_ingress = spec();
    wrong_ingress.canonical_ingress = sender_peer;
    assert!(matches!(
        links.stage_wan_live_receive(now, wrong_ingress, Some(scope)),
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
            links.stage_wan_live_receive(now, wrong_scope, Some(scope)),
            Err(BindError::Closed)
        ));
    }
    let abandoned = links
        .stage_wan_live_receive(now, spec(), Some(scope))
        .unwrap();
    let abandoned_cutoff = links.wan[&peer].receives[&abandoned.media_binding.ssrc()]
        .cutoff
        .clone();
    links.withdraw_import(scope);
    assert!(!abandoned_cutoff.is_live());
    assert!(links.imported_source(publication, now).is_none());
    let _abandoned_actor = spawned.try_recv().unwrap();
    let live_binding = links
        .stage_wan_live_receive(now, spec(), Some(scope))
        .unwrap()
        .media_binding;
    let mut live_import = spawned.try_recv().unwrap();
    let staged = &links.wan[&peer].receives[&live_binding.ssrc()];
    let (input, live_cutoff) = staged.publication_input().unwrap();
    assert!(staged.pending.is_some());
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
    let alias = offers[0].rtx;
    assert_ne!(alias, live_binding.ssrc());
    assert_eq!(
        offers.as_ref(),
        &[WanLiveRouteAck {
            room,
            publication,
            incarnation: input.incarnation,
            sequence_anchor: start,
            offer_cut: None,
            rtx: alias,
            media_binding: live_binding
        }]
    );
    assert_eq!(input.media_binding, live_binding);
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
    use pulsebeam_runtime::rand::RngCore;
    let producer = || {
        NativeSource::datagrams(
            Position::new(start).unwrap(),
            Budget::MAX,
            Repair::Optional,
            now.into_std(),
            pulsebeam_runtime::rand::os_rng().next_u32(),
        )
    };
    let mut first = producer();
    assert!(
        first
            .admit_datagram(now.into_std(), Dependencies::NONE, vec![0; 1193].into())
            .is_err()
    );
    let (packet, _) = first
        .admit_datagram(now.into_std(), Dependencies::NONE, vec![0; 64].into())
        .unwrap();
    let _first = source.export_fixture(tx.clone(), packet.clone()).unwrap();
    let image = pulsebeam_runtime::time::timeout(timeout, live_import.next_import())
        .await
        .unwrap();
    assert!(
        image
            .parent()
            .is_some_and(|p| p.ingress == input.ingress && p.media_binding == live_binding)
    );
    assert_eq!(image.position, start);
    assert!(image.image.same_content(&packet));

    assert!(live_cutoff.is_live());

    let relay_binding = MediaBinding::new(
        live_binding.profile(),
        live_binding.forms(),
        NonZeroU32::new(90).unwrap(),
        live_binding.emission(),
    )
    .unwrap();
    let relay_ack = WanLiveRouteAck {
        media_binding: relay_binding,
        rtx: NonZeroU32::new(91).unwrap(),
        ..ack
    };
    let now = Instant::now();
    assert!(matches!(
        links.stage_wan_relay_transport(
            peer,
            input,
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
            input,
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
            input,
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
    assert!(!relay_tx.accepts_live(Instant::now(), &image));
    relay_source.export(relay_tx.clone(), report);
    live_import.apply_changes();
    assert!(receipt.try_recv().unwrap());
    assert!(relay_tx.accepts_live(Instant::now(), &image));
    assert!(relay_tx.is_live());
    let retired_label = [live_binding.ssrc().get().to_be_bytes()];
    assert!(!links.accept_wan_retirements(sender_peer, &retired_label));
    assert!(relay_tx.is_live());
    let renewed = deadline + Duration::from_secs(3);
    links.retain_wan_live_receives(peer, now, renewed, |current, _| current == source);
    assert_eq!(
        links.wan[&peer].receives[&live_binding.ssrc()].expires(),
        renewed
    );
    assert!(live_cutoff.is_live());
    links.retain_wan_live_receives(peer, now, renewed, |current, ingress| {
        assert_eq!(current, source);
        assert_eq!(ingress, peer);
        false
    });
    assert!(!live_cutoff.is_live());
    assert!(!relay_tx.is_live());
    assert!(!relay_tx.accepts_live(Instant::now(), &image));

    let (origin, sender, other_relay) = (member(), sender_boot, member());
    let routed_source = WanSource {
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
        links.stage_wan_live_receive(now, routed, Some(scope)),
        Err(BindError::Closed)
    ));
    let mut routed = spec();
    routed.source = routed_source;
    routed.path = ReceivePath::Routed(stream(sender));
    let now = Instant::now();
    let routed_expires = now + timeout;
    routed.expires = routed_expires;
    let routed_binding = links
        .stage_wan_live_receive(now, routed, Some(scope))
        .unwrap()
        .media_binding;
    let _routed_import = spawned.try_recv().unwrap();
    let (routed_input, routed_cutoff) = links.wan[&peer].receives[&routed_binding.ssrc()]
        .publication_input()
        .unwrap();
    assert!(links.routed_input(peer, routed_binding, now).is_none());
    let routed_ack = pulsebeam_runtime::time::timeout(timeout, async {
        loop {
            links.reap();
            if let Some(route) = links.routed_input(peer, routed_binding, Instant::now()) {
                break route.ack();
            }
            pulsebeam_runtime::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    let routed_alias = routed_ack.rtx;
    assert_ne!(routed_alias, routed_binding.ssrc());
    assert_ne!(routed_alias, alias);
    assert_eq!(
        routed_ack,
        WanLiveRouteAck {
            media_binding: routed_binding,
            rtx: routed_alias,
            ..ack
        }
    );
    assert!(
        links
            .routed_input(sender_peer, routed_binding, now)
            .is_none()
    );
    assert!(links.routed_input(peer, live_binding, now).is_none());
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
    let label = routed_binding.ssrc();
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
            .routed_input(peer, routed_binding, now)
            .and_then(|input| input.transit(routed_source))
            .is_none()
    );
    for announced in [path, competing] {
        links.bind_routed_wan_lineage(peer, label, stream(sender), receiver_member, announced, now);
        assert_eq!(
            links
                .routed_input(peer, routed_binding, now)
                .and_then(|input| input.transit(routed_source)),
            Some((routed_input, routed_expires, path))
        );
    }
    assert!(
        links
            .routed_input(peer, live_binding, now)
            .and_then(|input| input.transit(source))
            .is_none()
    );
    links.retire_routed_wan_receive(peer, live_binding);
    assert!(routed_cutoff.is_live());
    for _ in 0..2 {
        links.retire_routed_label(peer, label, stream(sender));
        assert!(!routed_cutoff.is_live());
        assert!(links.routed_input(peer, routed_binding, now).is_none());
        assert!(
            links
                .routed_input(peer, routed_binding, now)
                .and_then(|input| input.transit(source))
                .is_none()
        );
    }

    use crate::fabric::subscriber::{Interests, Target};

    let mut replacement = spec();
    replacement.source.publisher.emission.service = pulsebeam_core::fabric::PacketService::LowDelay;

    replacement.source.publisher.publication =
        crate::entity::fixture_publication(receiver, TrackKind::Data, "replacement");
    replacement.source.publisher.incarnation = NonZeroU64::new(2).unwrap();
    let replacement_source = replacement.source;
    let replacement_scope = ImportScope {
        publication: replacement_source.publisher.publication,
        ..scope
    };
    let replacement_binding = links
        .stage_wan_live_receive(now, replacement, Some(replacement_scope))
        .unwrap()
        .media_binding;
    assert_ne!(replacement_binding.ssrc(), live_binding.ssrc());
    links.withdraw_import(scope);
    let imported = links
        .imported_source(replacement_source.publisher.publication, now)
        .unwrap();
    assert_eq!(
        imported.incarnation(),
        replacement_source.publisher.incarnation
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
    let mut actor = spawned.try_recv().unwrap();
    actor.apply_changes();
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
    assert_eq!(replacement_ack.media_binding, replacement_binding);
    assert_ne!(replacement_ack.rtx, alias);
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
    let (old_packet, _) = first
        .admit_datagram(
            Instant::now().into_std(),
            Dependencies::NONE,
            vec![0; 64].into(),
        )
        .unwrap();
    assert!(tx.try_send(Instant::now(), deadline, start + 1, old_packet));
    // The replacement has a client viewer in addition to the relay.
    // Its application datagram carries the original client RTP message.
    use pulsebeam_core::rtp_wire::{ChannelPacket, PrimaryRtp};
    let mut message = Vec::with_capacity(512);
    let inner = ChannelPacket {
        sequence: 0x8000,
        timestamp: 77,
        marker: false,
        payload: b"arbitrary bytes",
        ..Default::default()
    };
    assert!(
        PrimaryRtp::new(
            42,
            pulsebeam_proto::data_endpoint::SCTP_RTP_PAYLOAD_TYPE,
            512
        )
        .unwrap()
        .write(inner, &mut message)
    );
    let (opaque, _) = producer()
        .admit_datagram(
            Instant::now().into_std(),
            Dependencies::NONE,
            message.into(),
        )
        .unwrap();
    let _replacement = replacement_source
        .export_fixture(replacement_tx, opaque)
        .unwrap();
    pulsebeam_runtime::time::timeout(timeout, actor.wait_import())
        .await
        .unwrap();
    let mut service = ManagedService::without_socket(actor);
    crate::fabric::turn(&mut service);
    let held = viewer.try_receive().unwrap();
    assert_eq!(
        held.packet.parent().unwrap().media_binding,
        replacement_binding
    );
    assert_eq!(held.packet.position, start);
    let expected = crate::fabric::datagram::channel_image(
        Position::new(start).unwrap(),
        inner,
        bytes::Bytes::from_static(inner.payload),
    )
    .unwrap();
    assert!(held.packet.image.same_content(&expected));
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
