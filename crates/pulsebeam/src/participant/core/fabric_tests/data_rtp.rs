use std::{
    future::Future,
    pin::pin,
    task::{Context, Waker},
};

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

#[test]
fn described_opaque_entry_reaches_only_its_installed_channel_after_the_final_fragment() {
    exercise_channel_pressure(true);
}

#[test]
fn whole_opaque_packet_retries_after_sctp_capacity_returns() {
    exercise_channel_pressure(false);
}

fn exercise_channel_pressure(described: bool) {
    use crate::fabric::Emission;
    use crate::fabric::{
        RtpSourceEncoding,
        subscriber::{Interests, Target},
    };
    use pulsebeam_core::fabric::{Extension, ExtensionKind};
    use pulsebeam_proto::{data_endpoint as channel, state as wire};
    let sid = NonZeroU16::new(2).unwrap();
    let (mut peer, mut config, _, _, _, id) = endpoint_pair_with_control(
        str0m::media::MediaKind::Audio,
        str0m::media::Direction::RecvOnly,
        false,
        Some(sid),
        true,
    );
    let mut control = fabric_native_control(&mut config, native_data::unix_now());
    let publication = PublicationKey::Data(PublicationId::mint());
    let facts = wire::DataTrack {
        clock_rate: 90_000,
        dependency_descriptor: described,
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
    let (_upstream, track) =
        crate::track::new_layered_ssrcs(meta, vec![(encoding.primary, None)], Some(facts));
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
    let emission = Emission::opaque(facts).unwrap();
    let publisher = actor.publisher(emission, None).unwrap();
    let mut service = ManagedService::without_socket(driver);
    let mut turn = || {
        assert!(
            pin!(&mut service)
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    };
    let target = Target {
        connection: owner.connection_id,
        receiver: Some(FIRST_RESOURCE),
    };
    let mut interests = Interests::default();
    let grant = interests
        .replace(publication, &[target].into())
        .opened
        .pop()
        .unwrap();
    owner.fabric = Some(fabric);
    assert!(owner.install_direct_rtp(
        &publisher.source(),
        crate::participant::DirectInput::Local(described.then_some(encoding)),
        grant,
    ));
    turn();
    assert_eq!(owner.settle_direct_installs().count(), 1);
    assert!(fabric_confirmation(&mut control, &mut owner, Some(&track)).is_some());
    owner.update_downstream_allocations(peer.clock.monotonic);
    let output = VideoOutput::Sctp(DataChannelId::from_value(sid.get()));
    let mut publish = |sequence: u32, timestamp, marker: bool, descriptor: Option<&[u8]>| {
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
            bytes::Bytes::copy_from_slice(&[u8::from(marker), 77, 78]),
        )
        .unwrap();
        publisher.publish_rtp(
            fabric::Packet::local(image, sequence.into(), Instant::now()).into(),
            501,
        );
        turn();
    };
    if described {
        assert_eq!(
            owner.direct_selected_target(output, publication, Some(encoding)),
            Some(0)
        );
        publish(
            101,
            3000,
            false,
            Some(&[0x80, 0, 10, 0x80, 0, 0x3b, 0x40, 0]),
        );
        peer.clock.monotonic = peer.clock.monotonic.max(Instant::now());
        assert!(owner.drain_direct_rtp(peer.clock.monotonic).is_some());
        for _ in 0..16 {
            peer.step(&mut owner, None);
        }
        assert!(peer.data_received.is_empty());
    }
    publish(102, 3000, true, described.then_some(&[0x40, 0, 10]));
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
    if described {
        publish(103, 6000, true, Some(&[0xc0, 0, 11]));
        peer.clock.monotonic = peer.clock.monotonic.max(Instant::now());
        assert_eq!(
            owner.drain_direct_rtp(peer.clock.monotonic),
            Some(expires),
            "following frame displaced the complete entry"
        );
    }
    assert_eq!(owner.transport.connection_stats().buffered_data_bytes, 1044);
    peer.step(&mut owner, None);
    peer.enqueue_peer(&mut owner);
    let _ = ready.take();
    let turn = owner.turn(peer.clock.monotonic, &mut sink);
    assert!(turn.deadline.is_none_or(|at| at > peer.clock.monotonic));
    assert!(owner.transport.connection_stats().buffered_data_bytes <= 522);
    assert!(ready.take(), "ACK released capacity without a retry wake");
    assert!(peer.clock.monotonic < expires);
    assert_eq!(owner.drain_direct_rtp(peer.clock.monotonic), None);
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
    if !described {
        let [only] = received.as_slice() else {
            panic!("single packet: {received:?}")
        };
        assert!(only.marker && only.descriptor.is_none());
        assert_eq!(only.payload, [1, 77, 78]);
        return;
    }
    let [first, last, following] = received.as_slice() else {
        panic!("complete entry: {received:?}")
    };
    assert_eq!(last.sequence, first.sequence.wrapping_add(1));
    assert_eq!(last.timestamp, first.timestamp);
    assert!(
        !first.marker && last.marker && first.descriptor.is_some() && last.descriptor.is_some()
    );
    assert_eq!(first.payload, [0, 77, 78]);
    assert_eq!(last.payload, [1, 77, 78]);
    assert_eq!(following.sequence, last.sequence.wrapping_add(1));
    assert_ne!(following.timestamp, last.timestamp);
    assert_eq!(following.payload, [1, 77, 78]);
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
    use crate::rtp::fabric_egress::{Projection, timeline::Timeline};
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
    let turn = |service: &mut ManagedService<fabric::Driver>| {
        assert!(
            pin!(service)
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    };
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
        publisher.publish(
            fabric::Packet::local(
                FabricPacket::new(
                    Header {
                        profile: Profile::Opaque,
                        position: u32::from(rtp.sequence).into(),
                        marker: rtp.marker,
                        timestamp: rtp.timestamp,
                    },
                    &[],
                    bytes::Bytes::copy_from_slice(rtp.payload),
                )
                .unwrap(),
                rtp.sequence.into(),
                Instant::now(),
            )
            .into(),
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
