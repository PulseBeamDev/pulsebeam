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
        8,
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
                purpose: pulsebeam_link::FabricPurpose::Live,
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
    let repair_ingress = FabricIngress {
        purpose: pulsebeam_link::FabricPurpose::RepairOnly,
        ..child.input.ingress
    };
    let mut wrong_purpose = writer.stage_live_network_child(
        2,
        LiveNetworkChild {
            destination: child.destination,
            input: crate::route::fabric::LiveInput {
                ingress: repair_ingress,
                ..child.input
            },
        },
        lifetime(),
    );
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
    assert_eq!(wrong_purpose.try_recv(), Ok(None));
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
                cutoff,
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
    let timing =
        crate::route::fabric::WindowTiming::new(position, child.input.emission, capture).unwrap();
    assert_eq!(timing.capture_for(position, &packet()), Some(capture));
    assert_eq!(timing.capture_for(1, &packet()), None);
    assert_eq!(
        timing.capture_for(position, &packet().with_position(0x7fff, 1)),
        None
    );
    let refused = Err(crate::route::fabric::local::Rejection::Binding);
    for wrong in [
        received(packet(), window, 1, binding.clone()),
        received(packet(), window, position, adjacent.clone()),
    ] {
        assert_eq!(
            execution
                .runtime
                .observe_network_media(destination, child.input.ingress, now, &wrong),
            refused
        );
    }
    let first = image();
    assert_eq!(
        execution
            .runtime
            .observe_network_media(destination, child.input.ingress, now, &first),
        Ok(None)
    );
    assert_eq!(
        execution
            .runtime
            .observe_network_media(destination, repair_ingress, now, &first),
        refused
    );
    publisher.publish(first.clone());
    publisher.publish(first);
    crate::fabric::turn(&mut actor);
    let delivered = inbox.try_receive().unwrap();
    assert_eq!(delivered.packet.position, position);
    assert_eq!(delivered.packet.parent().unwrap().cutoff.id(), binding.id());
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
    assert_eq!(
        execution
            .runtime
            .observe_network_media(destination, next.input.ingress, now, &incoming),
        refused
    );
    writer.publish().unwrap();
    assert_eq!(updates.apply(&mut execution, 1), 1);
    assert_eq!(receipt.try_recv(), Ok(Some(next)));
    assert_eq!(
        execution
            .runtime
            .observe_network_media(destination, next.input.ingress, now, &incoming),
        Ok(None)
    );
    publisher.publish(incoming);
    crate::fabric::turn(&mut actor);
    assert_eq!(inbox.try_receive().unwrap().packet.position, next_start);
    lifetime().cutoff.fence();
    let following = next_image(next_start + 1, 0x8001);
    assert_eq!(
        execution
            .runtime
            .observe_network_media(destination, next.input.ingress, now, &following),
        Ok(None)
    );
    assert_eq!(
        execution
            .runtime
            .observe_network_media(destination, child.input.ingress, now, &image()),
        refused
    );
    publisher.publish(image());
    publisher.publish(following);
    crate::fabric::turn(&mut actor);
    let delivered = inbox.try_receive().unwrap();
    assert_eq!(delivered.packet.position, next_start + 1);
    assert_eq!(
        delivered.packet.parent().unwrap().cutoff.id(),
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

#[cfg(feature = "transport-conformance")]
struct CrossShardRtpFixture {
    origin: ShardExecution,
    clock_origin: Instant,
    mailbox: Option<CrossShardRtpMailbox>,
}

#[cfg(feature = "transport-conformance")]
struct CrossShardRtpMailbox {
    binding: crate::route::fabric::ShardBinding,
    _links: pulsebeam_link::LinkControl<ShardFrame>,
    rx: pulsebeam_link::LinkRx<ShardFrame>,
}

pub(crate) struct FixtureRemoteRtp {
    _links: pulsebeam_link::LinkControl<ShardFrame>,
    rx: pulsebeam_link::LinkRx<ShardFrame>,
}

impl FixtureRemoteRtp {
    pub(crate) fn take_frame(&mut self) -> Option<pulsebeam_link::Received<ShardFrame>> {
        let mut frames = Vec::new();
        self.rx.try_recv_batch(&mut frames, 1);
        frames.pop()
    }
}

pub(crate) struct DirectRtpOrigin {
    execution: ShardExecution,
    handle: ParticipantHandle,
}

impl DirectRtpOrigin {
    pub(crate) fn new(sender: ConnectionConfig) -> Self {
        let shard = ShardId::new(1);
        let anchor = WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, Instant::now());
        let mut execution = ShardExecution::new(shard, 8, 2, anchor);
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

    pub(crate) fn assert_no_export(&mut self, now: Instant) {
        crate::shard_update::CompiledRoute::without_shard_offers(|| {
            assert_eq!(self.execution.flush_stream_buffers(now, 64), 0);
            self.execution.fire_timers(now);
        });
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
        let mut execution = ShardExecution::new(ShardId::new(0), 8, 2, anchor);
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
                    emission,
                    direct,
                    ..
                } => {
                    assert_eq!(meta.id, publication);
                    break (direct.unwrap(), emission, encoding);
                }
                _ => continue,
            }
        };
        let driver = spawned.try_recv().unwrap();
        Self {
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
        execution.dispatch_staged_media(self.receiver);
        let mut egress = ShardNetworkEgress {
            udp: &mut execution.udp_send_batch,
        };
        execution
            .registry
            .resolve_mut(self.receiver)
            .unwrap()
            .drain_network(&mut egress);
    }

    pub(crate) fn submit_udp(&mut self, handoff: Handoff, mut accept: impl FnMut(&[u8])) {
        self.stage_udp(handoff);
        let execution = &mut self.execution;
        let submission = execution.udp_send_batch.submit(
            |pending| {
                ShardExecution::authorize_media_handoff(
                    &execution.runtime,
                    &mut execution.registry,
                    pending,
                )
            },
            |offered| {
                for packet in offered {
                    accept(packet.payload);
                }
                offered.len()
            },
        );
        assert_eq!(submission.handoffs.as_slice(), &[(handoff, true)]);
        execution.resolve_media_submissions(submission.handoffs);
    }

    pub(crate) fn assert_udp_refused(&mut self, handoff: Handoff) {
        let execution = &mut self.execution;
        let owner = execution.registry.resolve_mut(self.receiver).unwrap();
        assert!(
            owner.handoff_pending(handoff.id),
            "the carrier has not observed the revoke yet"
        );
        let submission = execution.udp_send_batch.submit(
            |pending| {
                ShardExecution::authorize_media_handoff(
                    &execution.runtime,
                    &mut execution.registry,
                    pending,
                )
            },
            |_| panic!("revoked media must not reach socket submission"),
        );
        assert_eq!(submission.handoffs.as_slice(), &[(handoff, false)]);
        execution.resolve_media_submissions(submission.handoffs);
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
        let (write, offered) = oneshot::channel();
        // Hold the writer at the socket boundary for this actual RTC ticket. The
        // ICE-TCP scripted writer test exercises the partial bytes at that boundary.
        execution.writes.track_flow_frame(
            connection,
            flow_id,
            TcpFrame {
                handoff,
                grant: Some(exact.clone()),
                cutoff: None,
            },
            offered,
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
        assert!(stop.is_cancelled());
        assert!(write.is_closed());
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
        let mut cx = Context::from_waker(std::task::Waker::noop());
        execution.poll_writer_completions(&mut cx);
        assert!(matches!(retired.try_recv(), Err(Empty)));
        assert!(matches!(repeated.try_recv(), Err(Empty)));
        assert!(unrelated.try_recv().is_ok());
        drained.send(()).unwrap();
        assert!(execution.poll_writer_completions(&mut cx));
        assert!(retired.try_recv().is_ok());
        assert!(repeated.try_recv().is_ok());
        assert!(!other_stop.is_cancelled());
        assert!(exact_successor.is_live());
    }

    pub(crate) fn handoff(&mut self) -> Option<Handoff> {
        let receiver = self.receiver;
        self.receiver().staged_handoff(receiver)
    }

    fn authorizes(&mut self, handoff: Handoff) -> bool {
        ShardExecution::authorize_media_handoff(
            &self.execution.runtime,
            &mut self.execution.registry,
            handoff,
        )
    }
}

