use pulsebeam_core::fabric::{ExtensionKind, FabricPacket, Header, Profile};

use super::*;
use crate::entity::PublicationKey;
use crate::{
    control::{NegotiatedResources, controller::SignalingProtocol},
    entity::{ConnectionId, ParticipantId, ProjectRoomKey, RoomId, TrackKind},
    id::ShardId,
    route::TransportRoute,
    shard_update::{FabricInterests, ShardUpdateOp, TrackPlan, TrackPlanUpdate},
};

#[test]
fn wan_child_receipt_requires_the_installed_plan_and_exact_window() {
    use crate::route::fabric::LiveNetworkChild;
    use crate::route::{NodeRouteAddress, RouteId};
    use crate::shard::updates::ShardUpdateApplication;
    use crate::shard_update::new_shard_update;
    use pulsebeam_link::{Destination, FabricIngress, LinkControl, LinkTime, NodeRouteKey};

    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let shard = ShardId::new(0);
    let now = Instant::now();
    let mut execution = ShardExecution::new(
        shard,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
    );
    let (receiver, _, _) = participant(&mut execution, 1, "receiver");
    let publication = receiver.fixture_publication(TrackKind::Audio, "fabric-network");
    execution
        .runtime
        .install_track(publication, None, None, None);
    let destination = NodeRouteAddress::new(RouteId::new(shard, 2), 1);
    let mut link = LinkControl::<ShardFrame>::new(|| LinkTime::from_nanos(0)).unwrap();
    let association = link.reserve_network_id().unwrap();
    let (port, _receiver) = link.create_port().unwrap();
    let mut bind = || {
        link.bind_send(Destination {
            port,
            tag: crate::link::delivery_tag(destination),
        })
        .unwrap()
        .1
        .cutoff()
        .unwrap()
    };
    let binding = bind();
    let adjacent = bind();
    let window = pulsebeam_core::fabric::wan::Window::new(
        Profile::Opus,
        1 << 32,
        0,
        std::num::NonZeroU32::new(0x0100_0000).unwrap(),
        0,
    )
    .unwrap();
    let child = LiveNetworkChild {
        destination,
        input: crate::route::fabric::LiveInput {
            ingress: FabricIngress {
                association,
                key: NodeRouteKey::from_bytes([1, 0, 0, 0]),
            },
            publication,
            incarnation: std::num::NonZeroU64::MIN,
            sequence_anchor: 0,
            emission: Emission::new(Profile::Opus, &[]).unwrap(),
            window,
        },
    };
    let mut control = crate::fabric::Control::new();
    let mut launched = control.capture_publication_actor();
    let import = crate::fabric::Import::new(
        &control,
        publication,
        child.input.emission,
        child.input.incarnation,
        None,
    )
    .unwrap();
    let publisher = import.publisher();
    let mut actor =
        pulsebeam_runtime::rt::ManagedService::without_socket(launched.try_recv().unwrap());
    let (sink, mut inbox) = control.subscriber(receiver, None).unwrap();
    let _authority = control
        .try_install(
            &publisher.source(),
            &sink,
            crate::route::fabric::subscriber::Subscriber::new(receiver, publication),
        )
        .unwrap();
    let live = |cutoff| crate::link::wan_host::LiveBinding {
        cutoff,
        source: publisher.source(),
    };
    let lifetime = || live(binding.clone());
    let (mut writer, rx) = new_shard_update(shard);
    let mut updates = ShardUpdateApplication::new(shard, rx);
    writer.stage(
        1,
        ShardUpdateOp::InstallRoute {
            address: destination,
            publication_id: publication,
        },
    );
    let mut without_plan = writer.stage_live_network_child(1, child, lifetime());
    writer.publish().unwrap();
    assert_eq!(updates.apply(&mut execution, 1), 1);
    assert_eq!(without_plan.try_recv(), Ok(None));

    writer.stage_interests(
        2,
        FabricInterests::fixture(publication, Vec::new(), vec![receiver]),
    );
    writer.stage_plans(
        2,
        vec![TrackPlanUpdate {
            publication_id: publication,
            plan: Some(TrackPlan::default()),
        }],
    );
    let mut installed = writer.stage_live_network_child(2, child, lifetime());
    let mut conflicting = writer.stage_live_network_child(
        2,
        LiveNetworkChild {
            destination: child.destination,
            input: crate::route::fabric::LiveInput {
                incarnation: std::num::NonZeroU64::new(2).unwrap(),
                ..child.input
            },
        },
        lifetime(),
    );
    writer.publish().unwrap();
    assert_eq!(updates.apply(&mut execution, 1), 1);
    assert_eq!(installed.try_recv(), Ok(Some(child)));
    assert_eq!(conflicting.try_recv(), Ok(None));
    assert_eq!(
        execution
            .runtime
            .install_live_network_child(child, live(adjacent.clone()),),
        None
    );
    let packet = || {
        FabricPacket::new(
            Header {
                profile: Profile::Opus,
                marker: false,
                sequence: 0x7fff,
                timestamp: 0,
            },
            &[],
            std::sync::Arc::<[u8]>::from([1]),
        )
        .unwrap()
    };
    let position = (1 << 32) | 0x7fff;
    let received = |packet,
                    window: pulsebeam_core::fabric::wan::Window,
                    position,
                    cutoff|
     -> crate::fabric::SharedPacket {
        crate::fabric::Packet::imported(
            packet,
            position,
            now,
            crate::fabric::Parent {
                ingress: FabricIngress {
                    key: NodeRouteKey::from_bytes(window.ssrc().get().to_be_bytes()),
                    ..child.input.ingress
                },
                expires: now + std::time::Duration::from_millis(50),
                window,
                path: crate::link::wan_host::ReceiveGate::fixture(cutoff),
                domain: crate::fabric::InputDomain::Full,
                capture: None,
            },
        )
        .into()
    };
    let image = || received(packet(), window, position, binding.clone());
    let capture = pulsebeam_clock::deadline::Timing {
        instant: pulsebeam_clock::time::GlobalInstant::from_nanos(0),
        absolute_uncertainty_ns: None,
        quality: pulsebeam_clock::domain::Quality::Degraded,
    };
    let timing = pulsebeam_clock::deadline::PacketTiming::new(
        position,
        child.input.emission.capture_rate().unwrap(),
        capture,
    )
    .unwrap();
    assert_eq!(
        timing.capture_for(position, packet().header().timestamp),
        Some(capture)
    );
    assert_eq!(timing.capture_for(1, packet().header().timestamp), None);
    assert_eq!(timing.capture_for(position, 1), None);
    let first = image();
    assert!(!received(packet(), window, 1, binding.clone()).live(now));
    publisher.publish(first.clone());
    publisher.publish(first);
    crate::fabric::turn(&mut actor);
    let delivered = inbox.try_receive().unwrap();
    assert_eq!(delivered.packet.position, position);
    assert_eq!(
        delivered.packet.parent().unwrap().path.cutoff.id(),
        binding.id()
    );
    assert!(inbox.try_receive().is_none());
    let next_ssrc = std::num::NonZeroU32::new(0x0200_0000).unwrap();
    let next_start = window.start() + pulsebeam_core::fabric::wan::WINDOW_SPAN;
    let next_window =
        pulsebeam_core::fabric::wan::Window::new(Profile::Opus, next_start, 0, next_ssrc, 0)
            .unwrap();
    let next = LiveNetworkChild {
        destination: child.destination,
        input: crate::route::fabric::LiveInput {
            ingress: FabricIngress {
                key: NodeRouteKey::from_bytes(next_ssrc.get().to_be_bytes()),
                ..child.input.ingress
            },
            window: next_window,
            ..child.input
        },
    };
    let next_image = |position, sequence| {
        received(
            FabricPacket::new(
                Header {
                    sequence,
                    ..packet().header()
                },
                &[],
                std::sync::Arc::<[u8]>::from([2]),
            )
            .unwrap(),
            next_window,
            position,
            adjacent.clone(),
        )
    };
    let mut receipt = writer.stage_live_network_child(3, next, live(adjacent.clone()));
    let incoming = next_image(next_start, 0x8000);
    assert!(receipt.try_recv().is_err());
    writer.publish().unwrap();
    assert_eq!(updates.apply(&mut execution, 1), 1);
    assert_eq!(receipt.try_recv(), Ok(Some(next)));
    publisher.publish(incoming);
    crate::fabric::turn(&mut actor);
    assert_eq!(inbox.try_receive().unwrap().packet.position, next_start);
    lifetime().cutoff.fence();
    let following = next_image(next_start + 1, 0x8001);
    assert!(!image().live(now));
    assert!(following.live(now));
    publisher.publish(image());
    publisher.publish(following);
    crate::fabric::turn(&mut actor);
    let delivered = inbox.try_receive().unwrap();
    assert_eq!(delivered.packet.position, next_start + 1);
    assert_eq!(
        delivered.packet.parent().unwrap().path.cutoff.id(),
        adjacent.id()
    );
    assert!(inbox.try_receive().is_none());

    writer.stage(
        4,
        ShardUpdateOp::RetireRoute {
            address: destination,
        },
    );
    let mut delayed = writer.stage_live_network_child(4, child, lifetime());
    writer.publish().unwrap();
    assert_eq!(updates.apply(&mut execution, 1), 1);
    assert_eq!(delayed.try_recv(), Ok(None));
}

