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
    use crate::route::fabric::{LiveNetworkChild, NetworkPacket};
    use crate::route::{NodeRouteAddress, RouteId};
    use crate::shard::updates::ShardUpdateApplication;
    use crate::shard_update::{TrackRouteAction, new_shard_update};
    use pulsebeam_link::{
        DeliveryTag, FabricIngress, LinkControl, LinkTime, NetworkClass, NetworkPeer, NodeRouteKey,
        PeerRole, SecretCredential,
    };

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
    let credential = SecretCredential::generate().unwrap();
    let association = link
        .open_network(
            NetworkPeer {
                endpoint: "127.0.0.1:17001".parse().unwrap(),
                expected_peer: credential.fingerprint(),
                credential,
                role: PeerRole::Initiator,
                class: NetworkClass::Lan,
            },
            crate::link::ReverseCodec,
        )
        .unwrap();
    let (port, _receiver) = link.create_port().unwrap();
    let (binding, _) = link
        .bind_receive(association, &[(port, DeliveryTag::from_raw(1))])
        .unwrap();
    let (adjacent, _) = link
        .bind_receive(association, &[(port, DeliveryTag::from_raw(1))])
        .unwrap();
    let lifetime = || link.receive_port_cutoff(binding, port).unwrap();
    let window = pulsebeam_core::fabric::wan::Window::new(
        Profile::Opus,
        1 << 32,
        0,
        std::num::NonZeroU32::new(0x0100_0000).unwrap(),
        0,
    )
    .unwrap();
    let child = LiveNetworkChild {
        ingress: FabricIngress {
            association,
            key: NodeRouteKey::from_bytes([1, 0, 0, 0]),
            purpose: pulsebeam_link::FabricPurpose::Live,
        },
        destination,
        publication,
        incarnation: std::num::NonZeroU64::MIN,
        major: pulsebeam_core::fabric::MAJOR,
        revision: 0,
        sequence_anchor: 0,
        emission: Emission::new(Profile::Opus, &[]).unwrap(),
        window: Some(window),
    };
    let (mut writer, rx) = new_shard_update(shard);
    let mut updates = ShardUpdateApplication::new(shard, rx);
    writer.stage(
        1,
        ShardUpdateOp::InstallRoute {
            address: destination,
            action: TrackRouteAction::Forward {
                publication_id: publication,
            },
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
        ..child.ingress
    };
    let mut wrong_purpose = writer.stage_live_network_child(
        2,
        LiveNetworkChild {
            ingress: repair_ingress,
            ..child
        },
        lifetime(),
    );
    let mut conflicting = writer.stage_live_network_child(
        2,
        LiveNetworkChild {
            incarnation: std::num::NonZeroU64::new(2).unwrap(),
            ..child
        },
        lifetime(),
    );
    writer.publish().unwrap();
    assert_eq!(updates.apply(&mut execution, 1), 1);
    assert_eq!(installed.try_recv(), Ok(Some(child)));
    assert_eq!(wrong_purpose.try_recv(), Ok(None));
    assert_eq!(conflicting.try_recv(), Ok(None));
    let packet = || {
        FabricPacket::new(
            Header {
                profile: Profile::Opus,
                marker: false,
                sequence: 0x7fff,
                timestamp: 0,
            },
            &[],
            Box::<[u8]>::from([1]),
        )
        .unwrap()
    };
    let position = (1 << 32) | 0x7fff;
    let image = || NetworkPacket {
        window,
        position,
        omitted: None,
        capture: None,
        packet: packet(),
    };
    let timing = crate::route::fabric::WindowTiming {
        position,
        capture: pulsebeam_clock::deadline::Timing {
            instant: pulsebeam_clock::time::GlobalInstant::from_nanos(0),
            absolute_uncertainty_ns: None,
            quality: pulsebeam_clock::domain::Quality::Degraded,
        },
    };
    assert_eq!(timing.capture_for(&image()), Some(timing.capture));
    assert_eq!(
        timing.capture_for(&NetworkPacket {
            position: 1,
            ..image()
        }),
        None
    );
    let inconsistent = crate::route::fabric::WindowTiming {
        capture: pulsebeam_clock::deadline::Timing {
            instant: pulsebeam_clock::time::GlobalInstant::from_nanos(1_000_000_000),
            ..timing.capture
        },
        ..timing
    };
    assert_eq!(inconsistent.capture_for(&image()), None);
    let wrong = NetworkPacket {
        window,
        position: 1,
        omitted: None,
        capture: None,
        packet: packet(),
    };
    assert_eq!(
        execution
            .runtime
            .offer_live_network(destination, child.ingress, now, now, wrong),
        Err(crate::route::fabric::local::Rejection::Binding)
    );
    assert!(
        execution
            .runtime
            .offer_live_network(destination, child.ingress, now, now, image())
            .is_ok()
    );
    let source = execution
        .runtime
        .network_fabric_source(destination)
        .unwrap();
    assert_eq!(
        execution.runtime.fabric_sequence_anchor(source, now),
        Some(crate::shard_update::PublisherPosition {
            sequence: position,
            timing: None,
            ladder: None,
        })
    );
    assert_eq!(
        execution
            .runtime
            .offer_live_network(destination, repair_ingress, now, now, image()),
        Err(crate::route::fabric::local::Rejection::Binding)
    );
    let next_ssrc = std::num::NonZeroU32::new(0x0200_0000).unwrap();
    let next_start = window.start() + pulsebeam_core::fabric::wan::WINDOW_SPAN;
    let next_window =
        pulsebeam_core::fabric::wan::Window::new(Profile::Opus, next_start, 0, next_ssrc, 0)
            .unwrap();
    let next = LiveNetworkChild {
        ingress: FabricIngress {
            key: NodeRouteKey::from_bytes(next_ssrc.get().to_be_bytes()),
            ..child.ingress
        },
        window: Some(next_window),
        ..child
    };
    let next_image = |position, sequence| NetworkPacket {
        window: next_window,
        position,
        omitted: None,
        capture: None,
        packet: FabricPacket::new(
            Header {
                sequence,
                ..packet().header()
            },
            &[],
            Box::<[u8]>::from([2]),
        )
        .unwrap(),
    };
    let mut receipt =
        writer.stage_live_network_child(3, next, link.receive_port_cutoff(adjacent, port).unwrap());
    assert_eq!(
        execution.runtime.offer_live_network(
            destination,
            next.ingress,
            now,
            now,
            next_image(next_start, 0x8000)
        ),
        Err(crate::route::fabric::local::Rejection::Binding)
    );
    writer.publish().unwrap();
    assert_eq!(updates.apply(&mut execution, 1), 1);
    assert_eq!(receipt.try_recv(), Ok(Some(next)));
    assert!(
        execution
            .runtime
            .offer_live_network(
                destination,
                next.ingress,
                now,
                now,
                next_image(next_start, 0x8000)
            )
            .is_ok()
    );
    assert_eq!(
        execution.runtime.fabric_sequence_anchor(source, now),
        Some(crate::shard_update::PublisherPosition {
            sequence: next_start,
            timing: None,
            ladder: None,
        })
    );
    lifetime().fence();
    assert!(
        execution
            .runtime
            .offer_live_network(
                destination,
                next.ingress,
                now,
                now,
                next_image(next_start + 1, 0x8001)
            )
            .is_ok()
    );
    assert_eq!(
        execution
            .runtime
            .offer_live_network(destination, child.ingress, now, now, image()),
        Err(crate::route::fabric::local::Rejection::Binding)
    );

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
    execution: ShardExecution,
    _links: pulsebeam_link::LinkControl<ShardFrame>,
    rx: pulsebeam_link::LinkRx<ShardFrame>,
    binding: crate::route::fabric::ShardBinding,
    emission: Emission,
}