#[derive(Clone, Copy)]
struct FixtureRtpBinding {
    track: crate::keys::TrackHandle,
    source: FabricSourceHandle,
    branch: FabricLocalBranch,
}

pub(crate) struct FabricRtpFixture {
    execution: ShardExecution,
    #[cfg(feature = "transport-conformance")]
    cross_shard: Option<CrossShardRtpFixture>,
    publisher: ParticipantHandle,
    receiver: ParticipantHandle,
    emission: Emission,
    binding: Option<FixtureRtpBinding>,
    target: Option<pulsebeam_core::dd::evidence::DecodeTarget>,
}

impl FabricRtpFixture {
    pub(crate) fn set_fabric(&mut self, fabric: crate::fabric::Control) {
        self.execution.runtime.fabric = Some(fabric);
    }

    pub(crate) fn new(
        publisher: ConnectionConfig,
        receiver: ConnectionConfig,
        profile: Profile,
        refresh_ssrc: Option<std::num::NonZeroU32>,
    ) -> Self {
        Self::with_selection(publisher, receiver, profile, refresh_ssrc, None)
    }

    pub(crate) fn with_selection(
        publisher: ConnectionConfig,
        receiver: ConnectionConfig,
        profile: Profile,
        refresh_ssrc: Option<std::num::NonZeroU32>,
        target: Option<pulsebeam_core::dd::evidence::DecodeTarget>,
    ) -> Self {
        let now = Instant::now();
        let mut execution = ShardExecution::new(
            ShardId::new(0),
            8,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
        );
        let publisher_id = publisher.connection_id;
        let receiver_id = receiver.connection_id;
        let address =
            |slot| NodeTransportAddress::new(TransportRoute::new(ShardId::new(0), slot), 1);
        assert!(execution.add_participant(address(1), publisher));
        assert!(execution.add_participant(address(2), receiver));
        let publisher = execution.registry.resolve_connection(publisher_id).unwrap();
        let receiver = execution.registry.resolve_connection(receiver_id).unwrap();
        let kind = match profile {
            Profile::Opus => TrackKind::Audio,
            Profile::Data | Profile::Opaque => TrackKind::Data,
            Profile::H264 | Profile::Av1 | Profile::Vp8 | Profile::Vp9 => TrackKind::Video,
        };
        let publication_id = publisher_id.fixture_publication(kind, "fixture");
        let track = execution
            .runtime
            .install_track(publication_id, None, Some(publisher), None);
        execution.apply_fabric_interests(&FabricInterests::fixture(
            publication_id,
            Vec::new(),
            vec![receiver_id],
        ));
        execution.apply_plan(&TrackPlanUpdate {
            publication_id,
            plan: Some(TrackPlan::default()),
        });
        let extensions = target.map(|_| ExtensionKind::DependencyDescriptor);
        let emission = Emission::new(profile, extensions.as_slice()).unwrap();
        let source = execution
            .install_fabric_source(track, publisher, emission, refresh_ssrc)
            .unwrap();
        let branch = match target {
            Some(target) => execution
                .install_fabric_filtered_branch(track, source, receiver, emission, target, now),
            None => execution.install_fabric_branch(track, source, receiver, emission),
        }
        .unwrap();
        Self {
            execution,
            #[cfg(feature = "transport-conformance")]
            cross_shard: None,
            publisher,
            receiver,
            emission,
            binding: Some(FixtureRtpBinding {
                track,
                source,
                branch,
            }),
            target,
        }
    }

    pub(crate) fn attach_publisher_ingress_with_clock(
        &mut self,
        ingress: crate::rtp::fabric_ingress::RtpIngress,
        at: Instant,
        global: pulsebeam_clock::time::GlobalInstant,
    ) -> bool {
        let (source, publisher) = (self.binding().source, self.publisher);
        let execution = self.publisher_execution();
        execution.global_clock = Some(crate::clock::reference::ShardClock::fixture(at, global));
        execution.attach_fabric_ingress_at(source, publisher, ingress, at)
    }

    fn binding(&self) -> FixtureRtpBinding {
        self.binding.expect("fixture publication is routed")
    }