pub(crate) struct DirectRtpOrigin {
    execution: ShardExecution,
    handle: ParticipantHandle,
}

impl DirectRtpOrigin {
    pub(crate) fn new(sender: ConnectionConfig) -> Self {
        let shard = ShardId::new(1);
        let anchor = WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, Instant::now());
        let mut execution = ShardExecution::new(shard, 2, anchor);
        let id = sender.connection_id;
        let address = NodeTransportAddress::new(TransportRoute::new(shard, 1), 1);
        assert!(execution.add_participant(address, sender));
        let handle = execution.registry.resolve_connection(id).unwrap();
        Self { execution, handle }
    }

    pub(crate) fn with_sink(
        &mut self,
    ) -> (
        &mut crate::participant::Connection,
        crate::shard::events::PipelineSinkRef<'_>,
    ) {
        FabricRtpFixture::participant_with_sink(&mut self.execution, self.handle)
    }

    pub(crate) fn take_publication(&mut self) -> Option<crate::track::Track> {
        while let Some(event) = self.execution.pipeline.pop_participant_event() {
            if let crate::shard::events::ParticipantEvent::Control(ShardEvent::TrackPublished(
                track,
            )) = event
            {
                return Some(track);
            }
        }
        None
    }

    pub(crate) fn fire_timers(&mut self, now: Instant) {
        self.execution.fire_timers(now);
    }

    pub(crate) fn poll_refresh(&mut self, now: Instant) -> bool {
        if self
            .execution
            .poll_other_inputs(&mut Context::from_waker(std::task::Waker::noop()))
            .is_pending()
        {
            return false;
        }
        let owner = self.execution.registry.resolve_mut(self.handle).unwrap();
        ShardExecution::poll_direct_refreshes(&mut self.execution.runtime, owner, now);
        true
    }
}

