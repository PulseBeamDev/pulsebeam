mod multicast;

use super::{NATIVE_RUNTIME_SEED, cluster_dir, reserve_subnet, run_sim_or_timeout, subnet_ip};
use pulsebeam::cluster::fabric::{
    edge::{Change, Target},
    interest::Port,
    provision::{Event, Host, Id, Ingress, OriginAuthority},
    routing::{Input, Need, Output, PublisherPicture, PublishingEdge},
    session::fixture::simulated_region,
};
use pulsebeam::entity::{ProjectRoomKey, SourceName, TrackPattern, TrackScope};
use pulsebeam_agent_core::{DataDelivery, jitter::Limits, message};
use pulsebeam_core::{
    fabric::{FabricPacket, Header, Profile},
    identity::{
        ParticipantId, ProjectId, PublicationId, PublicationKey, RoomId, TrackId, TrackKind,
    },
    rtcp::ccfb::Status,
    rtp_wire::{ChannelPacket, PrimaryRtp},
};
use pulsebeam_sim_net::{Path, elapsed, set_pair, set_path};
use std::{
    cell::{Cell, RefCell},
    net::IpAddr,
    num::{NonZeroU64, NonZeroUsize},
    rc::Rc,
    time::Duration,
};
use tokio::sync::{Barrier, Notify};
use tokio_util::sync::CancellationToken;

pub(super) fn install_pair(
    sim: &mut pulsebeam_sim_net::Driver,
    root: &std::path::Path,
    ips: [IpAddr; 2],
    seed: u64,
    room: &str,
) -> anyhow::Result<()> {
    install_members(sim, root, ips, &[(0, 1)], seed, room, Edges::default())?;
    Ok(())
}

pub(super) fn chain(
    seed: u64,
    root: &std::path::Path,
    room: &str,
) -> anyhow::Result<(pulsebeam_sim_net::Driver, [IpAddr; 5])> {
    chain_for(seed, root, room, Duration::from_secs(24), &[])
}

pub(super) fn chain_for(
    seed: u64,
    root: &std::path::Path,
    room: &str,
    stop: Duration,
    extra_clients: &[IpAddr],
) -> anyhow::Result<(pulsebeam_sim_net::Driver, [IpAddr; 5])> {
    let subnet = reserve_subnet();
    let hosts @ [source, a, b, sink, _] = [1, 2, 3, 4, 5].map(|host| subnet_ip(subnet, host));
    let latency = Duration::from_millis(5);
    let mut sim = pulsebeam_sim_net::Config {
        seed,
        stop,
        latency: latency..=latency,
        ..Default::default()
    }
    .hosts(hosts.into_iter().chain(extra_clients.iter().copied()))?;
    install_members(
        &mut sim,
        root,
        [source, a, b, sink],
        &[(0, 1), (1, 2), (2, 3)],
        seed,
        room,
        Edges {
            regions: (1..=3).map(|id| NonZeroU64::new(id).unwrap()).collect(),
            ..Default::default()
        },
    )?;
    Ok((sim, hosts))
}

pub(super) type Transit =
    tokio::sync::oneshot::Receiver<pulsebeam::cluster::fabric::provision::Operator>;
pub(super) struct Members {
    pub identities: Vec<(super::NodeId, NonZeroU64)>,
    pub transit: Vec<Transit>,
    pub standby: Vec<tokio::sync::mpsc::Receiver<super::SimStandbyControl>>,
}

pub(super) struct Edges {
    pub workers: usize,
    pub regions: Vec<NonZeroU64>,
    pub control: Option<(
        usize,
        pulsebeam_runtime::sync::oneshot::Sender<pulsebeam::link::Control>,
    )>,
    pub receipt_pairs: Vec<(usize, usize)>,
    pub standby: bool,
    pub enrollment: Option<super::regional::Enrollment>,
    pub reporting: Option<(NonZeroUsize, std::num::NonZeroU32)>,
    pub foreign_registry: Option<(usize, pulsebeam_core::auth::KeyRegistry)>,
    pub reorder_ms: Option<std::num::NonZeroU32>,
    pub ownership: Option<tokio::sync::oneshot::Sender<super::ControlBridge>>,
}

