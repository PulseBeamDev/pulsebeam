use pulsebeam_core::{
    fabric::{FabricPacket, Header, Profile},
    identity::PublicationId,
};
use pulsebeam_rtc::{
    DataChannelConfig, DataChannelId, DataChannelInstallation, NetworkInput, Output, PrimaryRtp,
    RtcConnection, RtpDataChannel, Transmit, WriteError,
};
use pulsebeam_runtime::rt::ManagedService;

use super::*;
use crate::fabric;
use crate::fabric::subscriber::Subscriber as Grant;

struct Endpoint {
    pair: Pair,
    rtc: RtcConnection,
    installation: DataChannelInstallation,
    peer_channel: str0m::channel::ChannelId,
}

impl Endpoint {
    fn new(direction: str0m::media::Direction, wire: pulsebeam_rtc::ChannelWire) -> Self {
        let sid = NonZeroU16::new(2).unwrap();
        let (pair, config, _, _, _, peer_channel) =
            endpoint_pair(str0m::media::MediaKind::Audio, direction, false, Some(sid));
        let mut rtc = config.rtc.connection;
        let installation = rtc
            .install_data_channel(
                pair.clock.monotonic.into(),
                DataChannelConfig {
                    id: DataChannelId::from_value(sid.get()),
                    framing: pulsebeam_rtc::DataChannelFraming::Primary(
                        match direction {
                            str0m::media::Direction::SendOnly => {
                                pulsebeam_rtc::RtpDirection::Receive
                            }
                            str0m::media::Direction::RecvOnly => pulsebeam_rtc::RtpDirection::Send,
                            _ => panic!("unidirectional RTP"),
                        },
                        wire,
                    ),
                },
            )
            .unwrap();
        assert!(rtc.bind_rtp_data_channel(installation, wire).is_none());
        Self {
            pair,
            rtc,
            installation,
            peer_channel: peer_channel.unwrap(),
        }
    }

    fn at(&self) -> std::time::Instant {
        self.pair.clock.monotonic.into()
    }

    fn deliver(&mut self, transmit: Transmit) {
        let now = self.at();
        assert!(
            matches!(transmit.target, pulsebeam_rtc::TransmitTarget::Udp { local, remote, .. }
            if local == self.pair.local && remote == self.pair.remote)
        );
        let datagram = Receive::new(
            Protocol::Udp,
            self.pair.local,
            self.pair.remote,
            &transmit.payload,
        )
        .unwrap();
        self.pair
            .peer
            .handle_input(str0m::Input::Receive(now, datagram))
            .unwrap();
    }

    fn step(&mut self, mut event: impl FnMut(&RtcConnection, Event)) {
        let now = self.at();
        let (local, remote) = (self.pair.local, self.pair.remote);
        self.pair.drive_peer(|datagram| {
            self.rtc
                .receive(
                    now,
                    now,
                    NetworkInput::Udp {
                        local,
                        remote,
                        ecn: None,
                        payload: datagram.to_vec().into(),
                    },
                )
                .unwrap();
        });
        for _ in 0..64 {
            match self.rtc.poll(now) {
                Output::Transmit(packet) => self.deliver(packet),
                Output::Event(value) => event(&self.rtc, value),
                Output::Idle { .. } => break,
                output => panic!("unexpected DATA transport output: {output:?}"),
            }
        }
        self.pair.clock.monotonic += Duration::from_millis(1);
    }

    fn connect(&mut self, wire: pulsebeam_rtc::ChannelWire) -> RtpDataChannel {
        for _ in 0..2000 {
            self.step(|_, _| {});
            if self.pair.peer.channel(self.peer_channel).is_some()
                && let Some(binding) = self.rtc.bind_rtp_data_channel(self.installation, wire)
            {
                return binding;
            }
        }
        panic!("negotiated SCTP DATA channel never opened");
    }