impl FixtureRemoteRtp {
    pub(crate) fn subscribe(&mut self, emission: Emission) -> ParticipantHandle {
        let (connection, receiver, _) = register_quic_rtp_owner(&mut self.execution, 1);
        let publication = self.binding.publication;
        self.execution
            .apply_fabric_interests(&FabricInterests::fixture(
                publication,
                Vec::new(),
                vec![connection],
            ));
        assert!(
            self.execution
                .install_quic_rtp_receiver(receiver, 1, publication, emission, None)
                .is_none()
        );
        self.execution
            .apply_lifecycle_op(&ShardUpdateOp::InstallShardFabricSource {
                binding: self.binding,
                encoding: None,
                emission: self.emission,
            });
        self.execution
            .install_quic_rtp_receiver(receiver, 1, publication, emission, None)
            .unwrap();
        receiver
    }

    pub(crate) fn take_frame(&mut self) -> Option<pulsebeam_link::Received<ShardFrame>> {
        let mut frames = Vec::new();
        self.rx.try_recv_batch(&mut frames, 1);
        frames.pop()
    }

    pub(crate) fn deliver(
        &mut self,
        mut frame: pulsebeam_link::Received<ShardFrame>,
        now: Instant,
    ) {
        struct Local;
        impl IngressTransport for Local {
            fn send_frame(&self, _: ShardId, _: ShardFrame) {
                panic!("receiving shard must not re-originate the offer");
            }
        }
        assert!(crate::shard::worker::bind_received_frame(
            self.execution.shard_id,
            &mut frame
        ));
        self.execution.on_shard_frames([frame.packet], now, &Local);
    }