impl Default for Edges {
    fn default() -> Self {
        Self {
            workers: 1,
            regions: vec![],
            control: None,
            receipt_pairs: vec![],
            standby: false,
            enrollment: None,
            reporting: None,
            foreign_registry: None,
            reorder_ms: None,
            ownership: None,
        }
    }
}

/// The first member and configured receivers own SDK edges. Their receipt
/// relationship does not grant the intermediate routers application access.
pub(super) fn install_members<const N: usize>(
    sim: &mut pulsebeam_sim_net::Driver,
    root: &std::path::Path,
    ips: [IpAddr; N],
    edges: &[(usize, usize)],
    seed: u64,
    room: &str,
    setup: Edges,
) -> anyhow::Result<Members> {
    use pulsebeam::cluster::{Deployment, MembershipOptions, ReceiptPeer};
    use pulsebeam_core::auth::{ApiSigningKey, DEVELOPMENT_PROJECT_ID};

    let last = N.checked_sub(1).filter(|&i| i != 0).unwrap();
    let dirs = std::array::from_fn(|i| root.join(format!("member-{i}")));
    let configs = pulsebeam::cluster::fabric::session::fixture::simulated_regions(
        dirs.each_ref().map(std::path::PathBuf::as_path),
        ips,
        edges,
        &setup.regions,
    )?;
    let slots = configs.each_ref().map(|(_, boot)| {
        (
            boot.node_id(),
            NonZeroU64::new(boot.generation())
                .unwrap()
                .checked_add(1)
                .unwrap(),
        )
    });
    let Edges {
        workers,
        reorder_ms,
        ownership,
        mut receipt_pairs,
        mut enrollment,
        mut control,
        foreign_registry,
        ..
    } = setup;
    let mut peers = std::array::from_fn::<_, N, _>(|_| Vec::new());
    let mut lanes = Vec::new();
    if receipt_pairs.is_empty() {
        receipt_pairs.push((0, last));
    }
    let keys = (0..N)
        .map(|index| Ok(ApiSigningKey::from_seed([u8::try_from(11 + index)?; 32])))
        .collect::<anyhow::Result<Vec<_>>>()?;
    for (source, member) in receipt_pairs {
        anyhow::ensure!(source < member && member < N, "invalid SDK edge");
        let issuer = &keys[source];
        let key = &keys[member];
        let [left, right] = if enrollment.is_some() {
            [None, None]
        } else {
            let (lane, ports) = super::regional::ControlBridge::pair();
            lanes.push(lane);
            ports.map(Some)
        };
        for (a, b, local, remote, port) in [
            (source, member, issuer, key, left),
            (member, source, key, issuer, right),
        ] {
            peers[a].push((
                ReceiptPeer {
                    local: slots[a],
                    remote: slots[b],
                    authority_epoch: [91; 16],
                    receipt_key: local.clone(),
                    peer_receipt_key: remote.public_key(),
                },
                port,
            ));
        }
    }
    let applications = peers.each_ref().map(|p| !p.is_empty());
    let mut bridges = Some((lanes, ownership));
    let mut transit = vec![];
    let mut standby = vec![];
    let room = ProjectRoomKey {
        project: *DEVELOPMENT_PROJECT_ID,
        room: RoomId::new(room).unwrap(),
    };
    let mut namespaces = vec![room.fabric_namespace()];
    if enrollment.is_some() {
        namespaces.push(
            ProjectRoomKey {
                room: RoomId::new(super::regional::Enrollment::DIRECT_ROOM).unwrap(),
                ..room
            }
            .fabric_namespace(),
        );
        namespaces.sort();
    }
    if let Some((_, registry)) = &foreign_registry {
        namespaces.push(
            ProjectRoomKey {
                project: registry.project_id(),
                ..room
            }
            .fabric_namespace(),
        );
        namespaces.sort();
    }
    for (i, ((mut config, boot), ports)) in configs.into_iter().zip(peers).enumerate() {
        let member = boot.node_id();
        drop(boot);
        for (router, entry) in config.roster.routers.iter_mut().enumerate() {
            entry.edge = applications.get(router) == Some(&true);
        }
        config.roster.namespaces = namespaces.clone();
        config.roster.interests = NonZeroUsize::new(16).unwrap();
        config.roster.declarations = NonZeroUsize::new(8).unwrap();
        for (n, link) in config.roster.links.iter_mut().enumerate() {
            for end in &mut link.ends {
                end.udp_port = std::num::NonZeroU16::new(7443 + u16::try_from(n)?).unwrap();
            }
            link.reorder_ms = reorder_ms;
            link.active_ssrcs = NonZeroUsize::new(4).unwrap();
            link.epoch_ssrcs = NonZeroUsize::new(8).unwrap();
            if let Some((epoch, interval)) = setup.reporting {
                link.epoch_ssrcs = epoch;
                link.feedback_ms = interval;
            }
        }
        let listen = (ips[i], 7946).into();
        let options = MembershipOptions {
            cluster_id: "sdk".into(),
            listen,
            advertise: listen,
            seeds: vec![],
            data_dir: dirs[i].clone(),
        };
        let edge = (!ports.is_empty()).then(|| {
            let registry = foreign_registry
                .as_ref()
                .filter(|(member, _)| *member == i)
                .map(|(_, registry)| registry.clone());
            (
                ports,
                bridges.take(),
                enrollment.as_mut().map(|plan| plan.for_member(i)),
                registry,
                control
                    .take_if(|(member, _)| *member == i)
                    .map(|(_, tx)| tx),
            )
        });
        let operator = edge.is_none().then(|| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            transit.push(rx);
            tx
        });
        let standby_control = setup.standby.then(|| {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            standby.push(rx);
            tx
        });
        let boot = RefCell::new(Some((config, options, edge, operator, standby_control)));
        sim.serve(ips[i], move || {
            let (config, options, edge, operator, standby_control) =
                boot.take().expect("fixed generation");
            async move {
                let Some((peers, bridge, enrolled, registry, control)) = edge else {
                    let active = Deployment {
                        fabric: config,
                        transit_member: Some(member),
                        ownership: None,
                        boot_admission: false,
                    }
                    .prepare()
                    .await?
                    .start(options)
                    .await?;
                    let _ = operator.unwrap().send(active.host.operator());
                    return active
                        .membership
                        .run_transit(&active.host, CancellationToken::new(), |local, event| {
                            if matches!(
                                event,
                                Event::Failure(_)
                                    | Event::Stopped { .. }
                                    | Event::Control(Output::Fence(_) | Output::Overflow(_))
                            ) {
                                panic!("transit {local}: {event:?}");
                            }
                        })
                        .await
                        .map_err(Into::into);
                };
                let builder = || {
                    super::sfu_node_builder(
                        ips[i],
                        pulsebeam_runtime::rand::seeded_rng(seed),
                        workers,
                    )
                };
                if let Some(plan) = enrolled {
                    return plan
                        .run(
                            i,
                            builder,
                            options,
                            config,
                            peers.into_iter().map(|(peer, _)| peer).collect(),
                        )
                        .await
                        .map_err(Into::into);
                }
                let _ownership = bridge
                    .map(|(mut lanes, control)| {
                        for lane in &mut lanes {
                            lane.connect();
                        }
                        if let Some(tx) = control {
                            anyhow::ensure!(
                                lanes.len() == 1,
                                "expected a single controlled ownership lane"
                            );
                            anyhow::ensure!(
                                tx.send(lanes.remove(0)).is_ok(),
                                "ownership control closed"
                            );
                        }
                        anyhow::Ok(lanes)
                    })
                    .transpose()?;
                let mut node = builder();
                if let Some(control) = control {
                    node = node.with_provisioned_link_control(control);
                }
                if let Some(tx) = standby_control {
                    node = node.with_sim_standby_control(tx);
                }
                if let Some(registry) = registry {
                    node = node.with_key_registry(registry);
                }
                use pulsebeam::node::OwnershipPort;
                let peers = peers
                    .into_iter()
                    .map(|(peer, port)| (peer, OwnershipPort::Exact(port.unwrap())))
                    .collect();
                let deployment = OwnershipPort::prepare(config, peers).await?;
                node.run_sim_edge(options, deployment, CancellationToken::new())
                    .await
                    .map_err(Into::into)
            }
        })?;
    }
    Ok(Members {
        identities: slots.to_vec(),
        transit,
        standby,
    })
}