pub(crate) struct DirectRtpFixture {
    udp: crate::participant::batcher::UdpBatch,
    pub(crate) origin: DirectRtpOrigin,
    execution: ShardExecution,
    receiver: ParticipantHandle,
    driver: pulsebeam_runtime::rt::ManagedService<crate::fabric::Driver>,
    grants: crate::route::fabric::subscriber::Interests,
    publication: PublicationKey,
    source: crate::fabric::Source,
    selected_encoding: Option<crate::route::fabric::RtpSourceEncoding>,
}

impl DirectRtpFixture {
    pub(crate) fn new(
        mut origin: DirectRtpOrigin,
        mut receiver: ConnectionConfig,
        publication: PublicationKey,
    ) -> Self {
        let now = Instant::now();
        let anchor = WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now);
        let mut execution = ShardExecution::new(ShardId::new(0), 2, anchor);
        let receiver_id = receiver.connection_id;
        receiver.resources.bind_fixture_receiver(publication);
        let address = NodeTransportAddress::new(TransportRoute::new(execution.shard_id, 1), 1);
        assert!(execution.add_participant(address, receiver));
        let receiver = execution.registry.resolve_connection(receiver_id).unwrap();
        assert_eq!(
            origin.handle, receiver,
            "arena-local handles must alias for this witness"
        );
        let mut control = crate::fabric::Control::new();
        let mut spawned = control.capture_publication_actor();
        origin.execution.runtime.fabric = Some(control.clone());
        execution.runtime.fabric = Some(control);
        let owner = origin
            .execution
            .registry
            .resolve_mut(origin.handle)
            .unwrap()
            .connection_id;
        origin
            .execution
            .runtime
            .install_track(publication, None, Some(origin.handle), None);
        assert!(origin.execution.apply_participant_effect(
            owner,
            crate::participant::ParticipantEffect::TrackPublished {
                publication_id: publication
            }
        ));
        let (source, emission, encoding) = loop {
            match origin
                .execution
                .pipeline
                .pop_shard_event()
                .expect("applied RTC receive binding must expose the source")
            {
                ShardEvent::LocalFabricRtpSourceReady {
                    meta,
                    encoding,
                    source,
                } => {
                    assert_eq!(meta.id, publication);
                    break (source.clone(), source.emission(), encoding);
                }
                _ => continue,
            }
        };
        let driver = spawned.try_recv().unwrap();
        Self {
            udp: crate::participant::batcher::UdpBatch::new(8),
            origin,
            execution,
            receiver,
            driver: pulsebeam_runtime::rt::ManagedService::without_socket(driver),
            grants: Default::default(),
            publication,
            source,
            selected_encoding: (matches!(
                emission.profile(),
                Profile::H264 | Profile::Av1 | Profile::Vp9
            ) && emission.selects_dd_encoding())
            .then_some(encoding),
        }
    }

    pub(crate) fn install(&mut self) {
        self.set_receivers(&[None]);
    }

    pub(crate) fn install_import(
        &mut self,
    ) -> (crate::fabric::PublicationActor, crate::fabric::Publisher) {
        let fabric = self.execution.runtime.fabric.as_mut().unwrap();
        let mut launched = fabric.capture_publication_actor();
        let actor = fabric.publication_actor(self.publication).unwrap();
        let publisher = actor.publisher(self.source.emission(), None, None).unwrap();
        self.driver =
            pulsebeam_runtime::rt::ManagedService::without_socket(launched.try_recv().unwrap());
        self.source = publisher.source();
        self.install();
        self.drive_fabric();
        (actor, publisher)
    }

    pub(crate) fn set_receivers(&mut self, references: &[Option<u64>]) {
        use crate::route::fabric::subscriber::Target;
        let connection = self.receiver().connection_id;
        let targets = references
            .iter()
            .map(|&receiver| Target {
                connection,
                receiver,
            })
            .collect();
        let change = self.grants.replace(self.publication, &targets);
        self.execution.apply_fabric_interests(&FabricInterests {
            publication: self.publication,
            revoke: change.closed,
            cutoff: None,
            subscribe: Vec::new(),
        });
        for grant in change.opened {
            self.execution
                .apply_lifecycle_op(&ShardUpdateOp::InstallDirectRtp {
                    shard: self.execution.shard_id,
                    selected_encoding: grant.target().receiver.and(self.selected_encoding),
                    grant,
                    source: self.source.clone(),
                });
        }
        assert!(
            self.execution
                .runtime
                .track_handle(self.publication)
                .is_none()
        );
    }

    pub(crate) fn receiver(&mut self) -> &mut crate::participant::Connection {
        self.execution.registry.resolve_mut(self.receiver).unwrap()
    }

    pub(crate) fn available_ingress(&self) -> usize {
        self.source.available_ingress()
    }

    pub(crate) fn drive_fabric(&mut self) {
        crate::fabric::turn(&mut self.driver);
    }

    pub(crate) fn poll_wake(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        self.execution.poll_other_inputs(cx)
    }

    pub(crate) fn stage_udp(&mut self, handoff: Handoff) {
        assert!(self.authorizes(handoff));
        let execution = &mut self.execution;
        let receiver = execution.registry.resolve_mut(self.receiver).unwrap();
        receiver.dispatch_staged_media();
        assert!(self.udp.fill(&mut receiver.take_udp_work()));
    }

    pub(crate) fn submit_udp(&mut self, handoff: Handoff, mut accept: impl FnMut(&[u8])) {
        self.stage_udp(handoff);
        let execution = &mut self.execution;
        let accepted = self.udp.submit(|offered| {
            for packet in offered {
                accept(packet.payload);
            }
            offered.len()
        });
        assert_ne!(accepted, 0);
        let owner = execution.registry.resolve_mut(self.receiver).unwrap();
        assert!(owner.handoff_pending(handoff.id));
        assert!(owner.poll_udp_receipt());
        assert!(!owner.handoff_pending(handoff.id));
    }

    pub(crate) fn assert_udp_refused(&mut self, handoff: Handoff) {
        let execution = &mut self.execution;
        let owner = execution.registry.resolve_mut(self.receiver).unwrap();
        assert!(
            owner.handoff_pending(handoff.id),
            "the carrier has not observed the revoke yet"
        );
        assert!(!owner.poll_udp_receipt());
        let accepted = self
            .udp
            .submit(|_| panic!("revoked media must not reach socket submission"));
        assert_eq!(accepted, 0);
        assert!(owner.poll_udp_receipt());
        assert!(!owner.handoff_pending(handoff.id));
    }

    pub(crate) fn revoke_before_udp_submission(&mut self, handoff: Handoff) {
        self.stage_udp(handoff);
        let change = self.grants.replace(self.publication, &Default::default());
        self.assert_udp_refused(handoff);
        self.execution.apply_fabric_interests(&FabricInterests {
            publication: self.publication,
            revoke: change.closed,
            cutoff: None,
            subscribe: Vec::new(),
        });
    }

    pub(crate) fn prove_scoped_tcp_cutoff(&mut self, handoff: Handoff, receiver: Option<u64>) {
        use crate::route::fabric::subscriber::Target;
        use crate::shard_update::{PacketCutoff, new_shard_update};
        use pulsebeam_runtime::sync::oneshot::error::TryRecvError::Empty;

        assert!(self.authorizes(handoff));
        let connection = self.receiver().connection_id;
        let exact = self
            .grants
            .get(
                self.publication,
                Target {
                    connection,
                    receiver,
                },
            )
            .unwrap();
        let execution = &mut self.execution;
        let shard = execution.shard_id;
        let address = NodeTransportAddress::new(TransportRoute::new(shard, 1), 1);
        let local = "127.0.0.1:6000".parse().unwrap();
        let remote = "127.0.0.1:5000".parse().unwrap();
        let (flow, _outbound, drained) = crate::ice_tcp::fixture_with_drain(address, local, remote);
        let stop = flow.cancellation();
        let flow_id = flow.route.id;
        assert!(execution.bind_tcp_flow(self.receiver, flow));
        let (other, _other_outbound, _other_drain) =
            crate::ice_tcp::fixture_with_drain(address, local, "127.0.0.1:5001".parse().unwrap());
        let other_stop = other.cancellation();
        assert!(execution.bind_tcp_flow(self.receiver, other));
        let (mut write, offered) = pulsebeam_runtime::rt::FrameReceipt::channel();
        // Hold the writer at the socket boundary for this actual RTC ticket. The
        // ICE-TCP scripted writer test exercises the partial bytes at that boundary.
        assert!(
            execution
                .registry
                .resolve_mut(self.receiver)
                .unwrap()
                .writes
                .track_flow_frame(
                    flow_id,
                    TcpFrame {
                        handoff,
                        grant: Some(exact.clone()),
                        cutoff: None,
                    },
                    offered,
                )
        );

        let revoked = self.grants.replace(self.publication, &Default::default());
        assert!(revoked.closed[0].same_grant(&exact));
        let key = PacketCutoff {
            connection,
            reference: receiver.unwrap_or(1),
        };
        // Native disable can close its grant without requesting a physical receipt.
        let mark_revocation = receiver.is_none().then_some(key);
        let (mut updates, rx) = new_shard_update(shard);
        let mut application = crate::shard::updates::ShardUpdateApplication::new(shard, rx);
        updates.stage_interests(
            1,
            FabricInterests {
                publication: self.publication,
                revoke: revoked.closed,
                cutoff: mark_revocation,
                subscribe: Vec::new(),
            },
        );
        let mut applied = updates.stage_cutoff(1);
        let mut retired = updates.stage_packet_cutoff(1, key);
        updates.publish();
        assert_eq!(application.apply(execution, 1), 1);
        assert!(applied.try_recv().is_ok());
        assert!(!stop.is_cancelled());
        assert!(
            write
                .poll_cancelled(&mut Context::from_waker(std::task::Waker::noop()))
                .is_ready()
        );
        drop(write);
        assert!(!other_stop.is_cancelled());
        assert!(matches!(retired.try_recv(), Err(Empty)));

        self.set_receivers(&[receiver]);
        self.drive_fabric();
        let exact_successor = self
            .receiver()
            .take_direct_install_reports()
            .next()
            .unwrap()
            .authority;
        assert!(exact_successor.is_live());
        updates.stage_interests(
            2,
            FabricInterests {
                publication: self.publication,
                revoke: vec![exact],
                cutoff: mark_revocation,
                subscribe: Vec::new(),
            },
        );
        let mut repeated = updates.stage_packet_cutoff(2, key);
        let mut unrelated = updates.stage_packet_cutoff(
            2,
            PacketCutoff {
                connection,
                reference: if key.reference == 1 { 2 } else { 1 },
            },
        );
        updates.publish();
        let execution = &mut self.execution;
        assert_eq!(application.apply(execution, 1), 1);
        let owner = execution.registry.resolve_mut(self.receiver).unwrap();
        assert!(!owner.poll_tcp_receipt(|_| unreachable!()));
        assert!(matches!(retired.try_recv(), Err(Empty)));
        assert!(matches!(repeated.try_recv(), Err(Empty)));
        assert!(unrelated.try_recv().is_ok());
        assert!(stop.is_cancelled());
        let now = Instant::now();
        while execution.registry.begin(now, 64) > 0 {
            while execution.registry.schedule.pop().is_some() {}
        }
        drained.send(()).unwrap();
        assert_eq!(execution.registry.begin(now, 64), 1);
        assert_eq!(execution.registry.schedule.pop(), Some(self.receiver));
        let owner = execution.registry.resolve_mut(self.receiver).unwrap();
        assert!(owner.poll_tcp_receipt(|frame| {
            ShardExecution::settle_frame(&mut execution.packet_drains, frame);
        }));
        assert!(retired.try_recv().is_ok());
        assert!(repeated.try_recv().is_ok());
        assert!(!other_stop.is_cancelled());
        assert!(exact_successor.is_live());
    }

    pub(crate) fn handoff(&mut self) -> Option<Handoff> {
        self.receiver().staged_handoff()
    }

    fn authorizes(&mut self, handoff: Handoff) -> bool {
        self.receiver().authorizes(handoff)
    }
}