    pub(crate) fn read_quic_receiver(
        &mut self,
        receiver: ParticipantHandle,
        now: Instant,
        agreement: pulsebeam_core::fabric::packet::Agreement,
        output: &mut [u8],
    ) -> Option<usize> {
        FabricRtpFixture::read_quic(&mut self.execution, receiver, now, agreement, output)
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

    pub(crate) fn flush(&mut self, now: Instant) -> usize {
        crate::shard_update::CompiledRoute::without_shard_offers(|| {
            let count = self.execution.flush_stream_buffers(now, 64);
            self.execution
                .fire_timers(now, |_, _| panic!("direct RTP must not use ShardFrame"));
            count
        })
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
    _unpolled_legacy: Option<crate::fabric::Driver>,
    grants: crate::route::fabric::subscriber::Interests,
    publication: PublicationKey,
    source: crate::fabric::Source,
    emission: Emission,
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
        let (mut control, legacy_driver) = crate::fabric::channel();
        let mut spawned = control.capture_publication_actor();
        origin.execution.runtime.fabric = Some(control.clone());
        execution.runtime.fabric = Some(control);
        let owner = origin
            .execution
            .registry
            .connection_id(origin.handle)
            .unwrap();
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
        let (driver, unpolled_legacy) = if origin
            .execution
            .registry
            .resolve_mut(origin.handle)
            .is_some_and(|owner| {
                owner.is_native_web_rtc()
                    || owner.is_whip()
                        && matches!(emission.profile(), Profile::H264 | Profile::Opus)
            }) {
            // The global service is deliberately never driven for this witness.
            (spawned.try_recv().unwrap(), Some(legacy_driver))
        } else {
            (legacy_driver, None)
        };
        Self {
            origin,
            execution,
            receiver,
            driver: pulsebeam_runtime::rt::ManagedService::without_socket(driver),
            _unpolled_legacy: unpolled_legacy,
            grants: Default::default(),
            publication,
            source,
            emission,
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
                    emission: self.emission,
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

    pub(crate) fn drive_fabric(&mut self) {
        use std::future::Future;
        let cx = &mut std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::pin::Pin::new(&mut self.driver).poll(cx).is_pending());
    }

    pub(crate) fn poll_wake(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        self.execution.poll_other_inputs(cx)
    }

    pub(crate) fn submit_udp(&mut self, handoff: Handoff, mut accept: impl FnMut(&[u8])) {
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
        let unix_now = execution.fabric_unix_time();
        let submission = execution.udp_send_batch.submit(
            |pending| {
                ShardExecution::authorize_media_handoff(
                    &execution.runtime,
                    &mut execution.registry,
                    pending,
                    unix_now,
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

    pub(crate) fn revoke_before_udp_submission(&mut self, handoff: Handoff) {
        assert!(self.authorizes(handoff));
        let execution = &mut self.execution;
        execution.dispatch_staged_media(self.receiver);
        let mut egress = ShardNetworkEgress {
            udp: &mut execution.udp_send_batch,
        };
        let owner = execution.registry.resolve_mut(self.receiver).unwrap();
        owner.drain_network(&mut egress);
        let change = self.grants.replace(self.publication, &Default::default());
        assert!(
            owner.handoff_pending(handoff.id),
            "the carrier has not observed the revoke yet"
        );
        let unix_now = execution.fabric_unix_time();
        let submission = execution.udp_send_batch.submit(
            |pending| {
                ShardExecution::authorize_media_handoff(
                    &execution.runtime,
                    &mut execution.registry,
                    pending,
                    unix_now,
                )
            },
            |_| panic!("revoked media must not reach socket submission"),
        );
        assert_eq!(submission.handoffs.as_slice(), &[(handoff, false)]);
        execution.resolve_media_submissions(submission.handoffs);
        execution.apply_fabric_interests(&FabricInterests {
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
        let unix_now = self.execution.fabric_unix_time();
        ShardExecution::authorize_media_handoff(
            &self.execution.runtime,
            &mut self.execution.registry,
            handoff,
            unix_now,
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
            Profile::Data | Profile::ByteRecord => TrackKind::Data,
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

    pub(crate) fn with_quic_publisher(
        receiver: ConnectionConfig,
        binding: pulsebeam_proto::state::validation::QuicRtpBinding<'_>,
        emission: Emission,
        now: Instant,
    ) -> Self {
        use crate::route::fabric::RtpSourceEncoding;
        let shard = ShardId::new(0);
        let (_writer, updates) = crate::shard_update::new_shard_update(shard);
        let mut core = ShardCore::new(
            shard,
            8,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
            updates,
        );
        core.execution.global_clock = Some(crate::clock::reference::ShardClock::fixture(
            now,
            pulsebeam_clock::time::GlobalInstant::from_nanos(1_800_000_000_000_000_000),
        ));
        let (publisher_id, publisher, association) =
            register_quic_rtp_owner(&mut core.execution, 7);
        let receiver_id = receiver.connection_id;
        assert!(core.execution.add_participant(
            NodeTransportAddress::new(TransportRoute::new(shard, 1), 1),
            receiver,
        ));
        let receiver = core
            .execution
            .registry
            .resolve_connection(receiver_id)
            .unwrap();
        let publication = publisher_id.fixture_publication(TrackKind::Video, "quic-media");
        let (source, _) = core
            .install_quic_rtp_source(
                publisher,
                publication,
                association,
                true,
                RtpSourceEncoding {
                    primary: binding.ssrc().get().into(),
                    rid: None,
                    payload_type: binding.payload_type().into(),
                },
                emission,
            )
            .unwrap();
        core.execution
            .apply_fabric_interests(&FabricInterests::fixture(
                publication,
                Vec::new(),
                vec![receiver_id],
            ));
        let track = core.execution.runtime.track_handle(publication).unwrap();
        let branch = core
            .execution
            .install_fabric_branch(track, source, receiver, emission)
            .unwrap();
        Self {
            execution: core.execution,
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
            target: None,
        }
    }

    pub(crate) fn ingest_quic(
        &mut self,
        ingress: crate::rtp::fabric_ingress::QuicRtpIngress,
        packet: &pulsebeam_core::fabric::BorrowedPacket<'_>,
        now: Instant,
    ) {
        self.execution.ingest_quic_media_packet(
            self.binding().source,
            self.publisher,
            ingress,
            packet,
            now,
        );
    }

    pub(crate) fn add_quic_receiver(&mut self, emission: Emission, slot: u32) -> ParticipantHandle {
        let publication = self
            .execution
            .runtime
            .publication_id(self.binding().track)
            .unwrap();
        Self::subscribe_quic_receiver(&mut self.execution, publication, emission, slot)
    }

    fn subscribe_quic_receiver(
        execution: &mut ShardExecution,
        publication: crate::entity::PublicationKey,
        emission: Emission,
        slot: u32,
    ) -> ParticipantHandle {
        let (connection, receiver, _) = register_quic_rtp_owner(execution, slot);
        execution.apply_fabric_interests(&FabricInterests::fixture(
            publication,
            Vec::new(),
            vec![connection],
        ));
        execution
            .install_quic_rtp_receiver(receiver, 1, publication, emission, None)
            .unwrap();
        receiver
    }

    pub(crate) fn repeat_quic_interest(&mut self, receiver: ParticipantHandle) {
        let publication = self
            .execution
            .runtime
            .publication_id(self.binding().track)
            .unwrap();
        let connection = self.execution.registry.connection_id(receiver).unwrap();
        self.execution.apply_fabric_interests_at(
            &FabricInterests::fixture(publication, Vec::new(), vec![connection]),
            2,
        );
    }

    pub(crate) fn keep_only_rtc_receiver(&mut self, receiver: ParticipantHandle) {
        let publication = self
            .execution
            .runtime
            .publication_id(self.binding().track)
            .unwrap();
        let connection = self.execution.registry.connection_id(receiver).unwrap();
        self.execution
            .apply_fabric_interests(&FabricInterests::fixture(
                publication,
                vec![connection],
                Vec::new(),
            ));
        assert!(
            self.execution
                .runtime
                .receiver_branch(receiver, ReceiverInstallation::Quic(1))
                .is_none()
        );
    }

    pub(crate) fn read_quic_receiver(
        &mut self,
        receiver: ParticipantHandle,
        now: Instant,
        agreement: pulsebeam_core::fabric::packet::Agreement,
        output: &mut [u8],
    ) -> Option<usize> {
        Self::read_quic(&mut self.execution, receiver, now, agreement, output)
    }

    fn read_quic(
        execution: &mut ShardExecution,
        receiver: ParticipantHandle,
        now: Instant,
        agreement: pulsebeam_core::fabric::packet::Agreement,
        output: &mut [u8],
    ) -> Option<usize> {
        let mut size = 0;
        execution
            .admit_quic_rtp(receiver, 1, now, |_, packet, _| {
                size = agreement.write(&packet, output).map_err(|_| ())?;
                Ok(())
            })
            .unwrap()
            .map(|()| size)
    }

    pub(crate) fn attach_publisher_ingress_with_clock(
        &mut self,
        ingress: crate::rtp::fabric_ingress::RtpIngressShadow,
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
            .bind_send(Destination::Local {
                port,
                tag: crate::link::delivery_tag(address),
            })
            .unwrap();
        let mut plan = TrackPlan::new(vec![address], None);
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
            action: crate::shard_update::TrackRouteAction::Forward {
                publication_id: publication,
            },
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
                panic!("AV1 forward witness did not configure a reverse route");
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

    pub(crate) fn install_peer_publisher_probe(
        &mut self,
        publisher: crate::route::fabric::DataPublisher,
        now: Instant,
    ) -> (
        crate::link::wan_host::SendFixture,
        crate::route::fabric::CompiledPublisherSend,
    ) {
        use crate::route::fabric::{CompiledPublisherSend, LiveNextHop, PublisherSendChange};
        use pulsebeam_core::fabric::wan::Window;
        let ssrc = std::num::NonZeroU32::MIN;
        let window = Window::new(Profile::Data, 0, 0, ssrc, 0).unwrap();
        let expires_at = now + std::time::Duration::from_secs(2);
        let (fixture, peer, tx) = crate::link::wan_host::SendFixture::new(window, expires_at);
        let lifetime = tx.cutoff();
        let route = CompiledPublisherSend {
            publisher: publisher.into(),
            shard: self.execution.shard_id,
            next: LiveNextHop {
                peer,
                key: pulsebeam_link::NodeRouteKey::from_bytes(ssrc.get().to_be_bytes()),
            },
            tx,
        };
        assert!(
            self.execution
                .update_publisher_send(PublisherSendChange::Install {
                    route: route.clone(),
                    lifetime
                })
        );
        (fixture, route)
    }

    pub(crate) fn probe_peer_publisher_lookup(
        &mut self,
        route: crate::route::fabric::CompiledPublisherSend,
        unit: crate::route::fabric::local::DataExpectation,
        request: crate::route::fabric::local::RepairRequest,
    ) -> pulsebeam_runtime::sync::oneshot::Receiver<
        Option<crate::route::fabric::relay::LocatedRepair>,
    > {
        use crate::route::fabric::{
            PublisherObservation,
            local::PropagationOutcome,
            relay::{PeerRepairLookup, PublisherRepairLookup},
        };
        self.execution
            .observe_publisher_data_expectation(PublisherObservation {
                route: route.clone(),
                unit,
                outcome: PropagationOutcome::Confirmed,
            });
        let (mut writer, reader) = crate::shard_update::new_shard_update(self.execution.shard_id);
        let reply = writer.stage_relay_repair_lookup(
            1,
            PeerRepairLookup::Publisher(PublisherRepairLookup {
                route,
                request,
                branch: std::num::NonZeroU64::MIN,
            }),
        );
        writer.publish().unwrap();
        let mut updates =
            crate::shard::updates::ShardUpdateApplication::new(self.execution.shard_id, reader);
        assert_eq!(updates.apply(&mut self.execution, 1), 1);
        reply
    }

    pub(crate) fn sample_data_publisher_anchor(
        &mut self,
        publisher: crate::route::fabric::DataPublisher,
    ) -> Option<u64> {
        let shard = self.execution.shard_id;
        let (mut writer, reader) = crate::shard_update::new_shard_update(shard);
        let mut receipt = writer.stage_publisher_anchor(1, publisher.into());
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
        ingress: crate::rtp::fabric_ingress::RtpIngressShadow,
    ) -> bool {
        let (source, publisher) = (self.binding().source, self.publisher);
        self.publisher_execution()
            .attach_fabric_ingress(source, publisher, ingress)
    }

    pub(crate) fn attach_data(
        &mut self,
        parameters: pulsebeam_proto::state::SctpDataV1Parameters,
        publish: pulsebeam_rtc::DataChannelInstallation,
        subscribe: pulsebeam_rtc::DataChannelInstallation,
    ) {
        use crate::participant::data_fabric::PreparedSctp;
        use pulsebeam_proto::data_control::SubscriberBinding;
        use pulsebeam_proto::data_endpoint::Endpoint;

        let prepared =
            |installation| PreparedSctp::from_negotiation(parameters, installation).unwrap();
        let FixtureRtpBinding {
            track,
            source: old_source,
            ..
        } = self.binding();
        assert!(self.execution.runtime.retire_fabric_source(old_source));
        assert!(
            self.execution
                .stage_fabric_data_publisher(track, self.publisher, prepared(subscribe), None)
                .is_none()
        );
        let (handle, source) = self
            .execution
            .stage_fabric_data_publisher(track, self.publisher, prepared(publish), None)
            .unwrap();
        let branch = self
            .execution
            .install_fabric_branch(track, handle, self.receiver, self.emission)
            .unwrap();
        self.binding = Some(FixtureRtpBinding {
            track,
            source: handle,
            branch,
        });
        assert!(self.execution.attach_fabric_data_egress(
            branch,
            self.receiver,
            prepared(subscribe).bind(Endpoint::Subscriber(SubscriberBinding {
                source,
                branch: std::num::NonZeroU64::MIN,
            })),
            None,
        ));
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
            .bind_send(pulsebeam_link::Destination::Local {
                port,
                tag: crate::link::delivery_tag(address),
            })
            .unwrap();
        let mut plan = TrackPlan::new(vec![address], None);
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
        let mut execution = ShardExecution::new(
            shard,
            8,
            1,
            WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
        );
        execution
            .runtime
            .install_track(publication, None, None, None);
        execution.apply_plan(&TrackPlanUpdate {
            publication_id: publication,
            plan: Some(TrackPlan::default()),
        });
        execution.apply_lifecycle_op(&ShardUpdateOp::InstallRoute {
            address,
            action: crate::shard_update::TrackRouteAction::Forward {
                publication_id: publication,
            },
        });
        FixtureRemoteRtp {
            execution,
            _links: links,
            rx,
            binding,
            emission: self.emission,
        }
    }

    pub(crate) fn flush_publisher_media(&mut self, now: Instant) -> usize {
        self.publisher_execution().flush_stream_buffers(now, 64)
    }

    pub(crate) fn fire_fabric_control_timers(&mut self, now: Instant) {
        self.execution
            .fire_timers(now, |_, _| panic!("unexpected shard frame"));
    }

    pub(crate) fn has_fabric_control_work(&self) -> bool {
        self.execution
            .runtime
            .next_fabric_data_propagation()
            .is_some()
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
        sink.media_clock = execution.global_clock.as_ref();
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

    pub(crate) fn apply_data_subscription_plan(
        &mut self,
        track: &crate::track::Track,
        reference: u64,
    ) {
        use crate::participant::ParticipantEffect;
        let connection = self.receiver().connection_id;
        let subscriber = self.receiver().participant_id;
        assert!(std::iter::from_fn(|| self.execution.pipeline.pop_shard_event()).any(|event| matches!(event,
            ShardEvent::OwnedSubscriptionSet { connection_id, request }
            if connection_id == connection && request.reference == reference && request.track == track.id()
                && request.source_room == track.meta().room && request.subscriber == subscriber && request.enabled)));
        assert!(self.execution.apply_participant_effect(
            connection,
            ParticipantEffect::TrackCandidateAdded {
                track: Box::new(track.clone()),
            }
        ));
        self.execution
            .apply_fabric_interests(&FabricInterests::fixture(
                track.id(),
                Vec::new(),
                vec![connection],
            ));
        self.execution.apply_plan(&TrackPlanUpdate {
            publication_id: track.id(),
            plan: Some(TrackPlan::default()),
        });
        assert!(self.execution.apply_participant_effect(
            connection,
            ParticipantEffect::TrackSubscribed {
                publication_id: track.id()
            }
        ));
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
        let unix_now = execution.fabric_unix_time();
        let submission = execution.udp_send_batch.submit(
            |handoff| {
                ShardExecution::authorize_media_handoff(
                    &execution.runtime,
                    &mut execution.registry,
                    handoff,
                    unix_now,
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
        let connection = self
            .execution
            .registry
            .connection_id(self.receiver)
            .unwrap();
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
        Box::from(&b"opaque"[..]),
    )
    .unwrap()
}

fn register_quic_rtp_owner(
    execution: &mut ShardExecution,
    slot: u32,
) -> (ConnectionId, ParticipantHandle, std::num::NonZeroU64) {
    let connection = ConnectionId::new();
    let transport = NodeTransportAddress::new(TransportRoute::new(execution.shard_id, slot), 1);
    let association = std::num::NonZeroU64::new(u64::from(slot)).unwrap();
    assert!(execution.registry.insert_quic(
        connection,
        transport,
        association,
        crate::shard::participants::QuicGrant {
            revision: 1,
            expiry: pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(100),
        },
    ));
    (
        connection,
        execution.registry.resolve_connection(connection).unwrap(),
        association,
    )
}

#[test]
fn quic_raw_video_uses_one_authenticated_fabric_timeline() {
    use crate::{route::fabric::RtpSourceEncoding, rtp::fabric_ingress::QuicRtpIngress};
    use pulsebeam_agent_quic::data_bindings::FabricOffer;
    use pulsebeam_core::fabric::{Extension, MAJOR, packet::MAX_PACKET_BYTES};
    use pulsebeam_proto::state::{self as wire, validation::QuicRtpBinding};

    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let shard = ShardId::new(0);
    let now = Instant::now();
    let (_writer, updates) = crate::shard_update::new_shard_update(shard);
    let mut core = ShardCore::new(
        shard,
        8,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
        updates,
    );
    core.execution.global_clock = Some(crate::clock::reference::ShardClock::fixture(
        now,
        pulsebeam_clock::time::GlobalInstant::from_nanos(1_800_000_000_000_000_000),
    ));
    let (publisher_id, publisher, association) = register_quic_rtp_owner(&mut core.execution, 7);
    let (receiver_id, receiver, receiver_serial) = register_quic_rtp_owner(&mut core.execution, 8);
    let receiver_transport = core.execution.registry.ingress_for(receiver).unwrap();
    let offer = FabricOffer::CURRENT;
    for (candidate, (profile, label)) in crate::control::rtp::quic_capabilities(true)
        .codecs
        .into_iter()
        .skip(1)
        .zip([
            (Profile::H264, "h264"),
            (Profile::Vp8, "vp8"),
            (Profile::Vp9, "vp9"),
            (Profile::Av1, "av1"),
        ])
    {
        let parameters = wire::QuicRtpParameters {
            binding_id: 7,
            incarnation: 9,
            primary_ssrc: 39,
            codec: Some(wire::RtpCodecParameters {
                payload_type: Some(125),
                format: candidate.format,
                ..Default::default()
            }),
            video_dd: Some(wire::QuicVideoDd::Absent as i32),
        };
        let binding = QuicRtpBinding::compile(&parameters, wire::TrackKind::Video).unwrap();
        let ingress = QuicRtpIngress::new(binding).unwrap();
        let tx = offer
            .bind_rtp_publisher(offer, profile, Some(false))
            .unwrap()
            .agreement;
        let rx = offer
            .bind_rtp_receiver(offer, profile, Some(wire::QuicVideoDd::Accept))
            .unwrap()
            .agreement;
        let emission = |agreement: pulsebeam_core::fabric::packet::Agreement| {
            Emission::from_wire_profile(
                profile as u8,
                agreement.extension_mask(),
                MAJOR,
                agreement.revision(),
            )
            .unwrap()
        };
        let publication = publisher_id.fixture_publication(TrackKind::Video, label);
        let (source, incarnation) = core
            .install_quic_rtp_source(
                publisher,
                publication,
                association,
                true,
                RtpSourceEncoding {
                    primary: binding.ssrc().get().into(),
                    rid: None,
                    payload_type: binding.payload_type().into(),
                },
                emission(tx),
            )
            .unwrap();
        let capture = [0x24; 8];
        let media = FabricPacket::new(
            Header {
                profile,
                marker: true,
                sequence: 0x10001,
                timestamp: 0xffff_fffe,
            },
            &[Extension {
                kind: ExtensionKind::AbsoluteCaptureTime,
                value: &capture,
            }],
            [0x42, 0x24],
        )
        .unwrap();
        let mut input = [0; MAX_PACKET_BYTES];
        let len = tx.write(&media, &mut input).unwrap();
        let packet = tx.decode(&input[..len]).unwrap();
        let track = core.execution.runtime.track_handle(publication).unwrap();
        let publisher_anchor = crate::shard_update::PublisherAnchor {
            publication,
            connection: publisher_id,
            incarnation,
            emission: emission(tx),
        };
        let expiry = now + std::time::Duration::from_millis(100);
        if publisher_anchor.emission.supports_wan_rtp() {
            use crate::shard_update::PublisherInterest;
            let stale = crate::shard_update::PublisherAnchor {
                incarnation: incarnation.checked_add(1).unwrap(),
                ..publisher_anchor
            };
            core.execution.renew_publisher_interest(
                PublisherInterest {
                    publisher: stale,
                    expires: expiry,
                },
                now,
            );
            assert!(!core.execution.has_publisher_interest(track, now));
            let lease = PublisherInterest {
                publisher: publisher_anchor,
                expires: expiry,
            };
            core.execution.renew_publisher_interest(lease, now);
            core.execution.renew_publisher_interest(lease, now);
            assert_eq!(core.execution.publisher_interests.len(), 1);
            assert!(core.execution.has_publisher_interest(track, now));
        }
        assert_eq!(
            core.execution.runtime.fabric_sequence_anchor(source, now),
            None
        );
        core.ingest_quic_media_packet(source, publisher, ingress, &packet, expiry);
        assert_eq!(
            core.execution
                .runtime
                .fabric_sequence_anchor(source, expiry),
            None
        );
        core.execution.advance_publisher_interests(expiry);
        assert!(core.execution.publisher_interests.is_empty());
        core.execution
            .apply_fabric_interests(&FabricInterests::fixture(
                publication,
                Vec::new(),
                vec![receiver_id],
            ));
        let owned = 3;
        let scope = core
            .install_quic_rtp_receiver(receiver, owned, publication, emission(rx), None)
            .unwrap();
        let now = expiry;
        core.ingest_quic_media_packet(source, receiver, ingress, &packet, now);
        assert_eq!(
            core.admit_quic_rtp(receiver, owned, now, |_, _, _| panic!("foreign owner")),
            Ok(None)
        );
        core.ingest_quic_media_packet(source, publisher, ingress, &packet, now);
        let mut output = [0; MAX_PACKET_BYTES];
        let mut len = 0;
        assert_eq!(
            core.admit_quic_rtp(receiver, owned, now, |_, packet, _| {
                len = rx.write(&packet, &mut output).map_err(|_| ())?;
                Ok(())
            }),
            Ok(Some(()))
        );
        let packet = rx.decode(&output[..len]).unwrap();
        assert_eq!(packet.header().profile, profile);
        assert!(packet.header().marker);
        assert_eq!(packet.payload(), &[0x42, 0x24]);
        assert_eq!(packet.extensions().next().unwrap().value, &capture);
        use crate::shard::quic::SendScope;
        let scope = SendScope::Subscriber(scope);
        assert!(core.quic_send_authorized(receiver_id, receiver_transport, receiver_serial, scope));
        assert!(!core.quic_send_authorized(receiver_id, receiver_transport, association, scope));
        core.execution.apply_fabric_interests_at(
            &FabricInterests::fixture(publication, vec![receiver_id], vec![receiver_id]),
            2,
        );
        assert!(core.quic_receiver_scope(receiver, owned).is_none());
        assert_eq!(
            core.admit_quic_rtp(receiver, owned, now, |_, _, _| panic!("revoked receiver")),
            Ok(None)
        );
        let successor = SendScope::Subscriber(
            core.install_quic_rtp_receiver(receiver, owned, publication, emission(rx), None)
                .unwrap(),
        );
        assert!(!core.quic_send_authorized(
            receiver_id,
            receiver_transport,
            receiver_serial,
            scope
        ));
        assert!(core.quic_send_authorized(
            receiver_id,
            receiver_transport,
            receiver_serial,
            successor
        ));
        core.retire_quic_publication(publication);
        assert!(!core.quic_send_authorized(
            receiver_id,
            receiver_transport,
            receiver_serial,
            successor
        ));
        assert!(core.quic_send_authorized(
            receiver_id,
            receiver_transport,
            receiver_serial,
            SendScope::Session
        ));
    }
}

#[test]
fn quic_data_ingress_fences_owner_association_and_binding_before_admission() {
    use crate::participant::data_fabric::{Error, QuicInstallation, r3_record};
    use pulsebeam_agent_quic::data_bindings::DataBinding;
    use pulsebeam_proto::state::{DataV1Delivery, QuicDataV1Parameters};
    use std::num::NonZeroU64;

    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let now = Instant::now();
    let mut execution = ShardExecution::new(
        ShardId::new(0),
        8,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
    );
    let connection = ConnectionId::new();
    let transport =
        NodeTransportAddress::new(crate::route::TransportRoute::new(ShardId::new(0), 7), 1);
    assert!(execution.registry.insert_quic(
        connection,
        transport,
        NonZeroU64::MIN,
        crate::shard::participants::QuicGrant {
            revision: 1,
            expiry: pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(100)
        },
    ));
    let publisher = execution.registry.resolve_connection(connection).unwrap();
    let subscriber_connection = ConnectionId::new();
    let subscriber_transport =
        NodeTransportAddress::new(TransportRoute::new(ShardId::new(0), 8), 1);
    assert!(execution.registry.insert_quic(
        subscriber_connection,
        subscriber_transport,
        NonZeroU64::new(2).unwrap(),
        crate::shard::participants::QuicGrant {
            revision: 1,
            expiry: pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(100)
        },
    ));
    let other = execution
        .registry
        .resolve_connection(subscriber_connection)
        .unwrap();
    let publication = connection.fixture_publication(TrackKind::Data, "quic-data");
    let track = execution
        .runtime
        .install_track(publication, None, Some(publisher), None);
    let source = execution
        .runtime
        .install_fabric_source(track, publisher, Emission::data(false), None, None)
        .unwrap();
    let installation = QuicInstallation {
        association: NonZeroU64::MIN,
        binding: DataBinding::from_parameters(QuicDataV1Parameters {
            binding_id: 7,
            packet_format: pulsebeam_proto::data_endpoint::FABRIC_PACKET,
            incarnation: 1,
            delivery: DataV1Delivery::Reliable as i32,
            record_dd: false,
        })
        .unwrap(),
    };
    let wrong_association = QuicInstallation {
        association: NonZeroU64::new(2).unwrap(),
        ..installation
    };
    let wrong_incarnation = QuicInstallation {
        binding: DataBinding {
            incarnation: NonZeroU64::new(2).unwrap(),
            ..installation.binding
        },
        ..installation
    };
    assert!(
        !execution
            .runtime
            .bind_quic_data_publisher(source, other, installation, None)
    );
    assert!(
        execution
            .runtime
            .bind_quic_data_publisher(source, publisher, installation, None)
    );
    assert!(execution.fabric_publisher_authorized(publisher, source));
    execution.apply_fabric_interests(&FabricInterests::fixture(
        publication,
        Vec::new(),
        vec![subscriber_connection],
    ));
    let branch = execution
        .runtime
        .install_fabric_branch(track, source, other, Emission::data(false), None)
        .unwrap();
    let lease = crate::participant::data_fabric::SubscriberLease {
        owned: 1,
        endpoint: pulsebeam_proto::data_control::SubscriberBinding {
            source: execution.runtime.fabric_incarnation(source).unwrap(),
            branch: NonZeroU64::new(11).unwrap(),
        },
    };
    let receiver_installation = ReceiverInstallation::Quic(lease.owned);
    assert!(
        execution
            .runtime
            .bind_receiver(other, receiver_installation, branch)
    );
    assert!(execution.registry.bind_quic_data_receiver(other, lease));
    let scope = branch.scope().unwrap();
    assert_eq!(
        execution.registry.reliable_receiver(
            &execution.runtime.subscriber_bindings,
            other,
            branch,
            Some(99)
        ),
        Some(lease)
    );
    assert!(
        execution
            .registry
            .reliable_receiver(
                &execution.runtime.subscriber_bindings,
                other,
                branch,
                Some(100)
            )
            .is_none()
    );
    assert!(
        execution
            .registry
            .reliable_receiver(
                &execution.runtime.subscriber_bindings,
                publisher,
                branch,
                Some(99)
            )
            .is_none()
    );
    let unit = crate::route::fabric::local::DataExpectation {
        unit_seq: 3,
        fragment_count: 1,
    };
    let receipt = pulsebeam_proto::data_control::SubscriberControl {
        record: Some(
            pulsebeam_proto::data_control::subscriber_control::Record::AssemblyReceipt(
                lease.expectation(unit),
            ),
        ),
    };
    let bytes = pulsebeam_proto::data_control::encode(lease.endpoint, &receipt).unwrap();
    assert!(
        matches!(crate::participant::event::FabricSubscriberFeedback::decode(lease, &bytes),
        Some(feedback) if matches!(feedback.kind, crate::participant::event::FabricFeedbackKind::Assembled(received) if received == unit))
    );
    let stale = crate::participant::data_fabric::SubscriberLease {
        endpoint: pulsebeam_proto::data_control::SubscriberBinding {
            branch: NonZeroU64::MIN,
            ..lease.endpoint
        },
        ..lease
    };
    assert!(crate::participant::event::FabricSubscriberFeedback::decode(stale, &bytes).is_none());
    let request = crate::route::fabric::local::RepairRequest {
        id: NonZeroU64::MIN,
        fragment: crate::route::fabric::local::RepairFragment {
            unit_seq: unit.unit_seq,
            index: 0,
        },
    };
    let status = pulsebeam_proto::data_control::RepairStatus::HandedOff;
    assert!(execution.quic_subscriber_control_live(other, scope, lease));
    execution.report_fabric_repair(other, branch, lease, request, status);
    assert_eq!(
        execution.registry.schedule.pop(),
        Some((Endpoint::Quic(2), false))
    );
    assert_eq!(execution.registry.schedule.pop(), None);
    assert_eq!(
        execution.registry.pop_quic_subscriber_control(other),
        Some((scope, lease, lease.repair_outcome(request, status)))
    );
    let record = pulsebeam_proto::data_control::subscriber_observation::Record::Expectation(
        lease.expectation(unit),
    );
    for _ in 0..64 {
        assert!(
            execution
                .registry
                .enqueue_quic_subscriber_control(other, scope, lease, record)
        );
    }
    assert!(
        !execution
            .registry
            .enqueue_quic_subscriber_control(other, scope, lease, record)
    );
    assert_eq!(
        execution.registry.pop_quic_subscriber_control(other),
        Some((scope, lease, record))
    );
    assert_eq!(
        execution.registry.schedule.pop(),
        Some((Endpoint::Quic(2), false))
    );
    assert_eq!(execution.registry.schedule.pop(), None);
    execution
        .runtime
        .retire_receiver(other, receiver_installation);
    assert!(!execution.quic_subscriber_control_live(other, scope, lease));
    let successor = execution
        .runtime
        .install_fabric_branch(track, source, other, Emission::data(false), None)
        .unwrap();
    assert!(
        execution
            .runtime
            .bind_receiver(other, receiver_installation, successor)
    );
    assert!(execution.quic_subscriber_control_live(other, successor.scope().unwrap(), lease));
    assert!(!execution.quic_subscriber_control_live(other, scope, lease));
    execution
        .runtime
        .retire_receiver(other, receiver_installation);
    execution
        .registry
        .unbind_quic_data_receiver(other, lease.owned);
    assert!(
        execution
            .registry
            .pop_quic_subscriber_control(other)
            .is_none()
    );
    assert!(
        execution
            .registry
            .reliable_receiver(
                &execution.runtime.subscriber_bindings,
                other,
                branch,
                Some(99)
            )
            .is_none()
    );
    let image = crate::participant::data_fabric::data_image(&r3_record(), None).unwrap();
    let packet = pulsebeam_core::fabric::packet::Agreement::native_data(false)
        .decode(&image)
        .unwrap();
    for (owner, candidate) in [
        (other, installation),
        (publisher, wrong_association),
        (publisher, wrong_incarnation),
    ] {
        assert!(matches!(
            execution.runtime.admit_quic_data(
                source,
                owner,
                candidate,
                &packet,
                now,
                Default::default()
            ),
            Err(Error::Fenced)
        ));
    }
    let admitted = execution
        .runtime
        .admit_quic_data(
            source,
            publisher,
            installation,
            &packet,
            now,
            Default::default(),
        )
        .unwrap();
    assert_eq!(admitted.installation, installation);
    let reliable = admitted.reliable.unwrap();
    assert_eq!(reliable.installation, installation);
    assert_eq!(reliable.unit.unit_seq, 3);
    assert_eq!(
        execution
            .runtime
            .request_quic_data_original(source, publisher, request.fragment, now),
        crate::participant::data_fabric::OriginalResolution::Cached {
            sequence: admitted.sequence,
            expires: reliable.expires
        }
    );
    assert_eq!(
        execution
            .runtime
            .request_quic_data_original(source, other, request.fragment, now),
        crate::participant::data_fabric::OriginalResolution::Revoked
    );
    assert_eq!(
        execution.runtime.request_quic_data_original(
            source,
            publisher,
            request.fragment,
            reliable.expires
        ),
        crate::participant::data_fabric::OriginalResolution::Unavailable
    );
    let missing = crate::route::fabric::local::RepairFragment {
        index: 1,
        ..request.fragment
    };
    let crate::participant::data_fabric::OriginalResolution::Request(demand) = execution
        .runtime
        .request_quic_data_original(source, publisher, missing, now)
    else {
        panic!("missing original request")
    };
    assert!(
        !execution
            .runtime
            .settle_quic_original_unavailable(source, other, demand, now)
    );
    let stale = pulsebeam_proto::data_control::OriginalDemand {
        request_id: demand.request_id + 1,
        ..demand
    };
    assert!(
        !execution
            .runtime
            .settle_quic_original_unavailable(source, publisher, stale, now)
    );
    assert!(
        execution
            .runtime
            .settle_quic_original_unavailable(source, publisher, demand, now)
    );
    assert_eq!(
        execution
            .runtime
            .request_quic_data_original(source, publisher, missing, now),
        crate::participant::data_fabric::OriginalResolution::Unavailable
    );
    assert!(!execution.runtime.accept_quic_data_expectation(
        source,
        other,
        reliable,
        now,
        |_, _, _| None
    ));
    assert!(!execution.runtime.accept_quic_data_expectation(
        source,
        publisher,
        reliable,
        reliable.expires,
        |_, _, _| None
    ));
    assert!(execution.runtime.accept_quic_data_expectation(
        source,
        publisher,
        reliable,
        now,
        |_, _, _| None
    ));
    assert!(matches!(
        execution
            .runtime
            .offer_quic_fabric_data(other, now, &admitted),
        Err(crate::route::fabric::local::Rejection::Binding)
    ));
    execution
        .runtime
        .offer_quic_fabric_data(publisher, now, &admitted)
        .unwrap();
    execution
        .wall
        .observe_execution(pulsebeam_runtime::net::ReceiveTime {
            wall: std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100),
            monotonic: now,
        });
    assert!(!execution.fabric_publisher_authorized(publisher, source));
    assert!(execution.runtime.retire_fabric_source(source));
    assert!(matches!(
        execution
            .runtime
            .offer_quic_fabric_data(publisher, now, &admitted),
        Err(crate::route::fabric::local::Rejection::Binding)
    ));
    assert!(matches!(
        execution.runtime.admit_quic_data(
            source,
            publisher,
            installation,
            &packet,
            now,
            Default::default()
        ),
        Err(Error::Fenced)
    ));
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
fn shard_data_notice_admits_only_current_exact_receivers() {
    use crate::route::fabric::local::{
        DataExpectation, ExpectationAdmission, ExpectationWrite, PropagationStep,
    };
    use crate::route::{
        NodeRouteAddress, RouteId,
        fabric::{ShardBinding, ShardDataExpectation, ShardDataReceiver},
    };
    use crate::shard::worker::{ShardFrame, bind_received_frame, send_link_frame};
    use pulsebeam_link::{Destination, LinkControl, LinkTime};
    use std::num::NonZeroU64;

    let _rng = pulsebeam_runtime::rand::seeded_rng(1);
    let now = Instant::now();
    let shard = ShardId::new(0);
    let origin = ShardId::new(1);
    let mut execution = ShardExecution::new(
        shard,
        8,
        1,
        WallAnchor::new(std::time::SystemTime::UNIX_EPOCH, now),
    );
    let (receiver_id, _, receiver_handle) = participant(&mut execution, 1, "current");
    let (replacement_id, _, replacement) = participant(&mut execution, 2, "replaced");
    let publication = receiver_id.fixture_publication(TrackKind::Data, "remote-ordered");
    let track = execution
        .runtime
        .install_track(publication, None, None, None);
    execution.apply_fabric_interests(&FabricInterests::fixture(
        publication,
        Vec::new(),
        vec![receiver_id, replacement_id],
    ));
    execution.apply_plan(&TrackPlanUpdate {
        publication_id: publication,
        plan: Some(TrackPlan::default()),
    });
    let address = NodeRouteAddress::new(RouteId::new(shard, 3), 1);
    let binding = ShardBinding {
        destination: address,
        publication,
        origin,
        incarnation: NonZeroU64::MIN,
    };
    execution.apply_lifecycle_op(&ShardUpdateOp::InstallRoute {
        address,
        action: crate::shard_update::TrackRouteAction::Forward {
            publication_id: publication,
        },
    });
    execution.apply_lifecycle_op(&ShardUpdateOp::InstallShardFabricSource {
        binding,
        encoding: None,
        emission: Emission::data(false),
    });
    let source = execution.runtime.shard_fabric_source(binding).unwrap();
    let branch = execution
        .install_fabric_branch(track, source, receiver_handle, Emission::data(false))
        .unwrap();
    execution
        .install_fabric_branch(track, source, replacement, Emission::data(false))
        .unwrap();

    let mut links = LinkControl::new(|| LinkTime::from_nanos(0)).unwrap();
    let (port, mut rx) = links.create_port().unwrap();
    let bind = |links: &mut LinkControl<ShardFrame>, address| {
        links
            .bind_send(Destination::Local {
                port,
                tag: crate::link::delivery_tag(address),
            })
            .unwrap()
            .1
    };
    let tx = bind(&mut links, address);
    let wrong = bind(&mut links, NodeRouteAddress::new(RouteId::new(shard, 4), 1));
    let receiver = ShardDataReceiver {
        connection: receiver_id,
        branch: NonZeroU64::MIN,
    };
    let replaced = ShardDataReceiver {
        connection: replacement_id,
        branch: NonZeroU64::MIN,
    };
    let unit = DataExpectation {
        unit_seq: 3,
        fragment_count: 2,
    };
    let expires = now + std::time::Duration::from_secs(1);
    let notice = ShardFrame::FabricDataExpectation(ShardDataExpectation {
        binding,
        unit,
        expires,
        receivers: Box::new([receiver, replaced]),
    });
    assert!(!send_link_frame(&wrong, now, notice.clone()));
    assert!(send_link_frame(&tx, now, notice));
    let mut frames = Vec::new();
    assert_eq!(rx.try_recv_batch(&mut frames, 4), 1);
    let mut frame = frames.pop().unwrap();
    assert!(!bind_received_frame(origin, &mut frame));
    assert!(bind_received_frame(shard, &mut frame));
    let ShardFrame::FabricDataExpectation(mut notice) = frame.packet else {
        panic!("expected a DATA notice")
    };
    assert_eq!(
        execution
            .runtime
            .accept_shard_data_expectation(&notice, now, |_, _, member| {
                Some(if member == replacement {
                    ShardDataReceiver {
                        branch: NonZeroU64::MAX,
                        ..replaced
                    }
                } else {
                    receiver
                })
            }),
        Some(ExpectationAdmission::First)
    );
    notice.receivers[1].branch = NonZeroU64::MAX;
    assert_eq!(
        execution
            .runtime
            .accept_shard_data_expectation(&notice, now, |_, _, _| panic!(
                "replay must not widen cohort"
            )),
        Some(ExpectationAdmission::Replay)
    );
    assert_eq!(
        execution.runtime.tick_fabric_data_propagation(
            source,
            now,
            |_, candidate, _, expected, incarnation| {
                assert_eq!(
                    (candidate, expected, incarnation),
                    (branch, unit, receiver.branch)
                );
                ExpectationWrite::Queued
            }
        ),
        Some(PropagationStep::Attempted)
    );
    assert_eq!(
        execution
            .runtime
            .tick_fabric_data_propagation(source, now, |_, _, _, _, _| panic!("no second member")),
        None
    );
    assert!(execution.runtime.settle_fabric_data_propagation(
        receiver_handle,
        branch,
        unit,
        crate::route::fabric::local::PropagationOutcome::Confirmed,
        now
    ));
    use crate::route::fabric::{
        ShardDataRepair, ShardDataRepairImage,
        local::{RepairAdmission, RepairFragment, RepairQueue, RepairRequest},
    };
    let target = branch.repair_target(receiver_handle, receiver.branch);
    let request = RepairRequest {
        fragment: RepairFragment {
            unit_seq: unit.unit_seq,
            index: 1,
        },
        id: NonZeroU64::MIN,
    };
    let (fanout, expectations) = execution.runtime.repair_fanout(source).unwrap();
    assert_eq!(
        fanout.request_data_repair(expectations, now, target, request),
        RepairAdmission::First
    );
    let packet = FabricPacket::new(
        Header {
            profile: Profile::Data,
            marker: true,
            sequence: 0,
            timestamp: 3,
        },
        &[],
        Box::<[u8]>::from(crate::participant::data_fabric::R4.as_slice()),
    )
    .unwrap();
    let image = ShardDataRepairImage {
        repair: ShardDataRepair {
            binding,
            receiver,
            request,
        },
        sequence: 0,
        packet,
    };
    let (fanout, expectations) = execution.runtime.repair_fanout(source).unwrap();
    assert_eq!(
        fanout.enqueue_shard_repair(expectations, now, target, image),
        RepairQueue::Queued
    );
    assert!(
        execution
            .runtime
            .admit_fabric_data(
                branch,
                receiver_handle,
                now,
                Some(receiver.branch),
                |position, image, repair, _| {
                    assert_eq!((position, repair), (0, Some(request)));
                    assert_eq!(image.payload(), crate::participant::data_fabric::R4);
                    true
                }
            )
            .is_some_and(|handoff| handoff.completed == Some(request))
    );
    use crate::route::fabric::local::ReceiptAcceptance;
    assert_eq!(
        execution.runtime.record_fabric_assembly_receipt(
            receiver_handle,
            branch,
            receiver.branch,
            unit,
            now
        ),
        Some(ReceiptAcceptance::First)
    );
    assert!(execution.runtime.next_fabric_delivery_report().is_some());
    let sent = std::cell::Cell::new(0usize);
    let send = |destination, frame| {
        assert_eq!(destination, origin);
        let ShardFrame::FabricDataReceipt(receipt) = frame else {
            panic!("expected receipt")
        };
        assert_eq!(
            (receipt.binding, receipt.unit, receipt.branch),
            (binding, unit, receiver.branch)
        );
        sent.set(sent.get() + 1);
    };
    execution.advance_fabric_control(now, send);
    execution.advance_fabric_control(now + std::time::Duration::from_millis(100), send);
    assert_eq!(sent.get(), 2);
    execution.advance_fabric_control(expires + std::time::Duration::from_millis(101), |_, _| {
        panic!("expired receipt")
    });
    assert!(execution.runtime.next_fabric_delivery_report().is_none());
    assert_eq!(
        execution.runtime.record_fabric_assembly_receipt(
            receiver_handle,
            branch,
            receiver.branch,
            unit,
            now
        ),
        Some(ReceiptAcceptance::Replay)
    );
    assert_eq!(
        execution.runtime.record_fabric_assembly_receipt(
            receiver_handle,
            branch,
            receiver.branch,
            unit,
            expires
        ),
        None
    );
    execution.apply_lifecycle_op(&ShardUpdateOp::RetireRoute { address });
    assert_eq!(
        execution
            .runtime
            .accept_shard_data_expectation(&notice, now, |_, _, _| panic!("retired route")),
        None
    );
}

#[test]
fn shard_mailbox_preserves_fabric_image_and_fences_rebound_sources() {
    use crate::route::{
        NodeRouteAddress, RouteId,
        fabric::{ShardBinding, ShardOffer},
    };
    use crate::shard::worker::{ShardFrame, bind_received_frame};
    use crate::shard_update::{CompiledRoute, TrackRouteAction};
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
        let payload: Box<[u8]> = if sequence == 2 {
            let mut bytes = vec![0x65; 1188];
            bytes[1187] = 0xa5;
            bytes.into_boxed_slice()
        } else {
            Box::from(&b"opaque"[..])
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
                action: TrackRouteAction::Forward {
                    publication_id: publication,
                },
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
        .bind_send(Destination::Local {
            port,
            tag: crate::link::delivery_tag(address),
        })
        .unwrap();
    let route = CompiledRoute {
        address,
        tx,
        clock_origin: now,
    };
    let mut plan = TrackPlan::new(vec![address], None);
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
        sender_ntp: None,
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
    assert_eq!(large.wan_plaintext_len(), 1200);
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
            reliable: None,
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
        action: TrackRouteAction::Forward {
            publication_id: publication,
        },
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
        .bind_send(Destination::Local {
            port,
            tag: crate::link::delivery_tag(address),
        })
        .unwrap();
    let mut plan = TrackPlan::new(vec![address], None);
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

#[cfg(all(target_os = "linux", not(feature = "sim")))]
#[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
async fn wan_publisher_cache_miss_refreshes_only_a_live_exact_route_within_budget() {
    use std::num::NonZeroU32;

    use crate::route::fabric::{
        CompiledPublisherSend, LiveNextHop,
        relay::{MediaRepairLookup, MediaRepairParent},
    };
    use crate::shard_update::PublisherAnchor;
    use pulsebeam_core::fabric::wan::Window;
    use pulsebeam_link::NodeRouteKey;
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
    let (_left, _right, _control, peer, tx) =
        crate::link::wan_host::live_send_fixture(window, incarnation, expires_at)
            .await
            .unwrap();
    let now = Instant::now();
    let position = window.start();
    let lifetime = tx.cutoff();
    let route = CompiledPublisherSend {
        publisher: PublisherAnchor {
            publication,
            connection,
            incarnation,
            emission,
        },
        shard,
        next: LiveNextHop {
            peer,
            key: NodeRouteKey::from_bytes(window.ssrc().get().to_be_bytes()),
        },
        tx,
    };
    let lookup = MediaRepairLookup {
        parent: MediaRepairParent::Publisher(route.clone()),
        position,
    };
    let runtime = &mut execution.runtime;
    let never = |_| panic!("unauthorized or throttled refresh reached publisher");
    assert!(!runtime.request_peer_media_refresh(source, &route, position, now, never));
    assert!(runtime.install_publisher_send(source, route.clone(), lifetime.clone(), now));
    assert!(
        runtime
            .locate_media_repair(lookup, Some(source), now)
            .is_none()
    );
    assert!(!runtime.request_peer_media_refresh(
        source,
        &route,
        position + pulsebeam_core::fabric::wan::WINDOW_SPAN,
        now,
        never
    ));
    let refresh = |ssrc| {
        assert_eq!(ssrc, 123);
        true
    };
    assert!(runtime.request_peer_media_refresh(source, &route, position, now, refresh));
    let retry = now + crate::track::KEYFRAME_DEBOUNCE;
    assert!(!runtime.request_peer_media_refresh(
        source,
        &route,
        position,
        retry - Duration::from_millis(1),
        never
    ));
    assert!(runtime.request_peer_media_refresh(source, &route, position, retry, refresh));
    lifetime.fence();
    assert!(!runtime.request_peer_media_refresh(
        source,
        &route,
        position,
        retry + crate::track::KEYFRAME_DEBOUNCE,
        never
    ));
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