#[test]
fn fabric_duplex_replaces_stalled_sessions_without_replaying_media() -> anyhow::Result<()> {
    duplex([(TrackKind::Audio, Profile::Opus); 2])
}

#[test]
fn fabric_duplex_video_and_data_keep_observers_after_grant_revocation() -> anyhow::Result<()> {
    duplex([
        (TrackKind::Video, Profile::Av1),
        (TrackKind::Data, Profile::Opaque),
    ])
}

#[derive(Clone, Copy)]
struct Publication {
    name: SourceName,
    key: PublicationKey,
    profile: Profile,
    payload: &'static [u8],
}

fn duplex(profiles: [(TrackKind, Profile); 2]) -> anyhow::Result<()> {
    let seed = crate::seed::selected(NATIVE_RUNTIME_SEED);
    crate::sim_rand::set_thread_rng(seed);
    fastrand::seed(seed);
    let subnet = reserve_subnet();
    let ips = [subnet_ip(subnet, 1), subnet_ip(subnet, 2)];
    let dirs = [cluster_dir()?, cluster_dir()?];
    let peers = simulated_region(dirs.each_ref().map(tempfile::TempDir::path), ips, &[(0, 1)])?;
    let mut sim = pulsebeam_sim_net::Config {
        seed,
        stop: Duration::from_secs(25),
        latency: Duration::from_millis(2)..=Duration::from_millis(6),
        ..Default::default()
    }
    .hosts(ips)?;
    let room = ProjectRoomKey {
        project: ProjectId::new(),
        room: RoomId::new("stage").unwrap(),
    };
    let publications = [0usize, 1].map(|i| {
        let (kind, profile) = profiles[i];
        Publication {
            name: SourceName {
                room,
                participant: ParticipantId::new(["alice", "bob"][i]).unwrap(),
                kind,
                track_id: TrackId::new("main").unwrap(),
            },
            key: PublicationKey::new(kind, PublicationId::mint()),
            profile,
            payload: if i == 0 { b"left" } else { b"right" },
        }
    });
    let barrier = Rc::new(Barrier::new(2));
    for (index, (mut config, boot)) in peers.into_iter().enumerate() {
        config.roster.namespaces = vec![room.fabric_namespace()];
        // Two local handles and the peer’s distinct name and exact-P interests.
        config.roster.interests = NonZeroUsize::new(4).unwrap();
        let barrier = barrier.clone();
        sim.start(ips[index], async move {
            let host = config.start(boot).await?;
            exercise(&host, index, ips, publications, &barrier).await?;
            Ok(())
        })?;
    }
    run_sim_or_timeout(&mut sim, Duration::from_secs(10))
        .map_err(|e| anyhow::anyhow!("Fabric duplex: {e}"))
}