pub(crate) struct FabricRtpFixture {
    udp: crate::participant::batcher::UdpBatch,
    execution: ShardExecution,
    cross_shard: Option<ShardExecution>,
    publisher: ParticipantHandle,
    receiver: ParticipantHandle,
}

impl FabricRtpFixture {
    pub(crate) fn set_fabric(&mut self, fabric: crate::fabric::Control) {
        self.execution.runtime.fabric = Some(fabric);
    }

    pub(crate) fn anchor_clock(
        &mut self,
        at: Instant,
        global: pulsebeam_clock::time::GlobalInstant,
    ) {
        for execution in self.cross_shard.iter_mut().chain([&mut self.execution]) {
            execution.global_clock = Some(crate::clock::reference::ShardClock::fixture(at, global));
        }
    }

    pub(crate) fn new(
        publisher: ConnectionConfig,
        receiver: ConnectionConfig,
        now: Instant,
        split: bool,
    ) -> Self {
        let origin_id = ShardId::new(1);
        let receiver_shard = ShardId::new(0);
        let anchor = WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now);
        let mut origin = ShardExecution::new(origin_id, 2, anchor);
        let mut execution = ShardExecution::new(receiver_shard, 2, anchor);
        let publisher_id = publisher.connection_id;
        let receiver_id = receiver.connection_id;
        let sender = if split { &mut origin } else { &mut execution };
        assert!(sender.add_participant(
            NodeTransportAddress::new(TransportRoute::new(sender.shard_id, 2), 1),
            publisher,
        ));
        assert!(execution.add_participant(
            NodeTransportAddress::new(TransportRoute::new(receiver_shard, 1), 1),
            receiver,
        ));
        let receiver = execution.registry.resolve_connection(receiver_id).unwrap();
        let (cross_shard, publisher) = if split {
            let handle = origin.registry.resolve_connection(publisher_id).unwrap();
            (Some(origin), handle)
        } else {
            (
                None,
                execution.registry.resolve_connection(publisher_id).unwrap(),
            )
        };
        Self {
            udp: crate::participant::batcher::UdpBatch::new(8),
            execution,
            cross_shard,
            publisher,
            receiver,
        }
    }

    pub(crate) fn install_stock(
        &mut self,
        publication: PublicationKey,
        ingress: crate::rtp::fabric_ingress::RtpIngress,
    ) -> (
        pulsebeam_runtime::rt::ManagedService<crate::fabric::Driver>,
        Option<crate::fabric::Subscriber>,
    ) {
        use crate::route::fabric::subscriber::Subscriber as Grant;
        let mut control = crate::fabric::Control::new();
        let mut spawned = control.capture_publication_actor();
        let publisher = self.publisher;
        let connection = self.publisher().connection_id;
        let origin = self.publisher_execution();
        origin.runtime.fabric = Some(control.clone());
        let track = origin
            .runtime
            .install_track(publication, None, Some(publisher), None);
        assert!(origin.apply_participant_effect(
            connection,
            crate::participant::ParticipantEffect::TrackPublished {
                publication_id: publication
            }
        ));
        let (_, source) = origin
            .install_local_rtp_ingress(track, publisher, ingress)
            .unwrap();
        let mut driver =
            pulsebeam_runtime::rt::ManagedService::without_socket(spawned.try_recv().unwrap());
        let observer = self.cross_shard.as_ref().map(|_| {
            assert!(self.execution.runtime.track_handle(publication).is_none());
            let id = ConnectionId::new();
            let (sink, subscriber) = control.subscriber(id, None).unwrap();
            control
                .try_install(&source, &sink, Grant::new(id, publication))
                .unwrap();
            subscriber
        });
        self.execution.runtime.fabric = Some(control);
        self.install_receiver(publication, source);
        crate::fabric::turn(&mut driver);
        (driver, observer)
    }

    pub(crate) fn install_receiver(
        &mut self,
        publication: PublicationKey,
        source: crate::fabric::Source,
    ) {
        use crate::route::fabric::subscriber::Subscriber as Grant;
        let receiver = self.receiver().connection_id;
        self.execution
            .apply_lifecycle_op(&ShardUpdateOp::InstallDirectRtp {
                shard: self.execution.shard_id,
                selected_encoding: None,
                grant: Grant::new(receiver, publication),
                source,
            });
        assert!(self.receiver().has_direct_whep_rtp(publication));
    }

    pub(crate) fn poll_stock_feedback(&mut self, now: Instant) {
        let handle = self.publisher;
        let origin = self.publisher_execution();
        let owner = origin.registry.resolve_mut(handle).unwrap();
        ShardExecution::poll_direct_refreshes(&mut origin.runtime, owner, now);
    }

    fn publisher_execution(&mut self) -> &mut ShardExecution {
        if let Some(cross) = &mut self.cross_shard {
            return cross;
        }
        &mut self.execution
    }

    pub(crate) fn verify_opus_anchor(
        &mut self,
        publication: PublicationKey,
        now: Instant,
        expected: u64,
    ) {
        use crate::shard_update::PublisherAnchor;
        let connection = self.publisher().connection_id;
        let other = self.receiver().connection_id;
        let owner = self.publisher_execution();
        let track = owner.runtime.track_handle(publication).unwrap();
        let handle = owner.runtime.fabric_source_for_track(track).unwrap();
        let source = owner.runtime.direct_source(handle).unwrap();
        let anchor = PublisherAnchor {
            publication,
            connection,
            incarnation: source.incarnation(),
            emission: source.emission(),
        };
        assert_eq!(
            owner
                .sample_publisher_anchor(anchor, now)
                .map(|sample| sample.sequence),
            Some(expected)
        );
        for wrong in [
            PublisherAnchor {
                connection: other,
                ..anchor
            },
            PublisherAnchor {
                incarnation: std::num::NonZeroU64::new(anchor.incarnation.get() + 1).unwrap(),
                ..anchor
            },
            PublisherAnchor {
                emission: Emission::new(Profile::Opus, &[ExtensionKind::AudioLevel]).unwrap(),
                ..anchor
            },
        ] {
            assert_eq!(owner.sample_publisher_anchor(wrong, now), None);
        }
        assert!(
            owner
                .sample_publisher_anchor(anchor, now + std::time::Duration::from_secs(1))
                .is_none()
        );
    }

    pub(crate) fn sample_data_publisher_anchor(
        &mut self,
        publisher: crate::shard_update::PublisherAnchor,
    ) -> Option<u64> {
        let shard = self.execution.shard_id;
        let (mut writer, reader) = crate::shard_update::new_shard_update(shard);
        if let Some(track) = self.execution.runtime.track_handle(publisher.publication) {
            assert!(
                self.execution
                    .runtime
                    .fabric_source_for_track(track)
                    .is_none(),
                "local topics must not reserve peer history"
            );
        }
        let mut receipt = writer.stage_publisher_anchor(1, publisher);
        writer.publish().unwrap();
        let mut updates = crate::shard::updates::ShardUpdateApplication::new(shard, reader);
        assert_eq!(updates.apply(&mut self.execution, 1), 1);
        receipt.try_recv().unwrap().map(|sample| sample.sequence)
    }

    #[cfg(feature = "transport-conformance")]
    pub(crate) fn publisher_shard(&mut self) -> ShardId {
        self.publisher_execution().shard_id
    }

    pub(crate) fn publisher(&mut self) -> &mut crate::participant::Connection {
        let publisher = self.publisher;
        self.publisher_execution()
            .registry
            .resolve_mut(publisher)
            .unwrap()
    }

    pub(crate) fn receiver(&mut self) -> &mut crate::participant::Connection {
        self.execution.registry.resolve_mut(self.receiver).unwrap()
    }

    pub(crate) fn splice_publishers(
        &mut self,
        publication: PublicationKey,
    ) -> (crate::fabric::Publisher, crate::fabric::Publisher) {
        self.publisher_execution()
            .runtime
            .splice_publishers(publication)
    }

    pub(crate) fn publisher_with_sink(
        &mut self,
    ) -> (
        &mut crate::participant::Connection,
        crate::shard::events::PipelineSinkRef<'_>,
    ) {
        let publisher = self.publisher;
        Self::participant_with_sink(self.publisher_execution(), publisher)
    }

    pub(crate) fn receiver_with_sink(
        &mut self,
    ) -> (
        &mut crate::participant::Connection,
        crate::shard::events::PipelineSinkRef<'_>,
    ) {
        Self::participant_with_sink(&mut self.execution, self.receiver)
    }

    fn participant_with_sink(
        execution: &mut ShardExecution,
        handle: ParticipantHandle,
    ) -> (
        &mut crate::participant::Connection,
        crate::shard::events::PipelineSinkRef<'_>,
    ) {
        let receiver = execution.registry.resolve_mut(handle).unwrap();
        let mut sink = execution.pipeline.polling_sink(
            crate::shard::events::ParticipantBinding {
                participant_id: receiver.participant_id,
                connection_id: receiver.connection_id,
                handle,
            },
            &mut execution.runtime,
        );
        sink.media_clock = execution.global_clock.as_mut();
        (receiver, sink)
    }

    pub(crate) fn take_published_track(
        &mut self,
        publication: crate::entity::PublicationKey,
    ) -> Option<crate::track::Track> {
        while let Some(event) = self.execution.pipeline.pop_shard_event() {
            if let ShardEvent::TrackPublished(track) = event
                && track.id() == publication
            {
                return Some(track);
            }
        }
        None
    }

    pub(crate) fn flush_receiver_feedback(&mut self) {
        self.execution.flush_participant_events(64);
    }

    pub(crate) fn receiver_handoff_staged(&mut self) -> bool {
        self.execution
            .registry
            .resolve_mut(self.receiver)
            .unwrap()
            .staged_handoff()
            .is_some()
    }

    pub(crate) fn receiver_datagrams_queued(&self) -> bool {
        !self.udp.is_empty()
    }

    pub(crate) fn queue_receiver_datagrams(&mut self) {
        let execution = &mut self.execution;
        let receiver = execution.registry.resolve_mut(self.receiver).unwrap();
        receiver.dispatch_staged_media();
        assert!(self.udp.fill(&mut receiver.take_udp_work()));
    }

    #[cfg(feature = "transport-conformance")]
    pub(crate) fn flush_receiver_udp(&mut self, socket: &mut pulsebeam_udp::UdpSocket) -> bool {
        self.queue_receiver_datagrams();
        let accepted = self.udp.flush_checked(socket) != 0;
        assert!(self.receiver().poll_udp_receipt());
        accepted
    }

    pub(crate) fn submit_receiver(
        &mut self,
        send: impl FnOnce(&[pulsebeam_udp::SendDatagram<'_>]) -> usize,
    ) {
        self.queue_receiver_datagrams();
        self.udp.submit(send);
        assert!(self.receiver().poll_udp_receipt());
    }
}

fn participant(
    execution: &mut ShardExecution,
    slot: u32,
    name: &str,
) -> (ConnectionId, NodeTransportAddress, ParticipantHandle) {
    let connection_id = ConnectionId::new();
    let address = NodeTransportAddress::new(TransportRoute::new(execution.shard_id, slot), 1);
    assert!(execution.add_participant(
        address,
        ConnectionConfig {
            scope: ProjectRoomKey::fixture(RoomId::new("fabric-candidate").unwrap()).into(),
            participant_id: ParticipantId::new(name).unwrap(),
            connection_id,
            profile: SignalingProtocol::State,
            authorization_expiry: None,
            rtc: crate::control::application_only_test_connection().into(),
            resources: NegotiatedResources::empty_for_test(),
        }
    ));
    (
        connection_id,
        address,
        execution
            .registry
            .resolve_connection(connection_id)
            .unwrap(),
    )
}

#[test]
fn wan_publisher_refresh_requires_a_live_exact_route_and_budget() {
    use std::num::NonZeroU32;

    use crate::shard_update::PublisherAnchor;
    use pulsebeam_core::fabric::wan::Window;
    use pulsebeam_runtime::time::Duration;

    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let start = Instant::now();
    let shard = ShardId::new(0);
    let mut execution = ShardExecution::new(
        shard,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, start),
    );
    let (connection, _, publisher) = participant(&mut execution, 1, "publisher");
    let publication = connection.fixture_publication(TrackKind::Video, "video");
    let track = execution
        .runtime
        .install_track(publication, None, Some(publisher), None);
    let emission = Emission::new(Profile::H264, &[]).unwrap();
    let source = execution
        .install_fabric_source(track, publisher, emission, NonZeroU32::new(123))
        .unwrap();
    let window = Window::new(Profile::H264, 0, 0, NonZeroU32::new(7).unwrap(), 0).unwrap();
    let expires_at = start + Duration::from_secs(4);
    let (mut fixture, peer, tx) = crate::link::wan_host::SendFixture::new(window, expires_at);
    let tx = fixture.publisher(peer, &tx);
    let now = Instant::now();
    let position = window.start();
    let lifetime = tx.cutoff();
    let parent = crate::link::wan_host::ParentSend {
        cutoff: lifetime,
        window,
    };
    assert!(
        parent
            .refresh(
                position + pulsebeam_core::fabric::wan::WINDOW_SPAN,
                expires_at
            )
            .is_none()
    );
    let request = parent.refresh(position, expires_at).unwrap();
    let runtime = &mut execution.runtime;
    assert!(!tx.request_refresh(request.clone(), now));
    let mut control = crate::fabric::Control::new();
    let mut launched = control.capture_publication_actor();
    runtime.fabric = Some(control);
    let (signal, mut inbox) =
        crate::fabric::RefreshInbox::channel(std::task::Waker::noop().clone(), true, false, false);
    runtime
        .attach_direct_publisher(source, None, Some(signal))
        .unwrap();
    let mut driver =
        pulsebeam_runtime::rt::ManagedService::without_socket(launched.try_recv().unwrap());
    let (reply, mut receipt) = pulsebeam_runtime::sync::oneshot::channel();
    let origin = runtime.direct_source(source).unwrap();
    execution.update_publisher_send(crate::shard_update::UpdatePublisherSend {
        shard,
        publisher: PublisherAnchor {
            publication,
            connection,
            incarnation: origin.incarnation(),
            emission,
        },
        tx: tx.clone(),
        result: reply,
    });
    assert!(!origin.has_exports());
    assert!(receipt.try_recv().is_err());
    assert!(!tx.request_refresh(request.clone(), now));
    crate::fabric::turn(&mut driver);
    assert!(receipt.try_recv().unwrap());
    assert!(origin.has_exports());
    let (duplicate, mut outcome) = pulsebeam_runtime::sync::oneshot::channel();
    origin.export(tx.clone(), duplicate);
    crate::fabric::turn(&mut driver);
    assert!(!outcome.try_recv().unwrap());
    let primary = execution.runtime.publisher_primary(source).unwrap();
    let mut refresh = crate::fabric::FabricRefresh::new(NonZeroU32::new(primary).unwrap());
    let send = |ssrc| {
        assert_eq!(ssrc, 123);
        true
    };
    assert!(tx.request_refresh(request.clone(), now));
    assert!(inbox.take(0, || false));
    assert!(refresh.request(now, send));
    let retry = now + crate::track::KEYFRAME_DEBOUNCE;
    assert!(tx.request_refresh(request.clone(), now));
    assert!(!inbox.take(0, || {
        refresh.blocked_until(retry - Duration::from_millis(1)) == Some(retry)
    }));
    assert!(inbox.take(0, || { refresh.blocked_until(retry).is_some() }));
    assert!(refresh.request(retry, send));
    assert!(tx.request_refresh(request.clone(), retry));
    tx.retire_publisher();
    crate::fabric::turn(&mut driver);
    assert!(!origin.has_exports());
    assert!(!inbox.take(0, || false));
    assert!(!tx.request_refresh(request, retry));
}