    fn inject(&mut self, wire: pulsebeam_rtc::ChannelWire, sequence: u16, bytes: &[u8]) {
        let mut packet = Vec::with_capacity(wire.primary().wire_budget());
        assert!(wire.primary().write(
            pulsebeam_rtc::ChannelPacket {
                sequence,
                timestamp: 7,
                marker: true,
                payload: bytes,
                ..Default::default()
            },
            &mut packet
        ));
        self.pair
            .peer
            .channel(self.peer_channel)
            .unwrap()
            .write(true, &packet)
            .unwrap();
    }
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn described_opaque_datagrams_reach_only_their_installed_channel() {
    exercise_channel_pressure(true, true, Route::Local).await;
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn optional_descriptor_survives_whole_sctp_delivery() {
    exercise_channel_pressure(true, false, Route::Local).await;
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn whole_opaque_packet_retries_after_sctp_capacity_returns() {
    exercise_channel_pressure(false, false, Route::Local).await;
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Route {
    Local,
    Overlap,
}

#[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
async fn sctp_snapshot_uses_member_repair_without_readmitting_duplicates() {
    for described in [true, false] {
        exercise_channel_pressure(true, described, Route::Overlap).await;
    }
}

async fn exercise_channel_pressure(descriptor: bool, described: bool, route: Route) {
    use crate::fabric::subscriber::{Interests, Target};
    use crate::participant::direct_rtp::DELIVERY_BATCH;
    use pulsebeam_core::fabric::{Extension, ExtensionKind};
    use pulsebeam_endpoint::client::ingress::RtpSourceEncoding;
    use pulsebeam_proto::{data_endpoint as channel, state as wire};
    let sid = NonZeroU16::new(2).unwrap();
    let (mut peer, mut config, _, _, _, id) = endpoint_pair_with_control(
        str0m::media::MediaKind::Audio,
        str0m::media::Direction::RecvOnly,
        false,
        Some(sid),
        true,
    );
    let mut control = fabric_native_control(&mut config);
    let publication = PublicationKey::Data(PublicationId::mint());
    let facts = wire::DataTrack {
        clock_rate: 90_000,
        dependency_descriptor: descriptor,
        require_descriptor: described,
        portable_bytes: Some(channel::SCTP_RTP_PLAINTEXT_BYTES.into()),
        ..Default::default()
    };
    let encoding = RtpSourceEncoding {
        primary: 501.into(),
        rid: None,
        payload_type: 101.into(),
    };
    let meta = crate::track::TrackMeta {
        room: entity::ProjectRoomKey::fixture(config.scope.room.unwrap()),
        id: publication,
        origin: entity::ParticipantId::new("publisher").unwrap(),
        connection_id: entity::ConnectionId::new(),
        track_id: Some(entity::TrackId::new("layers").unwrap()),
    };
    let upstream = (route != Route::Local).then_some(NonZeroU64::MIN);
    let track = if upstream.is_some() {
        crate::track::Track::opaque(meta, facts, upstream)
    } else {
        crate::track::new_layered_encodings(
            meta,
            Some(facts),
            crate::track::RankedEncodings::single_ssrc(encoding.primary),
        )
        .1
    };
    let (mut ready, wake) = pulsebeam_runtime::rt::EndpointWake::pair();
    let mut owner = Connection::new(config, wake).0;
    peer.connect(&mut owner);
    peer.send_resource(
        &mut owner,
        &channel_request(Some(&track), sid, Default::default()),
    );
    control.service(|_| Some(&track)).unwrap();
    let mut reports = std::collections::VecDeque::new();
    let mut sink = PipelineSinkRef::new(&mut reports, &owner);
    owner.begin_native_control_turn(peer.clock.monotonic, &mut sink);
    for _ in 0..32 {
        peer.step_with_sink(&mut owner, None, &mut sink);
    }
    assert!(fabric_confirmation(&mut control, &mut owner, Some(&track)).is_none());
    assert_eq!(
        sink.owned_subscriptions(),
        [(FIRST_RESOURCE, publication, true)]
    );
    let (fabric, actor, driver) = fabric::Control::fixture(publication);
    let emission = pulsebeam_endpoint::client::datagram::emission(facts).unwrap();
    let publisher = actor
        .create_publisher(
            emission,
            upstream,
            None,
            pulsebeam_core::fabric::MAX_GCM_RTP_BYTES,
            None,
        )
        .unwrap();
    let mut service = ManagedService::without_socket(driver);
    let target = Target {
        connection: owner.connection_id,
        receiver: Some(FIRST_RESOURCE),
    };
    let mut interests = Interests::default();
    let grant = interests
        .fixture_targets(publication, &[target].into())
        .opened
        .pop()
        .unwrap();
    owner.fabric = Some(fabric);
    assert!(owner.install_direct_rtp(
        &publisher.source(),
        if upstream.is_some() {
            crate::participant::DirectInput::Link
        } else {
            crate::participant::DirectInput::Local(described.then_some(encoding))
        },
        grant,
    ));
    fabric::turn(&mut service);
    assert_eq!(owner.settle_direct_installs().count(), 1);
    assert!(fabric_confirmation(&mut control, &mut owner, Some(&track)).is_some());
    owner.update_downstream_allocations(peer.clock.monotonic);
    let output = VideoOutput::Sctp(DataChannelId::from_value(sid.get()));
    let mut context = pulsebeam_core::dd::evidence::SourceContext::default();
    let mut normalizer = pulsebeam_core::dd::publication::Normalizer::default();
    let mut image = |sequence: u32, timestamp, marker: bool, descriptor: Option<&[u8]>| {
        let extension = descriptor.map(|value| Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value,
        });
        let image = FabricPacket::new(
            Header {
                profile: Profile::Opaque,
                position: sequence.into(),
                marker,
                timestamp,
            },
            extension.as_slice(),
            bytes::Bytes::copy_from_slice(&[u8::from(marker), 77, u8::try_from(sequence).unwrap()]),
        )
        .unwrap();
        if upstream.is_none() {
            return image;
        }
        let mut dd = context
            .observe(sequence.into(), descriptor)
            .unwrap()
            .unwrap();
        let mut buf = [0; pulsebeam_core::dd::MAX_DD_LEN];
        let len = normalizer.encode(&mut dd, &mut buf).unwrap();
        image.normalized_dd(2, &buf[..len]).unwrap()
    };
    let publish = |image: pulsebeam_core::fabric::OwnedPacket| {
        let header = image.header();
        let position = header.position.get();
        let now = Instant::now();
        if upstream.is_none() {
            publisher.publish_rtp(fabric::Packet::local(image, position, now).into(), 501);
            return;
        }
        let wire = PrimaryRtp::new(
            501,
            channel::SCTP_RTP_PAYLOAD_TYPE,
            channel::SCTP_RTP_PLAINTEXT_BYTES,
        )
        .unwrap()
        .with_metadata(channel::SCTP_DD_ID, channel::SCTP_ACT_ID)
        .unwrap();
        let descriptor = image.dependencies().unwrap().bytes();
        let mut bytes = Vec::with_capacity(wire.wire_budget());
        assert!(wire.write(
            pulsebeam_core::rtp_wire::ChannelPacket {
                sequence: u16::try_from(position).unwrap(),
                timestamp: header.timestamp,
                marker: header.marker,
                descriptor: Some(descriptor),
                payload: image.payload(),
                ..Default::default()
            },
            &mut bytes
        ));
        let outer = FabricPacket::new(
            Header {
                marker: true,
                ..header
            },
            if described {
                image.extensions().collect::<Vec<_>>()
            } else {
                vec![]
            }
            .as_slice(),
            bytes::Bytes::from(bytes),
        )
        .unwrap();
        let outer = if described {
            outer.with_target_count(2).unwrap()
        } else {
            outer
        };
        publisher.publish(fabric::Packet::member(outer, position, now).into());
    };
    if described {
        assert_eq!(
            owner.direct_selected_target(
                output,
                publication,
                upstream.is_none().then_some(encoding)
            ),
            Some(0)
        );
    }
    let first_arrival = Instant::now();
    let repair = if upstream.is_some() {
        let head = image(100, 3000, false, Some(&[0x80, 0, 10, 0x80, 1, 0xfc, 0]));
        // The only activity change (both targets to just target 0)
        // arrives in the repair, after the next frame has been queued.
        let middle = image(101, 3000, false, Some(&[0, 0, 10, 0x42]));
        let tail = image(102, 3000, true, Some(&[0x40, 0, 10]));
        publish(head);
        publish(tail);
        // Optional inner metadata has no Fabric target count. Its missing
        // interval must close before the reorder deadline to prove the row.
        if !described {
            publish(middle.clone());
        }
        fabric::turn(&mut service);
        pulsebeam_runtime::time::sleep(fabric::REORDER_WAIT).await;
        Some(middle)
    } else {
        publish(image(
            102,
            3000,
            true,
            descriptor.then_some(&[0xc0, 0, 10, 0x80, 1, 0xfc, 0]),
        ));
        None
    };
    fabric::turn(&mut service);
    peer.clock.monotonic = peer.clock.monotonic.max(Instant::now());
    let installation = owner
        .native_receivers
        .channel_installation(FIRST_RESOURCE)
        .unwrap();
    let scope = wire::SctpRtpInstance {
        stream_id: sid.get().into(),
        primary: 2,
        rtcp_sender: 99,
    }
    .install(90_000, channel::SCTP_RTP_PLAINTEXT_BYTES)
    .rtp_scope()
    .unwrap();
    let writer = owner.transport.bind_rtp_data(installation, scope).unwrap();
    // Two messages elicit a SACK before the picture deadline.
    for sequence in [1, 2] {
        owner
            .transport
            .write_rtp_data(
                writer,
                pulsebeam_rtc::ChannelPacket {
                    sequence,
                    payload: &[42; 510],
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let expires = owner
        .drain_direct_rtp(peer.clock.monotonic)
        .expect("blocked by SCTP capacity");
    if descriptor {
        assert_eq!(expires, first_arrival + fabric::MAX_REPAIR_LIFETIME);
        pulsebeam_runtime::time::sleep_until(first_arrival + fabric::MAX_AGE).await;
        peer.clock.monotonic = peer.clock.monotonic.max(Instant::now());
        assert_eq!(owner.drain_direct_rtp(peer.clock.monotonic), Some(expires));
    }
    if !descriptor {
        // Exhaust the retry budget, including one more original than fits.
        for offset in 1..=u32::try_from(DELIVERY_BATCH).unwrap() {
            publish(image(102 + offset, 3000 * (offset + 1), true, None));
            fabric::turn(&mut service);
            peer.clock.monotonic = peer.clock.monotonic.max(Instant::now());
            assert_eq!(owner.drain_direct_rtp(peer.clock.monotonic), Some(expires));
        }
        assert_eq!(
            owner
                .direct_rtp
                .as_ref()
                .unwrap()
                .deferred_outputs()
                .count(),
            DELIVERY_BATCH
        );
    }
    let fragmented = descriptor && !described && route == Route::Local;
    let repair_successor = described && route == Route::Overlap;
    let extra = if fragmented {
        u32::try_from(DELIVERY_BATCH + 1).unwrap()
    } else {
        0
    };
    if descriptor {
        // The next frame needs the snapshot that is still blocked on SCTP.
        let single = !fragmented && !repair_successor;
        let flags = if single { 0xc0 } else { 0x80 };
        publish(image(103, 6000, single, Some(&[flags, 0, 11, 0x12, 0])));
        fabric::turn(&mut service);
        peer.clock.monotonic = peer.clock.monotonic.max(Instant::now());
        let retry = owner
            .drain_direct_rtp(peer.clock.monotonic)
            .expect("pending snapshot");
        assert!(retry <= expires, "successor extended the snapshot deadline");
        assert_eq!(
            owner
                .direct_rtp
                .as_ref()
                .unwrap()
                .deferred_outputs()
                .collect::<Vec<_>>(),
            [output]
        );
    }
    for i in 1..=extra {
        let end = i == extra;
        publish(image(
            103 + i,
            6000,
            end,
            Some(&[if end { 0x40 } else { 0 }, 0, 11, 0x12, 0]),
        ));
        fabric::turn(&mut service);
        assert_eq!(owner.drain_direct_rtp(peer.clock.monotonic), Some(expires));
    }
    if repair_successor {
        let middle = image(104, 6000, false, Some(&[0, 0, 11, 0x12, 0]));
        publish(image(105, 6000, true, Some(&[0x40, 0, 11, 0x12, 0])));
        fabric::turn(&mut service);
        pulsebeam_runtime::time::sleep(fabric::REORDER_WAIT).await;
        fabric::turn(&mut service);
        peer.clock.monotonic = peer.clock.monotonic.max(Instant::now());
        owner.drain_direct_rtp(peer.clock.monotonic);
        publish(middle);
        fabric::turn(&mut service);
        owner.drain_direct_rtp(peer.clock.monotonic);
    }
    if let Some(middle) = repair {
        publish(middle.clone());
        publish(middle);
        fabric::turn(&mut service);
        peer.clock.monotonic = peer.clock.monotonic.max(Instant::now());
        assert!(
            owner
                .drain_direct_rtp(peer.clock.monotonic)
                .is_some_and(|deadline| deadline <= expires)
        );
    }
    if upstream.is_some() {
        assert_eq!(
            owner
                .direct_rtp
                .as_ref()
                .unwrap()
                .deferred_outputs()
                .collect::<Vec<_>>(),
            [output],
            "only the successor can remain queued, never the repair"
        );
    }
    assert_eq!(owner.transport.connection_stats().buffered_data_bytes, 1044);
    peer.step(&mut owner, None);
    peer.enqueue_peer(&mut owner);
    let _ = ready.take();
    let turn = owner.turn(peer.clock.monotonic, &mut sink);
    assert!(turn.deadline.is_none_or(|at| at > peer.clock.monotonic));
    assert!(owner.transport.connection_stats().buffered_data_bytes <= 522);
    assert!(
        ready.take(),
        "ACK released capacity without a retry wake: {route:?} selected={described}"
    );
    assert!(peer.clock.monotonic < expires);
    if fragmented {
        assert_eq!(
            owner.drain_direct_rtp(peer.clock.monotonic),
            Some(peer.clock.monotonic)
        );
    }
    assert_eq!(owner.drain_direct_rtp(peer.clock.monotonic), None);
    if descriptor && !described {
        // Frame 12 never arrived. Frame 13 needs 12, but 14 needs only the
        // successfully retried snapshot 10. Frame 15 must not inherit 13.
        for (sequence, frame, diff) in [(104, 13, 1u8), (105, 14, 4), (106, 15, 2)] {
            publish(image(
                sequence + extra,
                sequence * 3000,
                true,
                Some(&[0xc0, 0, frame, 0x12, (diff - 1) << 5]),
            ));
            fabric::turn(&mut service);
            peer.clock.monotonic = peer.clock.monotonic.max(Instant::now());
            owner.drain_direct_rtp(peer.clock.monotonic);
        }
    }
    for _ in 0..16 {
        peer.step(&mut owner, None);
    }
    let primary = PrimaryRtp::new(
        2,
        channel::SCTP_RTP_PAYLOAD_TYPE,
        channel::SCTP_RTP_PLAINTEXT_BYTES,
    )
    .unwrap()
    .with_metadata(channel::SCTP_DD_ID, channel::SCTP_ACT_ID)
    .unwrap();
    let received: Vec<_> = peer
        .data_received
        .iter()
        .filter(|message| Some(message.id) == id)
        .map(|message| primary.parse(&message.data).unwrap())
        .filter(|packet| packet.payload != [42; 510])
        .collect();
    if route == Route::Overlap {
        let expected: &[u8] = if described {
            &[100, 101, 102, 103, 104, 105]
        } else {
            &[100, 101, 102, 103, 105]
        };
        assert_eq!(received.len(), expected.len(), "{received:?}");
        let mut reader = pulsebeam_core::dd::DependencyDescriptorReader::new();
        for (packet, &n) in received.iter().zip(expected) {
            let dd = reader.read(packet.descriptor.unwrap()).unwrap();
            assert_eq!(
                reader.active_decode_targets(),
                if !described && n == 100 { 3 } else { 1 }
            );
            let end = n == 102 || n == 105 || (!described && n == 103);
            assert_eq!(
                dd.start_of_frame,
                n == 100 || n == 103 || (!described && n == 105)
            );
            assert_eq!(dd.end_of_frame, end);
            assert_eq!(packet.payload, [u8::from(end), 77, n]);
            assert_eq!(packet.marker, end);
        }
        return;
    }
    if descriptor && !described {
        let [entry, queued @ .., update] = received.as_slice() else {
            panic!("expected snapshot and both usable updates: {received:?}");
        };
        let mut reader = pulsebeam_core::dd::DependencyDescriptorReader::new();
        let first = reader.read(entry.descriptor.unwrap()).unwrap();
        assert_eq!(queued.len(), DELIVERY_BATCH + 2);
        for (i, packet) in queued.iter().enumerate() {
            let second = reader.read(packet.descriptor.unwrap()).unwrap();
            assert_eq!(second.frame_number, first.frame_number.wrapping_add(1));
            assert_eq!(second.frame_dependencies.frame_diffs.as_slice(), &[1]);
            assert_eq!(second.start_of_frame, i == 0);
            assert_eq!(second.end_of_frame, i + 1 == queued.len());
            assert_eq!(
                packet.payload,
                [
                    u8::from(i + 1 == queued.len()),
                    77,
                    103 + u8::try_from(i).unwrap()
                ]
            );
        }
        let next = reader.read(update.descriptor.unwrap()).unwrap();
        assert_eq!(first.frame_dependencies.dtis.len(), 2);
        assert_eq!(next.frame_number, first.frame_number.wrapping_add(4));
        assert_eq!(next.frame_dependencies.frame_diffs.as_slice(), &[4]);
        return;
    }
    if !described {
        assert_eq!(received.len(), DELIVERY_BATCH);
        for (offset, packet) in received.iter().enumerate() {
            assert!(packet.marker);
            assert!(packet.descriptor.is_none());
            assert_eq!(packet.payload, [1, 77, 102 + u8::try_from(offset).unwrap()]);
            assert_eq!(
                packet.sequence,
                received[0]
                    .sequence
                    .wrapping_add(u16::try_from(offset).unwrap())
            );
            // All datagrams were admitted in the same virtual clock tick.
            assert_eq!(packet.timestamp, received[0].timestamp);
        }
        return;
    }
    let [last, following] = received.as_slice() else {
        panic!("complete entry: {received:?}")
    };
    assert!(
        last.marker
            && following.marker
            && last.descriptor.is_some()
            && following.descriptor.is_some()
    );
    assert_eq!(last.payload, [1, 77, 102]);
    assert_eq!(following.sequence, last.sequence.wrapping_add(1));
    assert_ne!(following.timestamp, last.timestamp);
    assert_eq!(following.payload, [1, 77, 103]);
}

#[test]
fn protected_data_rtp_crosses_exact_fabric_match_and_settles_its_sctp_writer() {
    use pulsebeam_proto::state::SctpRtpInstance;
    use str0m::media::Direction;
    let parameters = SctpRtpInstance {
        stream_id: 2,
        primary: 66,
        rtcp_sender: 99,
    };
    let input_scope = parameters.install(90_000, 1058).rtp_scope().unwrap();
    let output_scope = SctpRtpInstance {
        primary: 77,
        rtcp_sender: 98,
        ..parameters
    }
    .install(90_000, 1058)
    .rtp_scope()
    .unwrap();
    let wire = |scope: pulsebeam_proto::data_endpoint::SctpRtpScope| {
        pulsebeam_rtc::ChannelWire::new(
            PrimaryRtp::new(scope.ssrc.get(), scope.payload_type, scope.plaintext_bytes).unwrap(),
            scope.rtcp_sender.get(),
            true,
        )
        .unwrap()
    };
    let input = wire(input_scope);
    let output = wire(output_scope);
    let mut tx = Endpoint::new(Direction::SendOnly, input);
    let mut rx = Endpoint::new(Direction::RecvOnly, output);
    use crate::participant::direct_rtp::{admit_channel, whole};
    use pulsebeam_endpoint::client::egress::Projection;
    use pulsebeam_endpoint::client::timeline::Timeline;
    let mut projection = Projection::new(Timeline::new(u16::MAX, 1_500, 90_000, 64).unwrap());
    let incoming = tx.connect(input);
    let outgoing = rx.connect(output);
    assert_eq!(
        tx.rtc.send_rtp_data(
            tx.at(),
            incoming,
            pulsebeam_rtc::ChannelPacket {
                payload: b"wrong direction",
                ..Default::default()
            }
        ),
        Err(WriteError::InvalidState)
    );
    let publication = PublicationKey::Data(PublicationId::mint());
    let (control, actor, driver) = fabric::Control::fixture(publication);
    let mut fabric = ManagedService::without_socket(driver);
    use crate::fabric::turn;
    let connection = entity::ConnectionId::new();
    let publisher = actor
        .create_publisher(
            crate::fabric::Emission::OPAQUE,
            None,
            None,
            incoming.packet_budget(),
            None,
        )
        .unwrap();
    let (sink, mut subscriber) = control.subscriber(connection, None).unwrap();
    let authority = control
        .try_install(
            &publisher.source(),
            &sink,
            Grant::new(connection, publication),
        )
        .unwrap();
    assert_eq!(authority.install_state(), fabric::InstallState::Pending);
    turn(&mut fabric);
    assert_eq!(authority.install_state(), fabric::InstallState::Installed);

    let capture = |rtc: &RtcConnection, event| {
        let Event::DataChannel(DataChannelEvent::Message {
            installation,
            message,
            ..
        }) = event
        else {
            return;
        };
        assert_eq!(installation.channel(), outgoing.installation().channel());
        assert!(
            rtc.read_rtp_data(incoming, outgoing.installation(), &message)
                .is_none()
        );
        let Some(pulsebeam_rtc::ChannelMessage::Primary(rtp)) =
            rtc.read_rtp_data(incoming, installation, &message)
        else {
            return;
        };
        publisher.publish_datagram(
            u32::from(rtp.sequence).into(),
            Instant::now(),
            message.to_vec(),
            rtp.descriptor,
        );
    };
    let wrong_pt = wire(pulsebeam_proto::data_endpoint::SctpRtpScope {
        payload_type: 102,
        ..input_scope
    });
    for other in [output, wrong_pt] {
        assert!(
            tx.rtc
                .bind_rtp_data_channel(tx.installation, other)
                .is_none()
        );
    }

    // Short bytes are not byte-record headers. Fabric and both carrier edges
    // must forward the payload without using the application record format.
    let ceiling = vec![0xc0; input.primary().payload_budget()];
    for (sequence, bytes) in [
        (39, b"blocked".as_slice()),
        (40, b"xyz".as_slice()),
        (41, ceiling.as_slice()),
    ] {
        tx.inject(input, sequence, bytes);
        let delivery = (0..128)
            .find_map(|_| {
                tx.step(capture);
                turn(&mut fabric);
                subscriber.try_receive()
            })
            .expect("authenticated primary reached its exact Fabric match");
        assert_eq!(delivery.authority.id(), authority.id());
        assert!(delivery.authority.is_live());
        let image = &delivery.packet.image;
        assert_eq!(image.payload(), bytes);
        let at = rx.at();
        if sequence == 39 {
            // Refuse before SCTP submission. The next accepted image still owns
            // the initial output position, not the one after it.
            let blocked = admit_channel(
                &mut projection,
                &delivery,
                whole(&delivery, false).unwrap(),
                delivery.packet.arrival,
                0,
                |_| Err(WriteError::WouldBlock),
            );
            assert_eq!(blocked, Err(AdmissionError::Rtc(WriteError::WouldBlock)));
            continue;
        }
        admit_channel(
            &mut projection,
            &delivery,
            whole(&delivery, false).unwrap(),
            delivery.packet.arrival,
            0,
            |packet| rx.rtc.send_rtp_data(at, outgoing, packet),
        )
        .unwrap();
        for _ in 0..128 {
            rx.step(|_, _| {});
            if !rx.pair.data_received.is_empty() {
                break;
            }
        }
        let [message] = rx.pair.data_received.as_slice() else {
            panic!("exactly one channel message");
        };
        assert_eq!(message.id, rx.peer_channel);
        let decoded = output.primary().parse(&message.data).unwrap();
        assert_eq!(
            (decoded.sequence, decoded.timestamp, decoded.marker),
            (if sequence == 40 { u16::MAX } else { 0 }, 1_500, true)
        );
        assert_eq!(decoded.payload, bytes);
        rx.pair.data_received.clear();
    }

    let refresh = output.receiver_report("viewer", None, true).unwrap();
    rx.pair
        .peer
        .channel(rx.peer_channel)
        .unwrap()
        .write(true, &refresh)
        .unwrap();
    let mut observed = false;
    for _ in 0..128 {
        rx.step(|rtc, event| {
            if let Event::DataChannel(DataChannelEvent::Message {
                installation,
                message,
                ..
            }) = event
            {
                assert!(
                    rtc.read_rtp_data(incoming, installation, &message)
                        .is_none()
                );
                let Some(pulsebeam_rtc::ChannelMessage::Control(control)) =
                    rtc.read_rtp_data(outgoing, installation, &message)
                else {
                    panic!("missing feedback")
                };
                assert_eq!(control.cname, "viewer");
                assert!(control.refresh && !observed);
                observed = true;
            }
        });
        if observed {
            break;
        }
    }
    assert!(observed);
    tx.inject(input, 42, b"prefetched");
    let held = (0..128)
        .find_map(|_| {
            tx.step(capture);
            turn(&mut fabric);
            subscriber.try_receive()
        })
        .unwrap();
    let picture = || {
        let mut batch = outgoing.batch();
        for sequence in 1..=3 {
            batch
                .push(pulsebeam_rtc::ChannelPacket {
                    sequence,
                    marker: sequence == 3,
                    payload: b"entry",
                    ..Default::default()
                })
                .unwrap();
        }
        batch
    };
    let mut checks = 0;
    let at = rx.at();
    assert_eq!(
        rx.rtc.send_rtp_data_batch(at, picture(), || {
            checks += 1;
            if checks == 2 {
                authority.revoke();
            }
            held.authority.is_live()
        }),
        Err((1, WriteError::InvalidState))
    );
    assert_eq!(checks, 2);
    for _ in 0..64 {
        rx.step(|_, _| {});
    }
    let [first] = rx.pair.data_received.as_slice() else {
        panic!("only the committed prefix may cross the channel")
    };
    assert_eq!(output.primary().parse(&first.data).unwrap().sequence, 1);
    rx.pair.data_received.clear();
    assert!(!held.authority.is_live());
    assert_eq!(
        admit_channel(
            &mut projection,
            &held,
            whole(&held, false).unwrap(),
            held.packet.arrival,
            0,
            |_| panic!("revoked delivery reached the channel")
        ),
        Err(AdmissionError::Rtc(WriteError::InvalidState))
    );
    let at = rx.at();
    rx.rtc
        .cancel_data_channel_installation(at, outgoing.installation())
        .unwrap();
    assert_eq!(
        rx.rtc
            .send_rtp_data_batch(at, picture(), || panic!("stale writer")),
        Err((0, WriteError::InvalidState))
    );
    assert_eq!(
        rx.rtc.send_rtp_data(
            at,
            outgoing,
            pulsebeam_rtc::ChannelPacket {
                payload: held.packet.image.payload(),
                ..Default::default()
            }
        ),
        Err(WriteError::InvalidState)
    );
    let mut withheld = Vec::new();
    for _ in 0..64 {
        match rx.rtc.poll(at) {
            Output::Transmit(packet) => withheld.push(packet),
            Output::Event(Event::DataChannel(DataChannelEvent::ResetComplete { .. })) => {
                panic!("cutoff without a peer reset")
            }
            Output::Event(_) => {}
            Output::Idle { .. } => break,
            output => panic!("unexpected DATA cutoff output: {output:?}"),
        }
    }
    assert!(!withheld.is_empty());
    for packet in withheld {
        rx.deliver(packet);
    }
    let mut settled = false;
    for _ in 0..1000 {
        rx.step(|_, event| {
            if let Event::DataChannel(DataChannelEvent::ResetComplete { installation, .. }) = event
            {
                assert_eq!(installation, Some(outgoing.installation()));
                settled = true;
            }
        });
        if settled {
            break;
        }
    }
    assert!(settled, "wait for the exact installed SCTP writer");
    assert!(rx.pair.data_received.is_empty());
    tx.inject(input, 43, b"after-revoke");
    for _ in 0..16 {
        tx.step(capture);
    }
    turn(&mut fabric);
    assert!(subscriber.try_receive().is_none());

    tx.inject(output, 44, b"wrong-ssrc");
    let mut closed = false;
    for _ in 0..128 {
        tx.step(|_, event| match event {
            Event::DataChannel(DataChannelEvent::Closed { .. }) => closed = true,
            Event::DataChannel(DataChannelEvent::Message { .. }) => {
                panic!("invalid packet enqueued")
            }
            _ => {}
        });
        if closed {
            break;
        }
    }
    assert!(closed);
    assert!(
        tx.rtc
            .bind_rtp_data_channel(tx.installation, input)
            .is_none()
    );
}