struct Publisher(Publication, tokio::sync::mpsc::Sender<PublisherPicture>);

impl OriginAuthority for Publisher {
    fn declaration(&self) -> Option<Input<'static>> {
        self.0.name.publish(self.0.key, self.0.profile)
    }
    fn can_publish(&self, publication: PublicationId, profile: Profile) -> bool {
        self.0.key.publication_id() == publication && self.0.profile == profile
    }
}

impl PublishingEdge for Publisher {
    fn publisher_picture(&self, command: PublisherPicture) -> bool {
        assert_eq!(
            (command.publication(), self.0.profile),
            (self.0.key.publication_id(), Profile::Av1)
        );
        assert!(command.is_live());
        assert!(self.1.try_send(command).is_ok());
        true
    }
}

async fn exercise(
    host: &Host,
    index: usize,
    ips: [IpAddr; 2],
    publications: [Publication; 2],
    barrier: &Barrier,
) -> anyhow::Result<()> {
    let (local, remote) = if index == 0 { (1, 2) } else { (2, 1) };
    let id = Id(NonZeroU64::new(local).unwrap());
    let source = publications[index];
    let peer = publications[1 - index];
    let own = source.key.publication_id();
    let other = peer.key.publication_id();
    let observer = NonZeroU64::MIN;
    let viewer = NonZeroU64::new(2).unwrap();
    let target = Target {
        connection: pulsebeam_core::identity::ConnectionId::from_bytes(
            0x019a01bd1e2770008000000000000001_u128.to_be_bytes(),
        ),
        receiver: Some(viewer.get()),
    };
    let mask = Cell::new(0);
    let visible = Cell::new(false);
    let revoked = Cell::new(false);
    let delivered = RefCell::new(Vec::new());
    let installed = Cell::new(None);
    let cutoffs = RefCell::new(Vec::new());
    let (requests, mut pending) = tokio::sync::mpsc::channel(4);
    let pictures = RefCell::new(Vec::<PublisherPicture>::new());
    let observed = RefCell::new(Vec::new());
    let channel = PrimaryRtp::new(
        123,
        pulsebeam_proto::data_endpoint::SCTP_RTP_PAYLOAD_TYPE,
        pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES,
    )
    .unwrap()
    .with_metadata(
        pulsebeam_proto::data_endpoint::SCTP_DD_ID,
        pulsebeam_proto::data_endpoint::SCTP_ACT_ID,
    )
    .unwrap();
    let stream = message::ByteStream::from_rtp(channel).unwrap();
    let data_offset = Cell::new(None);
    let sender = RefCell::new(message::Sender::default());
    let record = || {
        (0u8..251)
            .cycle()
            .take(stream.payload_budget() + 1)
            .collect::<Vec<_>>()
    };
    let receivers = [DataDelivery::Reliable, DataDelivery::Unreliable].map(|mode| {
        RefCell::new(message::Receiver::new(
            stream,
            mode,
            Limits::for_rtp(Duration::from_millis(60), 64, 128, 128 * 1024).unwrap(),
            Duration::from_secs(1),
        ))
    });
    let progress = Notify::new();
    let emit = |owner, event: Event<'_>| {
        assert_eq!(owner, local);
        match event {
            Event::Control(Output::Publisher(p, m)) => {
                assert_eq!(p, own);
                mask.set(m);
            }
            Event::Control(Output::Local(Change::Available(ticket)))
                if ticket.handle == observer =>
            {
                assert_eq!(ticket.publication, other);
                visible.set(true);
            }
            Event::Control(Output::Local(Change::Unavailable(ticket)))
                if ticket.handle == observer =>
            {
                visible.set(false);
            }
            Event::Control(Output::Local(Change::Revoked(ticket))) if ticket.handle == observer => {
                assert_eq!(ticket.publication, other);
                visible.set(false);
            }
            Event::Control(Output::Local(Change::Revoked(ticket))) => {
                assert_eq!((ticket.handle, ticket.publication), (viewer, other));
                revoked.set(true);
            }
            Event::Control(Output::Local(Change::Incomplete(_))) => panic!("incomplete discovery"),
            Event::Control(Output::Observed(key, reports)) => {
                observed.borrow_mut().extend(
                    reports
                        .into_iter()
                        .map(|r| (key, r.ssrc, r.index, r.status)),
                );
            }
            Event::Control(Output::Local(Change::Install(d))) => {
                assert_eq!((d.selected.handle, d.selected.publication), (viewer, other));
                assert_eq!(d.target, target);
                assert!(installed.replace(Some(d)).is_none());
                cutoffs
                    .borrow_mut()
                    .push(host.router(id).unwrap().edge().cutoff(d).unwrap());
            }
            Event::Control(Output::Local(Change::Uninstall(d))) => {
                assert_eq!(installed.take(), Some(d));
                assert!(!cutoffs.borrow().last().unwrap().is_live());
            }
            Event::Control(Output::Local(_)) => (),
            Event::Delivery(d, image) => {
                assert_eq!(installed.get(), Some(d));
                let packet = image.original().unwrap();
                // Only N=5 crossed as RTX. Account for its OSN and tag even
                // though the endpoint sees the normalized primary payload.
                assert_eq!(
                    usize::from(image.wan_received_bytes().unwrap().get()),
                    pulsebeam_core::fabric::canonical::Budget::MAX
                        .packet_len(packet, packet.position.get() == 5)
                        .unwrap()
                );
                assert_eq!(d.selected.publication, other);
                assert_eq!(packet.profile, peer.profile);
                assert!(packet.marker);
                if peer.profile == Profile::Opaque {
                    let inner = channel.parse(packet.payload).unwrap();
                    assert_eq!(u64::from(inner.sequence), packet.position.get());
                    assert_eq!(inner.marker, inner.sequence != 5);
                    let ticks = if inner.sequence == 2 {
                        let (at, body) = inner.payload.split_first_chunk::<4>().unwrap();
                        assert_eq!(body, peer.payload);
                        u32::from_be_bytes(*at) * 90
                    } else {
                        // The suffix arrives first. Neither SDK delivery mode may
                        // complete the record until RTX restores the missing prefix.
                        for receiver in &receivers {
                            let mut receiver = receiver.borrow_mut();
                            let now = elapsed();
                            receiver.push(now, now, packet.payload).unwrap();
                            let mut records = vec![];
                            loop {
                                match receiver.poll(now).unwrap() {
                                    message::Step::Pending => break,
                                    message::Step::Failed => panic!("lost message continuity"),
                                    message::Step::Progress(assembly) => {
                                        assert!(assembly.gap.is_none());
                                        records.extend(assembly.record);
                                    }
                                }
                            }
                            match inner.sequence {
                                4 => assert!(
                                    matches!(records.as_slice(), [r] if r.sequence == 0 && r.bytes == peer.payload)
                                ),
                                6 => assert!(records.is_empty()),
                                5 => assert!(
                                    matches!(records.as_slice(), [r] if r.sequence == 1 && r.bytes == record() && r.timestamp == inner.timestamp)
                                ),
                                _ => panic!("unexpected channel fragment"),
                            }
                        }
                        // Both fragments share the SDK sample time. Their Fabric
                        // admission times are 10 ms apart even after hop repair.
                        inner
                            .timestamp
                            .wrapping_add(if inner.sequence == 6 { 900 } else { 0 })
                    };
                    let offset = packet.timestamp.wrapping_sub(ticks);
                    if let Some(first) = data_offset.replace(Some(offset)) {
                        assert_eq!(offset, first);
                    }
                } else {
                    assert_eq!(packet.payload, peer.payload);
                    assert_eq!(u64::from(packet.timestamp), packet.position.get() * 960);
                }
                delivered.borrow_mut().push(packet.position.get());
            }
            other => panic!("unexpected Fabric event: {other:?}"),
        }
        progress.notify_one();
    };
    let submit = |input| host.submit(local, input, emit).unwrap();
    let feedback =
        async |generation: usize, pending: &mut tokio::sync::mpsc::Receiver<PublisherPicture>| {
            let prior = generation * 2;
            if peer.profile.is_video() {
                let cutoff = cutoffs.borrow()[generation].clone();
                for need in [Need::Loss, Need::Refresh, Need::Loss, Need::Refresh] {
                    assert!(cutoff.request_picture(need, || true));
                }
            }
            if source.profile.is_video() {
                while pictures.borrow().len() < prior + 2 {
                    let command = pending.recv().await.unwrap();
                    pictures.borrow_mut().push(command);
                }
                let commands = pictures.borrow();
                assert_eq!(commands.len(), prior + 2);
                assert!(commands[..prior].iter().all(|command| !command.is_live()));
                assert!(commands[prior..].iter().all(PublisherPicture::is_live));
                assert_ne!(commands[prior].need(), commands[prior + 1].need());
            }
        };
    let original_times = [const { std::cell::OnceCell::new() }; 2];
    let send = |publisher: &Ingress, n: u32| {
        if source.profile == Profile::Opaque {
            let mut datagram = Vec::with_capacity(channel.wire_budget());
            let mut write = |timestamp, marker, payload: &[u8], descriptor: Option<&[u8]>| {
                assert!(channel.write(
                    ChannelPacket {
                        sequence: n.try_into().unwrap(),
                        timestamp,
                        marker,
                        payload,
                        descriptor,
                        ..Default::default()
                    },
                    &mut datagram
                ));
            };
            if n < 4 {
                let now = || u32::try_from(elapsed().as_millis()).unwrap();
                let at = match n {
                    1 => *original_times[0].get_or_init(now),
                    2 => *original_times[1].get_or_init(now),
                    _ => now(),
                };
                let mut body = at.to_be_bytes().to_vec();
                body.extend_from_slice(source.payload);
                write(1234, true, &body, None);
            } else {
                let mut sender = sender.borrow_mut();
                let now = elapsed();
                if n != 6 {
                    let body = if n == 4 {
                        source.payload.to_vec()
                    } else {
                        record()
                    };
                    sender
                        .enqueue(body, now, now + Duration::from_secs(1))
                        .unwrap();
                }
                let step = sender
                    .try_send(now, stream.payload_budget(), |fragment| {
                        write(
                            fragment.timestamp,
                            fragment.marker,
                            &fragment.payload,
                            Some(&fragment.descriptor),
                        );
                        Ok::<_, ()>(())
                    })
                    .unwrap();
                assert_eq!(step, message::SendStep::Admitted { marker: n != 5 });
            }
            publisher
                .offer_datagram(n.into(), &datagram, tokio::time::Instant::now())
                .unwrap();
            return;
        }
        let packet = FabricPacket::new(
            Header {
                profile: source.profile,
                position: n.into(),
                marker: true,
                timestamp: n * 960,
            },
            &[],
            source.payload,
        )
        .unwrap()
        .copy_payload();
        publisher
            .offer(packet, tokio::time::Instant::now())
            .unwrap();
    };
    let router = || host.router(id).unwrap();
    let session = || router().region().session(remote).unwrap();
    let binding = || {
        router()
            .demands()
            .upstream(other)
            .unwrap()
            .1
            .binding
            .unwrap()
    };
    let scenario = async {
        let room = peer.name.room;
        let pattern = TrackPattern {
            participant: Some(peer.name.participant),
            kind: Some(peer.name.kind),
            track: Some(peer.name.track_id),
        };
        let grants: pulsebeam_core::auth::grants::GrantSet =
            serde_json::from_value(serde_json::json!([{
                "rooms": [room.room.as_str()],
                "allow": ["discover", "subscribe"],
                "participant": peer.name.participant.as_str(),
                "label": peer.name.track_id.as_str()
            }]))?;
        let permits = move |name, key| name == peer.name && key == peer.key;
        let publisher = host.publish(id, Publisher(source, requests), emit).unwrap();
        let send = |n| send(&publisher, n);
        let registrar = host.registrar().unwrap();
        let discovery = grants.clone();
        let observation = registrar
            .acquire(observer, move |scope| {
                Ok(TrackPattern::default().observe(
                    TrackScope::Project(room.project, scope),
                    None,
                    &discovery,
                    permits,
                )?)
            })
            .unwrap();
        while !visible.get() {
            progress.notified().await;
        }
        let old = session();
        send(1);
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert_eq!(session(), old);
        assert_eq!(mask.get(), 0);
        assert!(delivered.borrow().is_empty());
        assert!(router().demands().upstream(other).is_none());
        barrier.wait().await;
        let (allowed, grant) = tokio::sync::watch::channel(true);
        let subscription = registrar
            .acquire(viewer, move |_| {
                Ok(pattern.subscribe(
                    TrackScope::Room(room),
                    Some(peer.key),
                    &grants,
                    target,
                    1,
                    move |name, key| *grant.borrow() && permits(name, key),
                )?)
            })
            .unwrap();
        while mask.get() != 1 {
            progress.notified().await;
        }
        let first = binding();
        // Re-offering an original seen while idle cannot reopen admission.
        send(1);
        send(2);
        while delivered.borrow().is_empty() {
            progress.notified().await;
        }
        assert!(cutoffs.borrow()[0].is_live());
        feedback(0, &mut pending).await;
        barrier.wait().await;
        if index == 0 {
            set_pair(ips[0], ips[1], Path::Held)?;
        }
        barrier.wait().await;
        let start = elapsed();
        send(3);
        while visible.get() || mask.get() != 0 {
            progress.notified().await;
        }
        let detection = elapsed() - start;
        assert!(pictures.borrow().iter().all(|command| !command.is_live()));
        assert!(!cutoffs.borrow()[0].request_picture(Need::Loss, || true));
        assert!(!cutoffs.borrow()[0].is_live());
        assert!((Duration::from_secs(4)..=Duration::from_millis(5100)).contains(&detection));
        assert!(router().region().session(remote).is_none());
        assert!(router().demands().upstream(other).is_none());
        barrier.wait().await;
        if index == 0 {
            set_pair(ips[0], ips[1], Path::Open)?;
        }
        while !visible.get() || mask.get() != 1 {
            progress.notified().await;
        }
        let fresh = session();
        assert_ne!(old, fresh);
        assert_ne!(first.primary, binding().primary);
        send(2);
        send(4);
        while delivered.borrow().len() < 2 {
            progress.notified().await;
        }
        assert_eq!(*delivered.borrow(), [2, 4]);
        assert!(!cutoffs.borrow()[0].is_live());
        assert!(cutoffs.borrow()[1].is_live());
        println!(
            "[fabric-duplex] router={local} detection={detection:?} restoration={:?}",
            elapsed() - start - detection
        );
        barrier.wait().await;
        let outgoing = router()
            .demands()
            .child(own, Port::Peer(fresh))
            .unwrap()
            .binding
            .unwrap();
        let repair = outgoing.repair.unwrap();
        // Lose one committed primary in each direction. Only the protected
        // retransmission can deliver its original position after the gap.
        let reports = |ssrc| {
            observed
                .borrow()
                .iter()
                .filter_map(|&(key, source, index, status)| {
                    (key == fresh && source == ssrc).then_some((index, status))
                })
                .collect::<Vec<_>>()
        };
        while reports(outgoing.primary).is_empty() {
            progress.notified().await;
        }
        barrier.wait().await;
        set_path(ips[index], ips[1 - index], Path::Partitioned)?;
        send(5);
        tokio::time::sleep(Duration::from_millis(10)).await;
        set_path(ips[index], ips[1 - index], Path::Open)?;
        send(6);
        let gap = elapsed();
        tokio::time::timeout(Duration::from_secs(1), async {
            while delivered.borrow().len() < 4 {
                progress.notified().await;
            }
            assert_eq!(*delivered.borrow(), [2, 4, 6, 5]);
            println!(
                "[fabric-repair] router={local} recovery={:?}",
                elapsed() - gap
            );
            while reports(repair).is_empty() || reports(outgoing.primary).len() < 3 {
                progress.notified().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "router={local} binding={outgoing:?} delivered={delivered:?} observed={observed:?}"
            )
        });
        barrier.wait().await;
        assert!(cutoffs.borrow()[1].is_live());
        feedback(1, &mut pending).await;
        barrier.wait().await;
        if peer.profile == Profile::Opus {
            drop(subscription);
            assert!(!cutoffs.borrow()[1].is_live());
            while installed.get().is_some() {
                progress.notified().await;
            }
        } else {
            allowed.send(false).unwrap();
            submit(Input::Revoke([viewer].into()));
            assert!(revoked.get());
        }
        assert!(!cutoffs.borrow()[1].is_live());
        assert!(installed.get().is_none());
        assert_eq!(cutoffs.borrow().len(), 2);
        while mask.get() != 0 {
            progress.notified().await;
        }
        assert!(visible.get());
        assert!(router().demands().upstream(other).is_none());
        assert!(router().demands().child(own, Port::Peer(fresh)).is_none());
        assert!(pictures.borrow().iter().all(|command| !command.is_live()));
        assert!(!cutoffs.borrow()[1].request_picture(Need::Refresh, || true));
        assert!(
            router()
                .declarations()
                .exported(Port::Peer(fresh), own)
                .is_some()
        );
        barrier.wait().await;
        drop(observation);
        while visible.get() {
            progress.notified().await;
        }
        while router()
            .declarations()
            .exported(Port::Peer(fresh), own)
            .is_some()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(*delivered.borrow(), [2, 4, 6, 5]);
        let primary = reports(outgoing.primary);
        assert!(
            matches!(primary.as_slice(), [
            (a, Status::Received { .. }),
            (b, Status::NotReceived),
            (c, Status::Received { .. }),
        ] if *b == a + 1 && *c == b + 1),
            "{primary:?}"
        );
        assert!(matches!(
            reports(repair).as_slice(),
            [(_, Status::Received { .. })]
        ));
        barrier.wait().await;
        assert!(pending.try_recv().is_err());
        anyhow::Ok(())
    };
    tokio::select! {
        result = host.run(CancellationToken::new(), emit) => anyhow::bail!("Fabric driver stopped: {result:?}"),
        result = scenario => result,
    }
}