    #[cfg(feature = "transport-conformance")]
    pub(crate) fn across_shards(
        publisher: ConnectionConfig,
        receiver: ConnectionConfig,
        profile: Profile,
        now: Instant,
    ) -> Self {
        let origin_id = ShardId::new(1);
        let receiver_shard = ShardId::new(0);
        let anchor = WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now);
        let mut origin = ShardExecution::new(origin_id, 8, 2, anchor);
        let mut execution = ShardExecution::new(receiver_shard, 8, 2, anchor);
        let publisher_id = publisher.connection_id;
        let receiver_id = receiver.connection_id;
        assert!(origin.add_participant(
            NodeTransportAddress::new(TransportRoute::new(origin_id, 1), 1),
            publisher,
        ));
        assert!(execution.add_participant(
            NodeTransportAddress::new(TransportRoute::new(receiver_shard, 1), 1),
            receiver,
        ));
        let publisher = origin.registry.resolve_connection(publisher_id).unwrap();
        let receiver = execution.registry.resolve_connection(receiver_id).unwrap();
        Self {
            execution,
            cross_shard: Some(CrossShardRtpFixture {
                origin,
                clock_origin: now,
                mailbox: None,
            }),
            publisher,
            receiver,
            emission: Emission::new(profile, &[]).unwrap(),
            binding: None,
            target: None,
        }
    }

    #[cfg(feature = "transport-conformance")]
    fn install_cross_shard_publication(
        &mut self,
        publication: crate::entity::PublicationKey,
        refresh_ssrc: Option<std::num::NonZeroU32>,
    ) {
        use crate::route::{NodeRouteAddress, RouteId, fabric::ShardBinding};
        use crate::shard_update::CompiledRoute;
        use pulsebeam_link::{Destination, LinkControl, LinkTime};

        assert!(self.binding.is_none());
        let publisher_id = self.publisher().connection_id;
        let receiver_id = self.receiver().connection_id;
        let (publisher, receiver, emission) = (self.publisher, self.receiver, self.emission);
        let execution = &mut self.execution;
        let cross = self.cross_shard.as_mut().unwrap();
        let origin = &mut cross.origin;
        let source_track = origin
            .runtime
            .install_track(publication, None, Some(publisher), None);
        assert!(origin.apply_participant_effect(
            publisher_id,
            crate::participant::ParticipantEffect::TrackPublished {
                publication_id: publication
            },
        ));
        let source = origin
            .install_fabric_source(source_track, publisher, emission, refresh_ssrc)
            .unwrap();
        let address = NodeRouteAddress::new(RouteId::new(execution.shard_id, 1), 1);
        let binding = ShardBinding {
            destination: address,
            publication,
            origin: origin.shard_id,
            incarnation: origin.runtime.fabric_incarnation(source).unwrap(),
        };
        let mut links = LinkControl::new(|| LinkTime::from_nanos(0)).unwrap();
        let (port, mailbox) = links.create_port().unwrap();
        let (_, tx) = links
            .bind_send(Destination {
                port,
                tag: crate::link::delivery_tag(address),
            })
            .unwrap();
        let mut plan = TrackPlan::new(vec![address]);
        plan.compiled_remote.push(CompiledRoute {
            address,
            tx,
            clock_origin: cross.clock_origin,
        });
        origin.apply_plan(&TrackPlanUpdate {
            publication_id: publication,
            plan: Some(plan),
        });
        origin.apply_lifecycle_op(&ShardUpdateOp::BindShardFabricDestination { binding });

        let track = execution
            .runtime
            .install_track(publication, None, None, None);
        execution.apply_fabric_interests(&FabricInterests::fixture(
            publication,
            Vec::new(),
            vec![receiver_id],
        ));
        execution.apply_plan(&TrackPlanUpdate {
            publication_id: publication,
            plan: Some(TrackPlan::default()),
        });
        execution.apply_lifecycle_op(&ShardUpdateOp::InstallRoute {
            address,
            publication_id: publication,
        });
        execution.apply_lifecycle_op(&ShardUpdateOp::InstallShardFabricSource {
            binding,
            encoding: None,
            emission,
        });
        let imported = execution.runtime.shard_fabric_source(binding).unwrap();
        let branch = execution
            .install_fabric_branch(track, imported, receiver, emission)
            .unwrap();
        cross.mailbox = Some(CrossShardRtpMailbox {
            binding,
            _links: links,
            rx: mailbox,
        });
        self.binding = Some(FixtureRtpBinding {
            track,
            source,
            branch,
        });
    }

    fn publisher_execution(&mut self) -> &mut ShardExecution {
        #[cfg(feature = "transport-conformance")]
        if let Some(cross) = &mut self.cross_shard {
            return &mut cross.origin;
        }
        &mut self.execution
    }

    #[cfg(feature = "transport-conformance")]
    pub(crate) fn deliver_shard_fabric(
        &mut self,
        now: Instant,
        mut inspect: impl FnMut(&OwnedPacket),
    ) -> usize {
        use crate::shard::worker::bind_received_frame;

        struct IngressOnly;
        impl IngressTransport for IngressOnly {
            fn send_frame(&self, _: ShardId, _: ShardFrame) {
                panic!("AV1 ingress must not dispatch another shard frame");
            }
        }
        let cross = self.cross_shard.as_mut().unwrap();
        let mailbox = cross.mailbox.as_mut().unwrap();
        let mut batch = Vec::new();
        let received = mailbox.rx.try_recv_batch(&mut batch, 64);
        for mut frame in batch {
            let ShardFrame::Fabric(ref offer) = frame.packet else {
                panic!("expected typed Fabric offer")
            };
            assert_eq!(offer.binding, mailbox.binding);
            assert_eq!(offer.binding.origin, cross.origin.shard_id);
            assert_ne!(offer.binding.origin, self.execution.shard_id);
            inspect(&offer.packet);
            assert!(bind_received_frame(self.execution.shard_id, &mut frame));
            self.execution
                .on_shard_frames([frame.packet], now, &IngressOnly);
        }
        received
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

    pub(crate) fn use_negotiated_publication(
        &mut self,
        publication: crate::entity::PublicationKey,
        refresh_ssrc: Option<std::num::NonZeroU32>,
    ) {
        #[cfg(feature = "transport-conformance")]
        if self.cross_shard.is_some() {
            self.install_cross_shard_publication(publication, refresh_ssrc);
            return;
        }
        let old = self
            .execution
            .runtime
            .publication_id(self.binding().track)
            .unwrap();
        self.execution.apply_plan(&TrackPlanUpdate {
            publication_id: old,
            plan: None,
        });
        self.execution
            .apply_lifecycle_op(&ShardUpdateOp::RemoveTrackRuntime {
                publication_id: old,
            });
        let track =
            self.execution
                .runtime
                .install_track(publication, None, Some(self.publisher), None);
        let publisher = self.publisher().connection_id;
        let receiver = self.receiver().connection_id;
        assert!(self.execution.apply_participant_effect(
            publisher,
            crate::participant::ParticipantEffect::TrackPublished {
                publication_id: publication
            }
        ));
        self.execution
            .apply_fabric_interests(&FabricInterests::fixture(
                publication,
                Vec::new(),
                vec![receiver],
            ));
        self.execution.apply_plan(&TrackPlanUpdate {
            publication_id: publication,
            plan: Some(TrackPlan::default()),
        });
        let source = self
            .execution
            .install_fabric_source(track, self.publisher, self.emission, refresh_ssrc)
            .unwrap();
        let branch = self
            .execution
            .install_fabric_branch(track, source, self.receiver, self.emission)
            .unwrap();
        self.binding = Some(FixtureRtpBinding {
            track,
            source,
            branch,
        });
    }

    pub(crate) fn attach_publisher_ingress(
        &mut self,
        ingress: crate::rtp::fabric_ingress::RtpIngress,
    ) -> bool {
        let (source, publisher) = (self.binding().source, self.publisher);
        self.publisher_execution()
            .attach_fabric_ingress(source, publisher, ingress)
    }

    pub(crate) fn bind_publisher_mailbox(&mut self, now: Instant) -> FixtureRemoteRtp {
        use crate::route::{NodeRouteAddress, RouteId, fabric::ShardBinding};
        use crate::shard_update::CompiledRoute;
        let track = self.binding().track;
        let publication = self.execution.runtime.publication_id(track).unwrap();
        let shard = ShardId::new(1);
        let address = NodeRouteAddress::new(RouteId::new(shard, 2), 1);
        let mut links =
            pulsebeam_link::LinkControl::new(|| pulsebeam_link::LinkTime::from_nanos(0)).unwrap();
        let (port, rx) = links.create_port().unwrap();
        let (_, tx) = links
            .bind_send(pulsebeam_link::Destination {
                port,
                tag: crate::link::delivery_tag(address),
            })
            .unwrap();
        let mut plan = TrackPlan::new(vec![address]);
        plan.compiled_remote.push(CompiledRoute {
            address,
            tx,
            clock_origin: now,
        });
        self.execution.apply_plan(&TrackPlanUpdate {
            publication_id: publication,
            plan: Some(plan),
        });
        let binding = ShardBinding {
            destination: address,
            publication,
            origin: self.execution.shard_id,
            incarnation: self
                .execution
                .runtime
                .fabric_incarnation(self.binding().source)
                .unwrap(),
        };
        self.execution
            .apply_lifecycle_op(&ShardUpdateOp::BindShardFabricDestination { binding });
        FixtureRemoteRtp { _links: links, rx }
    }

    pub(crate) fn flush_publisher_media(&mut self, now: Instant) -> usize {
        self.publisher_execution().flush_stream_buffers(now, 64)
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
        self.flush_receiver_feedback_with_clock(Instant::now);
    }

    pub(crate) fn flush_receiver_feedback_with_clock(&mut self, now: impl Fn() -> Instant) {
        struct Local;
        impl IngressTransport for Local {
            fn send_frame(&self, _: ShardId, _: ShardFrame) {
                panic!("fixture must stay on one shard");
            }
        }
        self.execution
            .flush_participant_events_with_clock(&Local, 64, now);
    }

    pub(crate) fn offer(
        &mut self,
        now: Instant,
        arrival: Instant,
        sequence: u64,
        packet: OwnedPacket,
    ) {
        assert_eq!(
            self.offer_report(now, arrival, sequence, packet).enqueued,
            1
        );
    }

    pub(crate) fn offer_report(
        &mut self,
        now: Instant,
        arrival: Instant,
        sequence: u64,
        packet: OwnedPacket,
    ) -> Offers {
        self.execution
            .offer_fabric(
                self.binding().source,
                self.publisher,
                now,
                arrival,
                sequence,
                packet,
            )
            .unwrap()
    }

    pub(crate) fn bind_output(
        &mut self,
        leg: crate::rtp::fabric_egress::SenderLeg,
        metadata: crate::rtp::fabric_egress::SourceMetadata,
    ) -> bool {
        let branch = self.binding().branch;
        #[cfg(feature = "transport-conformance")]
        if let Some(cross) = &self.cross_shard {
            // Controlled AV1 fixture only: bypass production codec admission,
            // not the receiving shard's live branch and owner checks.
            let expected = cross.mailbox.as_ref().unwrap().binding;
            return matches!(self.execution.runtime.fabric_handoff_owner(branch, self.receiver),
                Some(crate::shard::router::FabricOwner::Shard(binding)) if binding == expected)
                && self
                    .execution
                    .attach_rtp_mapping(branch, self.receiver, leg, metadata);
        }
        self.execution
            .attach_fabric_rtp_egress(branch, self.receiver, leg, metadata)
    }

    pub(crate) fn write(
        &mut self,
        now: Instant,
        leg: &mut crate::rtp::fabric_egress::SenderLeg,
        metadata: crate::rtp::fabric_egress::SourceMetadata,
    ) {
        assert_eq!(self.try_write(now, leg, metadata), Ok(Some(())));
    }

    pub(crate) fn try_write(
        &mut self,
        now: Instant,
        leg: &mut crate::rtp::fabric_egress::SenderLeg,
        metadata: crate::rtp::fabric_egress::SourceMetadata,
    ) -> Result<Option<()>, crate::rtp::fabric_egress::AdmissionError> {
        self.execution
            .write_fabric_rtp(self.binding().branch, self.receiver, now, leg, metadata)
    }

    pub(crate) fn receiver_handoff_staged(&mut self) -> bool {
        self.execution
            .registry
            .resolve_mut(self.receiver)
            .unwrap()
            .staged_handoff(self.receiver)
            .is_some()
    }

    pub(crate) fn receiver_datagrams_queued(&self) -> bool {
        !self.execution.udp_send_batch.is_empty()
    }

    pub(crate) fn queue_receiver_datagrams(&mut self) {
        let execution = &mut self.execution;
        execution.dispatch_staged_media(self.receiver);
        let mut egress = ShardNetworkEgress {
            udp: &mut execution.udp_send_batch,
        };
        let receiver = execution.registry.resolve_mut(self.receiver).unwrap();
        receiver.drain_network(&mut egress);
        assert!(!receiver.network_pending());
    }

    #[cfg(feature = "transport-conformance")]
    pub(crate) fn flush_receiver_udp(&mut self, socket: &mut pulsebeam_udp::UdpSocket) -> bool {
        self.queue_receiver_datagrams();
        self.execution.flush_udp(socket)
    }

    pub(crate) fn submit_receiver(
        &mut self,
        send: impl FnOnce(&[pulsebeam_udp::SendDatagram<'_>]) -> usize,
    ) {
        self.queue_receiver_datagrams();
        let execution = &mut self.execution;
        let submission = execution.udp_send_batch.submit(
            |handoff| {
                ShardExecution::authorize_media_handoff(
                    &execution.runtime,
                    &mut execution.registry,
                    handoff,
                )
            },
            send,
        );
        execution.resolve_media_submissions(submission.handoffs);
    }

    pub(crate) fn reset_output(&mut self) {
        self.execution
            .reset_fabric_output(self.receiver, self.binding().branch);
    }

    pub(crate) fn renew_rtc_interest(&mut self, mid: crate::media::Mid) {
        let FixtureRtpBinding { track, branch, .. } = self.binding();
        let publication = self.execution.runtime.publication_id(track).unwrap();
        let connection = self.receiver().connection_id;
        self.execution.apply_fabric_interests_at(
            &FabricInterests::fixture(publication, vec![connection], vec![connection]),
            2,
        );
        assert!(
            self.execution
                .runtime
                .fabric_handoff_owner(branch, self.receiver)
                .is_none()
        );
        assert!(
            self.execution
                .runtime
                .rtp_subscription_for(self.receiver, branch)
                .is_none()
        );
        assert!(!self.receiver_handoff_staged());
        let slot = self.execution.runtime.rtp_subscription(self.receiver, mid);
        assert_ne!(slot.active, Some(branch));
        assert_ne!(slot.selected, Some(branch));
    }

    pub(crate) fn replace_source(&mut self) -> pulsebeam_rtc::MediaScope {
        let FixtureRtpBinding {
            track,
            source: old_source,
            ..
        } = self.binding();
        assert!(self.execution.runtime.retire_fabric_source(old_source));
        let source = self
            .execution
            .install_fabric_source(track, self.publisher, self.emission, None)
            .unwrap();
        let branch = match self.target {
            Some(target) => self.execution.install_fabric_filtered_branch(
                track,
                source,
                self.receiver,
                self.emission,
                target,
                Instant::now(),
            ),
            None => {
                self.execution
                    .install_fabric_branch(track, source, self.receiver, self.emission)
            }
        }
        .unwrap();
        self.binding = Some(FixtureRtpBinding {
            track,
            source,
            branch,
        });
        branch.scope().unwrap()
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

fn packet(sequence: u32) -> OwnedPacket {
    FabricPacket::new(
        Header {
            profile: Profile::Opus,
            marker: false,
            sequence,
            timestamp: 24,
        },
        &[],
        std::sync::Arc::from(&b"opaque"[..]),
    )
    .unwrap()
}

#[test]
fn opus_anchor_samples_only_the_exact_live_publisher_emission() {
    use crate::shard_update::PublisherAnchor;
    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let now = Instant::now();
    let mut execution = ShardExecution::new(
        ShardId::new(0),
        8,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
    );
    let (connection, _, publisher) = participant(&mut execution, 1, "publisher");
    let (other, _, _) = participant(&mut execution, 2, "not-publisher");
    let publication = connection.fixture_publication(TrackKind::Audio, "opus-anchor");
    let track = execution
        .runtime
        .install_track(publication, None, Some(publisher), None);
    let emission = Emission::new(Profile::Opus, &[]).unwrap();
    let source = execution
        .install_fabric_source(track, publisher, emission, None)
        .unwrap();
    let incarnation = execution.runtime.fabric_incarnation(source).unwrap();
    let query = || PublisherAnchor {
        publication,
        connection,
        incarnation,
        emission,
    };
    assert_eq!(execution.sample_publisher_anchor(query(), now), None);

    let sequence = u64::from(u32::MAX) + 2;
    execution
        .offer_fabric(source, publisher, now, now, sequence, packet(1))
        .unwrap();
    assert_eq!(
        execution
            .sample_publisher_anchor(query(), now)
            .map(|sample| sample.sequence),
        Some(sequence)
    );
    assert_eq!(
        execution.sample_publisher_anchor(
            PublisherAnchor {
                connection: other,
                ..query()
            },
            now
        ),
        None
    );
    assert_eq!(
        execution.sample_publisher_anchor(
            PublisherAnchor {
                incarnation: std::num::NonZeroU64::new(incarnation.get() + 1).unwrap(),
                ..query()
            },
            now
        ),
        None
    );
    assert_eq!(
        execution.sample_publisher_anchor(
            PublisherAnchor {
                emission: Emission::new(Profile::Opus, &[ExtensionKind::AudioLevel]).unwrap(),
                ..query()
            },
            now
        ),
        None
    );
    assert_eq!(
        execution.sample_publisher_anchor(query(), now + std::time::Duration::from_secs(1)),
        None
    );
    execution
        .runtime
        .fence_local_fabric_source(source, publisher);
    assert_eq!(execution.sample_publisher_anchor(query(), now), None);
}

#[test]
fn shard_mailbox_preserves_fabric_image_and_fences_rebound_sources() {
    use crate::route::{
        NodeRouteAddress, RouteId,
        fabric::{ShardBinding, ShardOffer},
    };
    use crate::shard::worker::{ShardFrame, bind_received_frame};
    use crate::shard_update::CompiledRoute;
    use pulsebeam_link::{Destination, LinkControl, LinkTime};
    use pulsebeam_runtime::time::Duration;

    struct Local;
    impl IngressTransport for Local {
        fn send_frame(&self, _: ShardId, _: ShardFrame) {
            panic!("a receiving shard must not re-originate the offer");
        }
    }

    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let now = Instant::now();
    let shard = ShardId::new(0);
    let mut execution = ShardExecution::new(
        shard,
        8,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
    );
    let (receiver_id, receiver_address, receiver) = participant(&mut execution, 1, "receiver");
    let origin = ShardId::new(1);
    let mut producer = ShardExecution::new(
        origin,
        8,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
    );
    let (publisher_id, _, publisher) = participant(&mut producer, 1, "publisher");
    assert_eq!(
        publisher, receiver,
        "the two arenas reuse the same numeric handle"
    );
    assert_ne!(publisher_id, receiver_id);
    let publication = publisher_id.fixture_publication(TrackKind::Video, "remote-fabric");
    let source_track = producer
        .runtime
        .install_track(publication, None, Some(publisher), None);
    let emission = Emission::new(Profile::H264, &[]).unwrap();
    let packet = |sequence| {
        let payload: std::sync::Arc<[u8]> = if sequence == 2 {
            let mut bytes = vec![0x65; 1188];
            bytes[1187] = 0xa5;
            bytes.into()
        } else {
            std::sync::Arc::from(&b"opaque"[..])
        };
        FabricPacket::new(
            Header {
                profile: Profile::H264,
                marker: sequence == 2,
                sequence,
                timestamp: 24,
            },
            &[],
            payload,
        )
        .unwrap()
    };
    let source = producer
        .install_fabric_source(source_track, publisher, emission, None)
        .unwrap();
    let track = execution
        .runtime
        .install_track(publication, None, None, None);
    execution.apply_fabric_interests(&FabricInterests::fixture(
        publication,
        Vec::new(),
        vec![receiver_id],
    ));
    execution.apply_plan(&TrackPlanUpdate {
        publication_id: publication,
        plan: Some(TrackPlan::default()),
    });
    assert_eq!(source_track, track);
    let address = NodeRouteAddress::new(RouteId::new(shard, 2), 1);
    let binding = ShardBinding {
        destination: address,
        publication,
        origin,
        incarnation: producer.runtime.fabric_incarnation(source).unwrap(),
    };
    let install =
        |execution: &mut ShardExecution, binding: ShardBinding, receiver: ParticipantHandle| {
            execution.apply_lifecycle_op(&ShardUpdateOp::InstallRoute {
                address: binding.destination,
                publication_id: publication,
            });
            execution.apply_lifecycle_op(&ShardUpdateOp::InstallShardFabricSource {
                binding,
                encoding: None,
                emission,
            });
            let source = execution.runtime.shard_fabric_source(binding).unwrap();
            execution
                .install_fabric_branch(track, source, receiver, emission)
                .unwrap()
        };
    let original = install(&mut execution, binding, receiver);
    let mut links = LinkControl::new(|| LinkTime::from_nanos(0)).unwrap();
    let (port, mut rx) = links.create_port().unwrap();
    let (_, tx) = links
        .bind_send(Destination {
            port,
            tag: crate::link::delivery_tag(address),
        })
        .unwrap();
    let route = CompiledRoute {
        address,
        tx,
        clock_origin: now,
    };
    let mut plan = TrackPlan::new(vec![address]);
    plan.compiled_remote.push(route.clone());
    producer.apply_plan(&TrackPlanUpdate {
        publication_id: publication,
        plan: Some(plan),
    });
    producer.apply_lifecycle_op(&ShardUpdateOp::BindShardFabricDestination { binding });
    let first = packet(1);
    let value = first.as_view();
    let offer = ShardOffer {
        binding,
        interests_through: 1,
        arrival: now,
        ready_at: None,
        sequence: 1,
        packet: value.clone().into_owned(),
    };
    let mut full = false;
    for _ in 0..2048 {
        if !route.offer_fabric(offer.clone()) {
            full = true;
            break;
        }
    }
    assert!(full);
    let blocked = producer
        .offer_fabric(source, publisher, now, now, 1, offer.packet.clone())
        .unwrap();
    assert_eq!((blocked.enqueued, blocked.full), (0, 1));

    // A retry after backpressure must not gain a newer receiver.
    let (new_viewer_id, _, new_viewer) = participant(&mut execution, 3, "new-viewer");
    execution.apply_fabric_interests_at(
        &FabricInterests::fixture(publication, Vec::new(), vec![new_viewer_id]),
        2,
    );
    assert!(
        execution
            .install_fabric_branch(track, original.source(), new_viewer, emission)
            .is_none()
    );
    let refresh = ShardUpdateOp::InstallShardFabricSource {
        binding,
        encoding: None,
        emission,
    };
    let bind = ShardUpdateOp::BindShardFabricDestination { binding };
    execution.apply_lifecycle_op_at(&refresh, 2);
    producer.apply_lifecycle_op_at(&bind, 2);
    let survivor = execution
        .install_fabric_branch(track, original.source(), new_viewer, emission)
        .unwrap();

    let mut frames = Vec::new();
    assert!(rx.try_recv_batch(&mut frames, 2048) > 0);
    frames.clear();
    let retry_at = now.checked_add(Duration::from_millis(1)).unwrap();
    let enqueue = |producer: &mut ShardExecution| {
        producer
            .offer_fabric(
                source,
                publisher,
                retry_at,
                retry_at,
                1,
                offer.packet.clone(),
            )
            .unwrap()
    };
    assert_eq!(enqueue(&mut producer).enqueued, 1);
    assert_eq!(enqueue(&mut producer).duplicates, 1);
    assert_eq!(rx.try_recv_batch(&mut frames, 2), 1);
    let mut received = frames.pop().unwrap();
    let ShardFrame::Fabric(ref attempt) = received.packet else {
        unreachable!()
    };
    assert_eq!(attempt.arrival, now);
    assert_eq!(attempt.interests_through, 1);
    let tag = received.tag;
    received.tag = crate::link::delivery_tag(NodeRouteAddress::new(RouteId::new(shard, 3), 1));
    assert!(!bind_received_frame(shard, &mut received));
    received.tag = tag;
    assert!(bind_received_frame(shard, &mut received));
    execution.on_shard_frames([received.packet], now, &Local);
    assert_eq!(
        execution.admit_fabric(original, receiver, now, |_, _, packet, _| {
            assert!(packet.same_content(&value));
            Ok::<_, ()>(())
        }),
        Ok(Some(()))
    );

    assert_eq!(
        execution.admit_fabric(survivor, new_viewer, now, |_, _, _, _| -> Result<(), ()> {
            panic!("retry reached a receiver that subscribed after the first offer")
        }),
        Ok(None)
    );

    let large = packet(2);
    assert_eq!(large.rtp_plaintext_len(), 1200);
    {
        use crate::participant::event::{FabricPublication, ParticipantSink};
        let owner = producer.registry.resolve_mut(publisher).unwrap();
        let mut sink =
            producer
                .pipeline
                .participant_sink(crate::shard::events::ParticipantBinding {
                    participant_id: owner.participant_id,
                    connection_id: owner.connection_id,
                    handle: publisher,
                });
        sink.publish_fabric_packet(FabricPublication {
            source,
            arrival: now,
            sequence: 2,
            packet: large.clone(),
        });
    }
    assert_eq!(producer.flush_stream_buffers(retry_at, 8), 1);
    // Move the receiving shard and its live mailbox together, with work
    // outstanding. Execution placement must not change routing identity.
    let (mut execution, mut rx) = std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let mut batch = Vec::new();
                assert_eq!(rx.try_recv_batch(&mut batch, 2), 1);
                let mut moved = batch.pop().unwrap();
                assert!(bind_received_frame(shard, &mut moved));
                execution.on_shard_frames([moved.packet], retry_at, &Local);
                assert_eq!(
                    execution.admit_fabric(original, receiver, retry_at, |_, seq, image, _| {
                        assert_eq!(seq, 2);
                        assert!(image.same_content(&large.as_view()));
                        assert_eq!(image.header(), large.header());
                        Ok::<_, ()>(())
                    }),
                    Ok(Some(()))
                );
                (execution, rx)
            })
            .join()
            .unwrap()
    });

    // The new receiver can receive fresh work without disrupting the old match.
    assert_eq!(
        execution.admit_fabric(survivor, new_viewer, retry_at, |_, sequence, _, _| {
            Ok::<_, ()>(sequence)
        }),
        Ok(Some(2))
    );
    let old_source = original.source();

    // Removing and re-adding the same live connection cannot grant it the
    // entitlement of mailbox work sent before the removal.
    assert_eq!(
        producer
            .offer_fabric(source, publisher, retry_at, retry_at, 3, packet(3))
            .unwrap()
            .enqueued,
        1
    );
    execution.apply_fabric_interests_at(
        &FabricInterests::fixture(publication, vec![receiver_id], vec![receiver_id]),
        3,
    );
    assert!(
        execution
            .install_fabric_branch(track, old_source, receiver, emission)
            .is_none()
    );
    execution.apply_lifecycle_op_at(&refresh, 3);
    producer.apply_lifecycle_op_at(&bind, 3);
    let rebound = execution
        .install_fabric_branch(track, old_source, receiver, emission)
        .unwrap();
    let read_sequence = |_: &mut crate::participant::Connection, sequence, _: PacketView<'_>, _| {
        Ok::<_, ()>(sequence)
    };
    assert_eq!(rx.try_recv_batch(&mut frames, 1), 1);
    execution.on_shard_frames([frames.pop().unwrap().packet], retry_at, &Local);
    assert_eq!(
        execution.admit_fabric(survivor, new_viewer, retry_at, read_sequence),
        Ok(Some(3))
    );
    assert_eq!(
        execution.admit_fabric(rebound, receiver, retry_at, read_sequence),
        Ok(None)
    );

    assert_eq!(
        producer
            .offer_fabric(source, publisher, retry_at, retry_at, 4, packet(4))
            .unwrap()
            .enqueued,
        1
    );
    assert_eq!(rx.try_recv_batch(&mut frames, 1), 1);
    execution.on_shard_frames([frames.pop().unwrap().packet], retry_at, &Local);
    assert_eq!(
        execution.admit_fabric(survivor, new_viewer, retry_at, read_sequence),
        Ok(Some(4))
    );
    assert_eq!(
        execution.admit_fabric(rebound, receiver, retry_at, read_sequence),
        Ok(Some(4))
    );

    // A frame held in the mailbox must not alias a replacement at this slot.
    assert_eq!(
        producer
            .offer_fabric(source, publisher, retry_at, retry_at, 5, packet(5))
            .unwrap()
            .enqueued,
        1
    );
    execution.apply_lifecycle_op(&ShardUpdateOp::RetireRoute { address });
    execution.apply_lifecycle_op(&ShardUpdateOp::RemoveParticipant {
        connection: receiver_id,
        address: receiver_address,
    });
    let (reconnected_id, _, reconnected) = participant(&mut execution, 2, "receiver");
    assert_ne!(reconnected, receiver);
    execution.apply_fabric_interests(&FabricInterests::fixture(
        publication,
        Vec::new(),
        vec![reconnected_id],
    ));
    assert!(producer.runtime.retire_fabric_source(source));
    let new_source = producer
        .install_fabric_source(source_track, publisher, emission, None)
        .unwrap();
    let new_binding = ShardBinding {
        destination: NodeRouteAddress::new(RouteId::new(shard, 2), 2),
        incarnation: producer.runtime.fabric_incarnation(new_source).unwrap(),
        ..binding
    };
    execution.apply_lifecycle_op(&ShardUpdateOp::InstallRoute {
        address: new_binding.destination,
        publication_id: publication,
    });
    execution.apply_lifecycle_op_at(
        &ShardUpdateOp::InstallShardFabricSource {
            binding: new_binding,
            encoding: None,
            emission,
        },
        4,
    );
    let imported = execution.runtime.shard_fabric_source(new_binding).unwrap();
    let successor = execution
        .install_fabric_branch(track, imported, reconnected, emission)
        .unwrap();
    execution.apply_lifecycle_op(&ShardUpdateOp::RetireRoute { address });
    execution.apply_lifecycle_op(&ShardUpdateOp::InstallShardFabricSource {
        binding,
        encoding: None,
        emission,
    });
    assert!(execution.runtime.shard_fabric_source(binding).is_none());
    assert_eq!(rx.try_recv_batch(&mut frames, 1), 1);
    execution.on_shard_frames([frames.pop().unwrap().packet], retry_at, &Local);
    let mut stale = offer.clone();
    stale.binding.destination = new_binding.destination;
    assert_eq!(
        execution.runtime.offer_shard_fabric(now, stale),
        Err(Rejection::Binding)
    );
    assert_eq!(
        execution.runtime.fabric_handoff_owner(original, receiver),
        None
    );
    assert_eq!(
        execution.admit_fabric(
            successor,
            reconnected,
            now,
            |_, _, _, _| -> Result<(), ()> { panic!("stale image reached the successor") }
        ),
        Ok(None)
    );

    let address = new_binding.destination;
    let (_, tx) = links
        .bind_send(Destination {
            port,
            tag: crate::link::delivery_tag(address),
        })
        .unwrap();
    let mut plan = TrackPlan::new(vec![address]);
    plan.compiled_remote.push(CompiledRoute {
        address,
        tx,
        clock_origin: now,
    });
    producer.apply_plan(&TrackPlanUpdate {
        publication_id: publication,
        plan: Some(plan),
    });
    producer.apply_lifecycle_op_at(
        &ShardUpdateOp::BindShardFabricDestination {
            binding: new_binding,
        },
        4,
    );
    assert_eq!(
        producer
            .offer_fabric(new_source, publisher, retry_at, retry_at, 4, packet(4))
            .unwrap()
            .enqueued,
        1
    );
    assert_eq!(rx.try_recv_batch(&mut frames, 1), 1);
    let mut received = frames.pop().unwrap();
    assert!(bind_received_frame(shard, &mut received));
    execution.on_shard_frames([received.packet], retry_at, &Local);
    assert_eq!(
        execution.admit_fabric(successor, reconnected, retry_at, |_, sequence, image, _| {
            assert_eq!(sequence, 4);
            assert_eq!(image.payload(), b"opaque");
            Ok::<_, ()>(())
        }),
        Ok(Some(()))
    );
}

#[test]
fn fabric_refresh_budget_is_shared_by_live_branches_of_one_source() {
    use pulsebeam_runtime::time::Duration;
    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let start = Instant::now();
    let mut execution = ShardExecution::new(
        ShardId::new(0),
        4,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, start),
    );
    let (publisher_id, _, publisher) = participant(&mut execution, 1, "publisher");
    let (left_id, _, left) = participant(&mut execution, 2, "left");
    let (right_id, _, right) = participant(&mut execution, 3, "right");
    let publication_id = publisher_id.fixture_publication(TrackKind::Video, "video");
    let track = execution
        .runtime
        .install_track(publication_id, None, Some(publisher), None);
    execution.apply_fabric_interests(&FabricInterests::fixture(
        publication_id,
        Vec::new(),
        vec![left_id, right_id],
    ));
    execution.apply_plan(&TrackPlanUpdate {
        publication_id,
        plan: Some(TrackPlan::default()),
    });
    let emission = Emission::new(Profile::H264, &[ExtensionKind::DependencyDescriptor]).unwrap();
    let source = execution
        .install_fabric_source(track, publisher, emission, std::num::NonZeroU32::new(123))
        .unwrap();
    let target = pulsebeam_core::dd::evidence::DecodeTarget::new(0).unwrap();
    let left_branch = execution
        .install_fabric_filtered_branch(track, source, left, emission, target, start)
        .unwrap();
    assert_eq!(
        execution
            .runtime
            .awaiting_fabric_refresh(source, |key| key == left),
        Some((left_branch, left))
    );
    assert_eq!(
        execution
            .runtime
            .awaiting_fabric_refresh(source, |key| key == right),
        None
    );
    let right_branch = execution
        .install_fabric_branch(track, source, right, emission)
        .unwrap();
    let never = |_, _| panic!("unauthorized or throttled refresh reached publisher");
    assert!(
        !execution
            .runtime
            .request_fabric_refresh(left_branch, right, start, never)
    );
    assert!(
        !execution
            .runtime
            .request_fabric_refresh(left_branch, left, start, |owner, ssrc| {
                assert_eq!((owner, ssrc), (publisher, 123));
                false
            })
    );
    assert!(
        execution
            .runtime
            .request_fabric_refresh(right_branch, right, start, |owner, ssrc| {
                assert_eq!((owner, ssrc), (publisher, 123));
                true
            })
    );
    assert!(!execution.runtime.request_fabric_refresh(
        left_branch,
        left,
        start + Duration::from_millis(499),
        never
    ));
    assert!(execution.runtime.request_fabric_refresh(
        left_branch,
        left,
        start + Duration::from_millis(500),
        |_, _| true
    ));
    execution.apply_plan(&TrackPlanUpdate {
        publication_id,
        plan: None,
    });
    let later = start + Duration::from_secs(1);
    assert!(
        execution
            .runtime
            .request_fabric_refresh(left_branch, left, later, |_, _| true)
    );
    execution.apply_fabric_interests(&FabricInterests::fixture(
        publication_id,
        vec![left_id],
        Vec::new(),
    ));
    let later = later + Duration::from_millis(500);
    assert!(
        !execution
            .runtime
            .request_fabric_refresh(left_branch, left, later, never)
    );
    assert!(
        execution
            .runtime
            .request_fabric_refresh(right_branch, right, later, |_, _| true)
    );
    execution.apply_lifecycle_op(&ShardUpdateOp::RemoveTrackRuntime { publication_id });
    assert_eq!(
        execution.runtime.fabric_handoff_owner(right_branch, right),
        None
    );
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
        4,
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
    let incarnation = execution.runtime.fabric_incarnation(source).unwrap();
    let window = Window::new(Profile::H264, 0, 0, NonZeroU32::new(7).unwrap(), 0).unwrap();
    let expires_at = start + Duration::from_secs(4);
    let (mut fixture, peer, tx) = crate::link::wan_host::SendFixture::new(window, expires_at);
    let tx = fixture.publisher(peer, &tx);
    let now = Instant::now();
    let position = window.start();
    let lifetime = tx.cutoff();
    let identity = PublisherAnchor {
        publication,
        connection,
        incarnation,
        emission,
    };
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
        crate::fabric::RefreshInbox::channel(std::task::Waker::noop().clone(), true, false);
    runtime
        .attach_direct_publisher(source, None, Some(signal))
        .unwrap();
    let mut driver =
        pulsebeam_runtime::rt::ManagedService::without_socket(launched.try_recv().unwrap());
    let (reply, mut receipt) = pulsebeam_runtime::sync::oneshot::channel();
    let origin = runtime.direct_source(source).unwrap();
    execution.update_publisher_send(crate::shard_update::UpdatePublisherSend {
        shard,
        publisher: identity,
        tx: tx.clone(),
        result: reply,
    });
    let runtime = &mut execution.runtime;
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
    let refresh = |_, ssrc| {
        assert_eq!(ssrc, 123);
        true
    };
    assert!(tx.request_refresh(request.clone(), now));
    assert!(inbox.take(0, || false));
    assert!(runtime.request_publisher_refresh(source, now, refresh));
    let retry = now + crate::track::KEYFRAME_DEBOUNCE;
    assert!(tx.request_refresh(request.clone(), now));
    assert!(!inbox.take(0, || {
        runtime.publisher_refresh_deadline(source, retry - Duration::from_millis(1)) == Some(retry)
    }));
    assert!(inbox.take(0, || {
        runtime.publisher_refresh_deadline(source, retry).is_some()
    }));
    assert!(runtime.request_publisher_refresh(source, retry, refresh));
    assert!(tx.request_refresh(request.clone(), retry));
    tx.retire_publisher();
    crate::fabric::turn(&mut driver);
    assert!(!origin.has_exports());
    assert!(!inbox.take(0, || false));
    assert!(!tx.request_refresh(request, retry));
}

#[test]
fn exact_interests_and_endpoint_incarnations_fence_local_candidate_handoff() {
    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let now = Instant::now();
    let mut execution = ShardExecution::new(
        ShardId::new(0),
        4,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
    );
    let (publisher_id, publisher_address, publisher) = participant(&mut execution, 1, "publisher");
    let (receiver_id, _, receiver) = participant(&mut execution, 2, "receiver");
    let now = Instant::now();
    let publication_id = publisher_id.fixture_publication(TrackKind::Audio, "audio");
    let track = execution
        .runtime
        .install_track(publication_id, None, Some(publisher), None);
    let emission = Emission::new(Profile::Opus, &[ExtensionKind::AudioLevel]).unwrap();
    let core_only = Emission::new(Profile::Opus, &[]).unwrap();
    assert!(
        execution
            .install_fabric_source(track, receiver, emission, None)
            .is_none()
    );
    let source = execution
        .install_fabric_source(track, publisher, emission, None)
        .unwrap();
    assert!(
        execution
            .install_fabric_branch(track, source, receiver, emission)
            .is_none()
    );
    let mut interests = crate::route::fabric::subscriber::Interests::default();
    let subscribe = FabricInterests {
        publication: publication_id,
        revoke: Vec::new(),
        cutoff: None,
        subscribe: interests
            .replace(publication_id, &[receiver_id.into()].into())
            .opened,
    };
    execution.apply_fabric_interests(&subscribe);
    assert!(
        execution
            .install_fabric_branch(track, source, receiver, core_only)
            .is_none()
    );
    let original = execution
        .install_fabric_branch(track, source, receiver, emission)
        .unwrap();
    assert_eq!(
        execution.offer_fabric(source, receiver, now, now, 1, packet(1)),
        Err(Rejection::Binding)
    );
    assert_eq!(
        execution
            .offer_fabric(source, publisher, now, now, 1, packet(1))
            .unwrap()
            .enqueued,
        1
    );
    assert_eq!(
        execution.runtime.fabric_handoff_owner(original, receiver),
        Some(crate::shard::router::FabricOwner::Local(publisher))
    );
    assert_eq!(
        execution.runtime.fabric_handoff_owner(original, publisher),
        None
    );
    let revoked = interests.replace(publication_id, &Default::default());
    assert_eq!(revoked.closed.len(), 1);
    assert_eq!(revoked.closed[0].connection(), receiver_id);
    assert!(!revoked.closed[0].is_live());
    assert_eq!(
        execution.runtime.fabric_handoff_owner(original, receiver),
        None,
        "cutoff does not wait for the shard update"
    );
    let must_not_write = |_: &mut crate::participant::Connection,
                          _: u64,
                          _: PacketView<'_>,
                          _: crate::rtp::fabric_egress::OutputEvidence|
     -> Result<(), ()> {
        panic!("an unbound or empty branch must not expose a packet")
    };
    assert_eq!(
        execution.admit_fabric(original, receiver, now, must_not_write),
        Ok(None)
    );
    execution.apply_fabric_interests(&FabricInterests::fixture(
        publication_id,
        vec![receiver_id],
        Vec::new(),
    ));
    execution.apply_fabric_interests(&subscribe);
    assert!(
        execution
            .install_fabric_branch(track, source, receiver, emission)
            .is_none(),
        "replaying a closed capability cannot reinstall the interest"
    );
    execution.apply_fabric_interests(&FabricInterests::fixture(
        publication_id,
        Vec::new(),
        vec![receiver_id],
    ));
    let successor = execution
        .install_fabric_branch(track, source, receiver, emission)
        .unwrap();
    assert_eq!(
        execution.runtime.fabric_handoff_owner(successor, receiver),
        Some(crate::shard::router::FabricOwner::Local(publisher))
    );
    assert_eq!(
        execution.runtime.fabric_handoff_owner(original, receiver),
        None
    );
    assert_eq!(
        execution.admit_fabric(successor, receiver, now, must_not_write),
        Ok(None)
    );
    assert_eq!(
        execution
            .offer_fabric(source, publisher, now, now, 2, packet(2))
            .unwrap()
            .enqueued,
        1
    );
    assert_eq!(
        execution.admit_fabric(original, receiver, now, must_not_write),
        Ok(None)
    );
    assert_eq!(
        execution.admit_fabric(successor, publisher, now, must_not_write),
        Ok(None)
    );
    use crate::rtp::fabric_egress::{
        AdmissionError, CaptureClock, EndpointHints, OutputLeg, SenderLeg, SourceMetadata, Vad,
        timeline,
    };
    let hints = EndpointHints::new(
        Profile::Opus,
        crate::rtp::fabric_ingress::ExtensionForm::OneByte,
        &[],
    )
    .unwrap();
    let mut leg = SenderLeg::new(
        OutputLeg {
            mid: crate::media::Mid::new("absent").unwrap(),
            primary: Some(1),
            max_wire_bytes: 1200,
        },
        hints,
        timeline::Timeline::new(500, 1500, 48_000, 64).unwrap(),
    );
    assert_eq!(
        execution.write_fabric_rtp(
            successor,
            receiver,
            now,
            &mut leg,
            SourceMetadata {
                vad: Vad::On,
                capture: CaptureClock::Unmapped,
                same_topology: true,
            }
        ),
        Err(AdmissionError::Rtc(
            pulsebeam_rtc::WriteError::UnknownStream
        )),
    );
    assert_eq!(
        execution.admit_fabric(successor, receiver, now, |_, sequence, packet, _| {
            assert_eq!(sequence, 2);
            assert_eq!(packet.header().sequence, 2);
            Err::<(), _>(pulsebeam_rtc::WriteError::WouldBlock)
        }),
        Err(pulsebeam_rtc::WriteError::WouldBlock)
    );
    assert_eq!(
        execution.admit_fabric(successor, receiver, now, |_, sequence, packet, _| {
            assert_eq!(sequence, 2);
            assert_eq!(packet.payload(), b"opaque");
            Ok::<_, ()>(())
        }),
        Ok(Some(()))
    );
    assert_eq!(
        execution.admit_fabric(successor, receiver, now, must_not_write),
        Ok(None)
    );
    let (other_id, _, other) = participant(&mut execution, 3, "other");
    execution.apply_fabric_interests(&FabricInterests::fixture(
        publication_id,
        Vec::new(),
        vec![other_id],
    ));
    let other_branch = execution
        .install_fabric_branch(track, source, other, emission)
        .unwrap();
    assert_eq!(
        execution
            .offer_fabric(source, publisher, now, now, 3, packet(3))
            .unwrap()
            .enqueued,
        2
    );
    assert_eq!(
        execution.admit_fabric(successor, receiver, now, |_, _, _, _| Err::<(), _>(())),
        Err(())
    );
    assert_eq!(
        execution.admit_fabric(other_branch, other, now, |_, sequence, packet, _| {
            assert_eq!((sequence, packet.payload()), (3, &b"opaque"[..]));
            Ok::<_, ()>(())
        }),
        Ok(Some(()))
    );
    assert_eq!(
        execution.admit_fabric(other_branch, other, now, must_not_write),
        Ok(None)
    );
    execution.apply_lifecycle_op(&ShardUpdateOp::RemoveParticipant {
        connection: publisher_id,
        address: publisher_address,
    });
    assert_eq!(
        execution.admit_fabric(successor, receiver, now, must_not_write),
        Ok(None)
    );
    assert_eq!(
        execution.offer_fabric(source, publisher, now, now, 4, packet(4)),
        Err(Rejection::Binding)
    );
}
