//! One real native peer, one RTC connection, no ongoing server SDP.
use super::{Native, is_twcc, native_peer};
use pulsebeam_agent_core::client_sdp as client;
use pulsebeam_rtc::{
    ConnectionConfig, ConnectionEntropy, Event, LocalCandidate, NetworkInput, Output,
    RtcConnection, RtpBinding, RtpCapabilities, RtpCodec, RtpCodecParameters, RtpConfiguration,
    RtpConfigurationLimits, RtpConfigurationPatch, RtpEncoding, RtpExtensionMapping, RtpWrite,
    SdpOffer, TransmitTarget,
};
use pulsebeam_rtc_simulation::{apply_answer, gathered_offer, publish_opus};
use pulsebeam_webrtc_sys::{
    ControlledSimulatedNetwork, ControlledWorld, DataChannelEvent, DataChannelSendResult,
    DataChannelState, MediaType, NetworkAddress, NetworkError, OpusInputFrame, PeerStatsRecord,
    RtpTransceiverDirection, RtpTransceiverDirectionValue, SessionDescription, SessionEvent,
    SessionPeerId, SessionReceiverId, SessionSenderId, SessionSourceId, SessionTransceiverId,
    SimulatedUdpSocket, VideoFrame,
};
use std::collections::{BTreeMap, BTreeSet};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};

fn sender_rtcp(session: &mut Native, transceiver: SessionTransceiverId) -> client::RtcpParameters {
    let sender = session.sender(transceiver).unwrap();
    let actual = session.get_sender_parameters(sender).unwrap().rtcp();
    let reduced_size = actual.reduced_size();
    assert!(actual.mux());
    let cname = actual.cname_bytes();
    let cname = if cname.is_empty() {
        session
            .transceiver_applied_local_cname(transceiver)
            .unwrap()
    } else {
        Some(cname)
    };
    client::RtcpParameters {
        cname: cname.map(|value| String::from_utf8(value).unwrap()),
        reduced_size,
    }
}

fn opus() -> RtpCodecParameters {
    RtpCodecParameters {
        name: Some("opus".into()),
        clock_rate: 48000,
        channels: Some(2),
        fmtp: [
            ("minptime".into(), "10".into()),
            ("useinbandfec".into(), "1".into()),
        ]
        .into_iter()
        .collect(),
        feedback: ["transport-cc".into()].into_iter().collect(),
    }
}
fn video_codec(name: &str) -> RtpCodecParameters {
    RtpCodecParameters {
        name: Some(name.into()),
        clock_rate: 90000,
        channels: None,
        fmtp: match name {
            "h264" => [
                ("packetization-mode".into(), "1".into()),
                ("level-asymmetry-allowed".into(), "1".into()),
                ("profile-level-id".into(), "42e01f".into()),
            ]
            .into_iter()
            .collect(),
            "vp9" => [("profile-id".into(), "0".into())].into_iter().collect(),
            _ => BTreeMap::new(),
        },
        feedback: ["nack", "nack pli", "ccm fir", "transport-cc"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
    }
}

fn profile() -> RtpCapabilities {
    RtpCapabilities {
        codecs: vec![
            opus(),
            video_codec("vp8"),
            video_codec("h264"),
            video_codec("vp9"),
        ]
        .into_iter()
        .map(|parameters| pulsebeam_rtc::RtpCodecCapability {
            repair: parameters.name.as_deref() != Some("opus"),
            parameters,
        })
        .collect(),
        extensions: [
            pulsebeam_rtc::MID_EXTENSION,
            pulsebeam_rtc::TWCC_EXTENSION,
            pulsebeam_rtc::RID_EXTENSION,
            pulsebeam_rtc::REPAIRED_RID_EXTENSION,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        feedback: pulsebeam_rtc::PacketFeedbackKind::TransportWide,
        limits: RtpConfigurationLimits::default(),
    }
}
fn client_capabilities(profile: &RtpCapabilities) -> client::Capabilities {
    client::Capabilities {
        codecs: profile
            .codecs
            .iter()
            .map(|supported| {
                let p = &supported.parameters;
                client::CodecCapability {
                    parameters: client::CodecParameters {
                        name: p.name.clone().unwrap(),
                        clock_rate: p.clock_rate,
                        channels: p.channels,
                        fmtp: p.fmtp.clone(),
                        feedback: p.feedback.clone(),
                    },
                    repair: supported.repair,
                }
            })
            .collect(),
        extensions: profile.extensions.clone(),
        rtcp_modes: [client::RtcpMode::Compound, client::RtcpMode::ReducedSize].into(),
    }
}
fn binding(value: &client::Binding) -> RtpBinding {
    assert!(
        value.complete(),
        "incomplete runtime sender facts are not RTC admission"
    );
    RtpBinding {
        extmap_allow_mixed: Some(value.extmap_allow_mixed),
        mid: value.mid.clone(),
        kind: match value.kind {
            client::Kind::Audio => pulsebeam_rtc::MediaKind::Audio,
            client::Kind::Video => pulsebeam_rtc::MediaKind::Video,
            _ => panic!("RTP kind"),
        },
        rtcp: pulsebeam_rtc::RtcpParameters {
            cname: value.rtcp.cname.clone().unwrap(),
            reduced_size: value.rtcp.reduced_size,
        },
        codec: RtpCodec {
            payload_type: value.codec.payload_type,
            parameters: RtpCodecParameters {
                name: Some(value.codec.parameters.name.clone()),
                clock_rate: value.codec.parameters.clock_rate,
                channels: value.codec.parameters.channels,
                fmtp: value.codec.parameters.fmtp.clone(),
                feedback: value.codec.parameters.feedback.clone(),
            },
            repair_payload_type: value.codec.repair.as_ref().map(|r| r.payload_type),
        },
        extensions: value
            .extensions
            .iter()
            .map(|e| RtpExtensionMapping {
                id: e.id,
                uri: e.uri.clone(),
            })
            .collect(),
        encodings: value
            .encodings
            .iter()
            .map(|e| RtpEncoding {
                primary: e.primary.unwrap(),
                repair: e.repair,
                rid: e.rid.clone(),
                active: e.runtime.active.unwrap_or(!e.paused),
            })
            .collect(),
    }
}
fn configuration(bindings: &client::Bindings) -> RtpConfiguration {
    RtpConfiguration {
        inbound: bindings.publications.iter().map(binding).collect(),
        outbound: bindings.receptions.iter().map(binding).collect(),
    }
}
fn configuration_patch(
    previous: &RtpConfiguration,
    next: &RtpConfiguration,
) -> RtpConfigurationPatch {
    let mut patch = RtpConfigurationPatch::default();
    for (old, current, updates) in [
        (&previous.inbound, &next.inbound, &mut patch.inbound),
        (&previous.outbound, &next.outbound, &mut patch.outbound),
    ] {
        updates.extend(
            current
                .iter()
                .filter(|binding| !old.contains(binding))
                .cloned(),
        );
        let primaries = current
            .iter()
            .flat_map(|binding| &binding.encodings)
            .map(|encoding| encoding.primary)
            .collect::<BTreeSet<_>>();
        patch.remove_encodings.extend(
            old.iter()
                .flat_map(|binding| &binding.encodings)
                .map(|encoding| encoding.primary)
                .filter(|ssrc| !primaries.contains(ssrc)),
        );
    }
    patch
}

fn local_offer(
    world: &ControlledWorld,
    session: &mut Native,
    peer: SessionPeerId,
) -> SessionDescription {
    // Re-parsing serialized RID SDP loses native StreamParams CNAME. Apply the owned description first.
    let setting = session.set_local_description_auto(peer).unwrap();
    gathered_offer(world, session, peer, setting)
}

struct Pump<'a> {
    session: Native,
    peer: SessionPeerId,
    world: &'a ControlledWorld,
    network: &'a ControlledSimulatedNetwork,
    socket: &'a SimulatedUdpSocket,
    connection: RtcConnection,
    start: Instant,
    origin: Duration,
    echo_mids: BTreeMap<String, String>,
    echo_sequences: BTreeMap<String, u64>,
    output_sources: BTreeMap<String, Vec<u8>>,
    received: Vec<(String, pulsebeam_rtc::RtpPacket)>,
    encodings: BTreeMap<u32, pulsebeam_rtc::EncodingInfo>,
    control: pulsebeam_rtc::DataChannelInstallation,
    control_packets: usize,
    feedback: usize,
    connected: bool,
    drop_primary: Option<(u8, u32)>,
    dropped_primary: Option<WireRtp>,
    repair_packets: Vec<WireRtp>,
}
impl Pump<'_> {
    fn now(&self) -> Instant {
        self.start + self.world.now().saturating_sub(self.origin)
    }
    fn drive(&mut self, millis: u32) {
        for _ in 0..millis {
            self.world.pump(512);
            while let Some(packet) = self.network.next_packet() {
                if packet.source == self.socket.local_address()
                    && let Some(header) = wire_rtp(&packet.payload)
                    && self.drop_primary == Some((header.payload_type, header.ssrc))
                {
                    self.drop_primary = None;
                    self.dropped_primary = Some(header);
                    self.network.drop_packet(packet.id).unwrap();
                    continue;
                }
                if packet.destination == self.socket.local_address() && is_twcc(&packet.payload) {
                    self.feedback += 1;
                }
                match self.network.deliver(packet.id) {
                    Ok(()) => {}
                    Err(NetworkError::DestinationUnavailable)
                        if packet.source == self.socket.local_address()
                            && packet.payload.get(4..8) == Some(&[0x21, 0x12, 0xa4, 0x42][..]) => {}
                    Err(error) => panic!("virtual delivery: {error:?}"),
                }
            }
            for _ in 0..16 {
                let Some(packet) = self.socket.try_receive() else {
                    break;
                };
                let local = self.socket.local_address();
                self.connection
                    .receive(
                        self.now(),
                        self.now(),
                        NetworkInput::Udp {
                            local: SocketAddr::new(local.ip(), local.port()),
                            remote: SocketAddr::new(packet.source.ip(), packet.source.port()),
                            ecn: None,
                            payload: packet.payload.into(),
                        },
                    )
                    .unwrap();
            }
            for _ in 0..512 {
                match self.connection.poll(self.now()) {
                    Output::Transmit(packet) => {
                        if matches!(packet.kind, pulsebeam_rtc::TransmitKind::Repair { .. }) {
                            self.repair_packets
                                .push(wire_rtp(&packet.payload).expect("repair RTP header"));
                        }
                        let TransmitTarget::Udp { remote, .. } = packet.target else {
                            panic!("UDP")
                        };
                        self.socket
                            .send_to(
                                NetworkAddress::new(remote.ip(), remote.port()).unwrap(),
                                packet.payload.to_vec(),
                            )
                            .unwrap();
                    }
                    Output::Event(Event::Connected) => self.connected = true,
                    Output::Event(Event::EncodingDiscovered(info)) => {
                        self.encodings.insert(info.ssrc, info);
                    }
                    Output::Event(Event::EncodingRetired { ssrc, .. }) => {
                        self.encodings.remove(&ssrc);
                    }
                    Output::Event(Event::Rtp { mid, packet, .. }) => {
                        if let Some(output) = self.echo_mids.get(mid.as_ref()) {
                            let sequence = self.echo_sequences.entry(output.clone()).or_default();
                            *sequence += 1;
                            let sequence = *sequence;
                            self.connection
                                .write_rtp(
                                    self.now(),
                                    output,
                                    RtpWrite {
                                        sequence,
                                        timestamp: packet.header.timestamp,
                                        marker: packet.header.marker,
                                        payload: self
                                            .output_sources
                                            .get(mid.as_ref())
                                            .cloned()
                                            .map(Into::into)
                                            .unwrap_or_else(|| packet.payload.clone()),
                                        extensions: vec![],
                                    },
                                )
                                .unwrap();
                        }
                        self.received.push((mid.to_string(), packet));
                    }
                    Output::Event(Event::DataChannel(
                        pulsebeam_rtc::DataChannelEvent::Message {
                            installation,
                            message,
                            ..
                        },
                    )) => {
                        assert_eq!(installation, self.control);
                        self.control_packets += 1;
                        self.connection
                            .send_installed_data(
                                self.now(),
                                installation,
                                super::echo(&message).into(),
                            )
                            .unwrap();
                    }
                    Output::Event(_) => {}
                    Output::Idle { next_wakeup } => {
                        if next_wakeup.is_some_and(|deadline| deadline <= self.now()) {
                            continue;
                        }
                        break;
                    }
                    Output::Closed(reason) => panic!("RTC closed: {reason:?}"),
                    _ => panic!("unknown output"),
                }
            }
            self.world.advance(Duration::from_millis(1)).unwrap();
        }
    }
    fn audio(&mut self, source: SessionSourceId, frames: u32) {
        for _ in 0..frames {
            let timestamp = u32::try_from(self.world.now().as_millis())
                .unwrap()
                .wrapping_mul(48);
            self.session
                .push_opus_at(
                    source,
                    &OpusInputFrame {
                        data: vec![0xf8, 0xff, 0xfe],
                        rtp_timestamp: timestamp,
                        samples_per_channel: 960,
                    },
                    self.world.now(),
                )
                .unwrap();
            self.drive(20);
        }
        self.drive(50);
    }
}

#[test]
fn negotiated_control_survives_dynamic_media_and_repair_without_server_sdp() {
    let world = ControlledWorld::acquire(37, Duration::from_secs(10)).unwrap();
    let network = world.create_network().unwrap();
    let client_endpoint = network
        .register_endpoint(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .unwrap();
    let server_endpoint = network
        .register_endpoint(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2)))
        .unwrap();
    let socket = server_endpoint.bind_udp(41000).unwrap();
    let (mut session, peer) = native_peer(&world, &client_endpoint, None);
    let channel = session
        .create_channel(peer, "continuity", super::native_control())
        .unwrap();
    let bootstrap = local_offer(&world, &mut session, peer);
    assert!(
        client::inspect(&bootstrap.sdp)
            .unwrap()
            .iter()
            .all(|m| m.kind == client::Kind::Application)
    );
    let local = socket.local_address();
    let mut accepted = RtcConnection::accept(
        ConnectionConfig {
            local_candidates: vec![LocalCandidate::Udp(SocketAddr::new(
                local.ip(),
                local.port(),
            ))],
            ..ConnectionConfig::default()
        },
        SdpOffer::new(bootstrap.sdp.clone()),
        Instant::now(),
        ConnectionEntropy::new([37; 32]),
    )
    .unwrap();
    assert!(accepted.session.inbound_media.is_empty() && accepted.session.senders.is_empty());
    let server_profile = profile();
    let mut context = client::Context::new(
        &bootstrap.sdp,
        accepted.answer.as_str(),
        client_capabilities(&server_profile),
        u32::MAX,
        client::Limits::default(),
    )
    .unwrap();
    apply_answer(&world, &mut session, peer, accepted.answer.as_str());
    let start = Instant::now();
    let control = super::install_control(&mut accepted.connection, start);
    let mut pump = Pump {
        session,
        peer,
        world: &world,
        network: &network,
        socket: &socket,
        connection: accepted.connection,
        start,
        origin: world.now(),
        echo_mids: BTreeMap::new(),
        echo_sequences: BTreeMap::new(),
        output_sources: BTreeMap::new(),
        received: vec![],
        encodings: BTreeMap::new(),
        control,
        control_packets: 0,
        feedback: 0,
        connected: false,
        drop_primary: None,
        dropped_primary: None,
        repair_packets: vec![],
    };
    pump.connection
        .set_rtp_capabilities(server_profile)
        .unwrap();
    pump.drive(500);
    assert!(
        pump.connected && pump.session.channel_state(channel).unwrap() == DataChannelState::Open
    );
    assert_eq!(
        pump.session
            .send(channel, super::control(1, 1, b"before media"))
            .unwrap(),
        DataChannelSendResult::Sent
    );
    pump.drive(100);
    assert_eq!(pump.control_packets, 1);
    let (source, transceiver) = publish_opus(
        &mut pump.session,
        peer,
        "dynamic-opus",
        RtpTransceiverDirection::SendReceive,
    );
    assert!(
        pump.session
            .transceiver_applied_local_cname(transceiver)
            .unwrap()
            .is_none()
    );
    let offer = local_offer(&world, &mut pump.session, peer);
    let media = client::inspect(&offer.sdp)
        .unwrap()
        .into_iter()
        .find(|m| m.kind == client::Kind::Audio)
        .unwrap();
    let selected = media
        .codecs
        .iter()
        .find(|c| c.parameters.name == "opus")
        .unwrap();
    assert_eq!(selected.parameters.fmtp, opus().fmtp);
    let owner = |key: &str| {
        Some(client::MediaOwner {
            key: client::MediaKey(key.into()),
            group: None,
        })
    };
    let candidate = context
        .prepare(
            &offer.sdp,
            &[client::Preparation {
                mid: media.mid.clone(),
                payload_type: selected.payload_type,
                publication: owner("microphone"),
                reception: owner("playback"),
            }],
        )
        .unwrap();
    apply_answer(pump.world, &mut pump.session, pump.peer, candidate.answer());
    let audio_candidate = candidate.id();
    context
        .finish(audio_candidate, client::ApplyOutcome::Applied)
        .unwrap();
    let sink = pump.session.receiver(transceiver).unwrap();
    pump.session.attach_encoded_audio(sink).unwrap();
    pump.audio(source, 5);
    assert!(
        pump.received.is_empty(),
        "sender traffic before declaration is not admission"
    );
    let mut observed = context.bindings().unwrap().publications[0]
        .encodings
        .clone();
    let sender = pump.session.sender(transceiver).unwrap();
    observed[0].primary = pump
        .session
        .get_sender_parameters(sender)
        .unwrap()
        .encodings()[0]
        .ssrc();
    context
        .observe_sender(
            &media.mid,
            &observed,
            &sender_rtcp(&mut pump.session, transceiver),
        )
        .unwrap();
    let configuration = configuration(context.bindings().unwrap());
    assert_eq!(configuration.outbound[0].encodings[0].primary, 1);
    pump.connection
        .configure_rtp(configuration.clone())
        .unwrap();
    pump.echo_mids.insert(media.mid.clone(), media.mid.clone());
    pump.audio(source, 10);
    assert!(pump.received.len() >= 10);
    assert!(pump.received.iter().all(|(mid, p)| mid == &media.mid
        && p.header.ssrc == configuration.inbound[0].encodings[0].primary
        && p.header.payload_type == selected.payload_type
        && p.payload.as_ref() == [0xf8, 0xff, 0xfe]));
    let mut decoded = 0;
    while let Some(frame) = pump.session.try_audio_frame(sink).unwrap() {
        assert_eq!(frame.data, [0xf8, 0xff, 0xfe]);
        decoded += 1;
    }
    assert!(decoded >= 10, "attributable native receive payloads");
    let mut invalid = configuration.clone();
    invalid.outbound[0].encodings[0].primary = invalid.inbound[0].encodings[0].primary;
    assert!(
        pump.connection
            .update_rtp(RtpConfigurationPatch {
                outbound: invalid.outbound,
                remove_encodings: BTreeSet::from([configuration.inbound[0].encodings[0].primary]),
                ..Default::default()
            })
            .is_err()
    );
    assert_eq!(
        pump.connection.rtp_configuration().as_ref(),
        Some(&configuration)
    );
    pump.echo_mids.remove(&media.mid);
    let mut paused = configuration.clone();
    for binding in &mut paused.outbound {
        for encoding in &mut binding.encodings {
            encoding.active = false;
        }
    }
    pump.connection
        .update_rtp(RtpConfigurationPatch {
            outbound: paused.outbound,
            ..Default::default()
        })
        .unwrap();
    pump.drive(100);
    while pump.session.try_audio_frame(sink).unwrap().is_some() {}
    let before = pump.received.len();
    pump.audio(source, 5);
    assert!(pump.received.len() > before && pump.session.try_audio_frame(sink).unwrap().is_none());
    assert_eq!(
        pump.session
            .send(channel, super::control(1, 2, b"during pause"))
            .unwrap(),
        DataChannelSendResult::Sent
    );
    pump.drive(100);
    assert_eq!(pump.control_packets, 2);
    pump.connection
        .update_rtp(RtpConfigurationPatch {
            outbound: configuration.outbound.clone(),
            ..Default::default()
        })
        .unwrap();
    pump.echo_mids.insert(media.mid.clone(), media.mid.clone());
    pump.output_sources
        .insert(media.mid.clone(), vec![0xf8, 0xff, 0xfe, 0]);
    pump.audio(source, 5);
    let mut switched = 0;
    while let Some(frame) = pump.session.try_audio_frame(sink).unwrap() {
        assert_eq!(frame.data, [0xf8, 0xff, 0xfe, 0]);
        switched += 1;
    }
    assert!(
        switched > 0,
        "another compatible fixture source uses the same output binding"
    );
    assert_eq!(
        pump.connection.rtp_configuration().as_ref(),
        Some(&configuration)
    );
    assert!(pump.feedback > 0);
    let stats = pump.connection.stats();
    assert_eq!(stats.senders.len(), 1);
    assert_eq!(
        stats.senders[0].ssrc,
        configuration.outbound[0].encodings[0].primary
    );
    assert!(stats.connection.rtp_bytes_in_flight < stats.connection.transmitted_rtp_bytes);
    assert_eq!(pump.control_packets, 2);
    let mut echoed = Vec::new();
    while let Some(event) = pump.session.try_channel_event(channel).unwrap() {
        if let DataChannelEvent::Message(message) = event {
            echoed.push(message);
        }
    }
    assert_eq!(
        echoed,
        vec![
            super::control(2, 1, b"before media"),
            super::control(2, 2, b"during pause")
        ]
    );
    let feedback_before_video = pump.feedback;
    video_cycles(&mut context, &mut pump, source, &configuration);
    encoding_cycles(
        &mut context,
        &mut pump,
        source,
        (&configuration, sink, audio_candidate),
    );
    assert!(pump.feedback > feedback_before_video);
    let final_message = super::control(1, 3, b"after encodings and repair");
    assert_eq!(
        pump.session.send(channel, final_message.clone()).unwrap(),
        DataChannelSendResult::Sent
    );
    pump.drive(100);
    let mut echoed = Vec::new();
    while let Some(event) = pump.session.try_channel_event(channel).unwrap() {
        if let DataChannelEvent::Message(message) = event {
            echoed.push(message);
        }
    }
    assert_eq!(
        echoed,
        vec![super::control(2, 3, b"after encodings and repair")]
    );
    assert_eq!(pump.control_packets, 3);
    let mut reference_frames = 0;
    while let Some(frame) = pump.session.try_audio_frame(sink).unwrap() {
        assert_eq!(frame.data, [0xf8, 0xff, 0xfe, 0]);
        reference_frames += 1;
    }
    assert!(
        reference_frames > 0,
        "reference source continues through video and encoding updates"
    );
    pump.session.close_peer(peer).unwrap();
    assert!(
        pump.session
            .transceiver_applied_local_cname(transceiver)
            .unwrap()
            .is_none()
    );
}

fn reconcile(
    context: &mut client::Context,
    pump: &mut Pump<'_>,
    offer: &str,
    requests: &[client::Preparation],
) -> client::Bindings {
    let candidate = context.prepare(offer, requests).unwrap();
    apply_answer(pump.world, &mut pump.session, pump.peer, candidate.answer());
    context
        .finish(candidate.id(), client::ApplyOutcome::Applied)
        .unwrap();
    let bindings = context.bindings().unwrap().clone();
    let mut configured = configuration(&bindings);
    let sections = client::inspect(offer).unwrap();
    let previous = pump.connection.rtp_configuration();
    if let Some(previous) = &previous {
        for (outbound, old, current) in [
            (false, &previous.inbound, &mut configured.inbound),
            (true, &previous.outbound, &mut configured.outbound),
        ] {
            for binding in old {
                if current.iter().any(|b| b.mid == binding.mid)
                    || requests.iter().any(|r| r.mid == binding.mid)
                {
                    continue;
                }
                // With no new owner request, a direction change pauses the
                // continuing physical leg. A stopped section is terminal.
                if sections.iter().any(|s| {
                    s.mid == binding.mid
                        && !s.stopped
                        && matches!(
                            (s.kind, binding.kind),
                            (client::Kind::Audio, pulsebeam_rtc::MediaKind::Audio)
                                | (client::Kind::Video, pulsebeam_rtc::MediaKind::Video)
                        )
                        && if outbound {
                            !s.direction.receives()
                        } else {
                            !s.direction.sends()
                        }
                }) {
                    let mut paused = binding.clone();
                    for encoding in &mut paused.encodings {
                        encoding.active = false;
                    }
                    current.push(paused);
                }
            }
        }
    }
    if let Some(previous) = previous {
        pump.connection
            .update_rtp(configuration_patch(&previous, &configured))
            .unwrap();
    } else {
        pump.connection
            .update_rtp(RtpConfigurationPatch::default())
            .unwrap();
        for binding in configured.inbound {
            pump.connection
                .update_rtp(RtpConfigurationPatch {
                    inbound: vec![binding],
                    ..Default::default()
                })
                .unwrap();
        }
        for binding in configured.outbound {
            pump.connection
                .update_rtp(RtpConfigurationPatch {
                    outbound: vec![binding],
                    ..Default::default()
                })
                .unwrap();
        }
    }
    bindings
}

fn video_frames(
    source: SessionSourceId,
    audio: SessionSourceId,
    pump: &mut Pump<'_>,
    value: u8,
    count: u32,
) {
    video_frames_sized(source, audio, pump, value, count, 64, 64);
}

fn video_frames_sized(
    source: SessionSourceId,
    audio: SessionSourceId,
    pump: &mut Pump<'_>,
    value: u8,
    count: u32,
    width: u32,
    height: u32,
) {
    for _ in 0..count {
        let area = usize::try_from(width * height).unwrap();
        let mut pixels = vec![value; area];
        pixels.resize(area * 3 / 2, 128);
        pump.session
            .push_raw_video(
                source,
                &VideoFrame::i420(
                    width,
                    height,
                    pixels,
                    i64::try_from(pump.world.now().as_micros()).unwrap(),
                    u32::try_from(pump.world.now().as_millis())
                        .unwrap()
                        .wrapping_mul(90),
                )
                .unwrap(),
            )
            .unwrap();
        pump.audio(audio, 1);
        pump.drive(13);
    }
    pump.drive(200);
}

fn assert_pixels(session: &mut Native, sink: SessionReceiverId, value: u8) -> usize {
    let mut received = 0;
    while let Some(frame) = session.try_raw_video_frame(sink).unwrap() {
        let y = usize::try_from(frame.width * frame.height).unwrap();
        let pixels = frame.buffer.as_bytes();
        let mean =
            pixels.iter().take(y).map(|p| u64::from(*p)).sum::<u64>() / u64::try_from(y).unwrap();
        assert!(
            mean.abs_diff(u64::from(value)) <= 8,
            "decoded source attribution: expected {value}, got {mean}"
        );
        received += 1;
    }
    received
}

#[derive(Clone, Copy, Debug)]
struct WireRtp {
    payload_type: u8,
    ssrc: u32,
    sequence: u16,
    timestamp: u32,
}
fn wire_rtp(payload: &[u8]) -> Option<WireRtp> {
    if payload.len() < 12 || payload[0] >> 6 != 2 {
        return None;
    }
    Some(WireRtp {
        payload_type: payload[1] & 127,
        ssrc: u32::from_be_bytes(payload[8..12].try_into().unwrap()),
        sequence: u16::from_be_bytes(payload[2..4].try_into().unwrap()),
        timestamp: u32::from_be_bytes(payload[4..8].try_into().unwrap()),
    })
}

fn isolated_frame_repair(
    source: SessionSourceId,
    audio: SessionSourceId,
    pump: &mut Pump<'_>,
    upstream: u32,
    output: &RtpBinding,
    sink: SessionReceiverId,
) -> WireRtp {
    let repair_ssrc = output.encodings[0].repair.unwrap();
    let repair_pt = output.codec.repair_payload_type.unwrap();
    let primary_ssrc = output.encodings[0].primary;
    pump.connection.request_keyframe(upstream).unwrap();
    pump.drive(20);
    let received_start = pump.received.len();
    let repair_start = pump.repair_packets.len();
    pump.dropped_primary = None;
    pump.drop_primary = Some((output.codec.payload_type, primary_ssrc));
    let mut noise = 0x9e37_79b9u32;
    let mut pixels: Vec<_> = (0..128 * 128)
        .map(|_| {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            (noise >> 24) as u8
        })
        .collect();
    pixels.resize(128 * 128 * 3 / 2, 128);
    pump.session
        .push_raw_video(
            source,
            &VideoFrame::i420(
                128,
                128,
                pixels,
                i64::try_from(pump.world.now().as_micros()).unwrap(),
                u32::try_from(pump.world.now().as_millis())
                    .unwrap()
                    .wrapping_mul(90),
            )
            .unwrap(),
        )
        .unwrap();
    // No later video input is permitted before recovery. Delivering later
    // fragments of this same real keyframe exposes the missing first packet.
    let deadline = pump.world.now() + Duration::from_secs(2);
    let mut recovered = 0;
    while pump.world.now() < deadline && recovered == 0 {
        pump.audio(audio, 1);
        recovered += assert_pixels(&mut pump.session, sink, 128);
    }
    let dropped = pump
        .dropped_primary
        .expect("one real primary packet was lost");
    let packets: Vec<_> = pump.received[received_start..]
        .iter()
        .filter(|(mid, _)| mid == &output.mid)
        .collect();
    assert!(
        packets.len() > 1,
        "the isolated real frame must be fragmented: payloads={:?}",
        packets
            .iter()
            .map(|(_, packet)| packet.payload.len())
            .collect::<Vec<_>>()
    );
    assert!(
        packets
            .iter()
            .all(|(_, packet)| packet.header.timestamp == dropped.timestamp),
        "no later primary frame can substitute for loss recovery"
    );
    assert!(
        recovered > 0,
        "source-attributable native decode requires the dropped first fragment"
    );
    let repair = pump.repair_packets[repair_start..]
        .iter()
        .find(|packet| packet.ssrc == repair_ssrc)
        .expect("native NACK caused a real negotiated RTX repair, not padding");
    assert_eq!(repair.payload_type, repair_pt);
    assert_ne!(repair.ssrc, primary_ssrc);
    *repair
}

fn runtime_encoding(
    encodings: &[pulsebeam_webrtc_sys::RtpEncodingParameters],
    rid: Option<&str>,
) -> client::RuntimeEncoding {
    let runtime = encodings
        .iter()
        .find(|encoding| {
            let actual = encoding.rid_bytes();
            (!actual.is_empty()).then_some(actual.as_slice()) == rid.map(str::as_bytes)
        })
        .expect("native encoding for negotiated RID");
    client::RuntimeEncoding {
        active: Some(runtime.active()),
        max_bitrate: runtime
            .max_bitrate_bps()
            .map(|bps| u64::try_from(bps).unwrap()),
        max_framerate: runtime.max_framerate(),
        scalability_mode: runtime
            .scalability_mode_bytes()
            .map(|mode| String::from_utf8(mode).unwrap()),
    }
}

fn observed_encodings(
    pump: &mut Pump<'_>,
    sender: SessionSenderId,
    binding: &client::Binding,
) -> Vec<client::Encoding> {
    let encodings = pump
        .session
        .get_sender_parameters(sender)
        .unwrap()
        .encodings();
    let request = pump.session.request_sender_stats(sender).unwrap();
    for _ in 0..2_000 {
        pump.drive(1);
        while let Some(event) = pump.session.try_peer_event(pump.peer).unwrap() {
            if let SessionEvent::Stats(snapshot) = event {
                assert_eq!(snapshot.operation_id, request);
                let values: Vec<_> = snapshot
                    .records()
                    .into_iter()
                    .filter_map(|entry| match entry {
                        PeerStatsRecord::OutboundRtp(value) => Some(value),
                        _ => None,
                    })
                    .collect();
                return binding
                    .encodings
                    .iter()
                    .map(|encoding| {
                        let stats = values
                            .iter()
                            .find(|value| {
                                value.mid.as_deref() == Some(binding.mid.as_bytes())
                                    && value.rid.as_deref()
                                        == encoding.rid.as_deref().map(str::as_bytes)
                            })
                            .expect("actual native MID/RID outbound stats, not inferred SSRCs");
                        let mut observed = encoding.clone();
                        observed.primary = stats.ssrc.map(|ssrc| u32::try_from(ssrc).unwrap());
                        observed.repair = if binding.codec.repair.is_some() {
                            stats.rtx_ssrc
                        } else {
                            None
                        };
                        observed.runtime = runtime_encoding(&encodings, encoding.rid.as_deref());
                        assert!(observed.primary.is_some());
                        assert_eq!(
                            observed.repair.is_some(),
                            binding.codec.repair.is_some(),
                            "required actual RTX identity is unavailable"
                        );
                        observed
                    })
                    .collect();
            }
        }
    }
    panic!("sender-scoped stats did not complete");
}

fn publication_passage(pump: &Pump<'_>, start: usize, binding: &RtpBinding) {
    for encoding in &binding.encodings {
        let packets: Vec<_> = pump.received[start..]
            .iter()
            .filter(|(mid, packet)| mid == &binding.mid && packet.header.ssrc == encoding.primary)
            .collect();
        if encoding.active {
            let info = &pump.encodings[&encoding.primary];
            assert_eq!(info.mid.as_ref(), binding.mid);
            assert_eq!(info.kind, binding.kind);
            assert_eq!(info.rid.as_deref(), encoding.rid.as_deref());
            assert_eq!(
                info.payloads.as_ref(),
                &[pulsebeam_rtc::RtpPayloadInfo {
                    payload_type: binding.codec.payload_type,
                    clock_rate: binding.codec.parameters.clock_rate,
                }]
            );
            assert!(
                !packets.is_empty(),
                "configured encoding has actual traffic: {} {:?}",
                binding.mid,
                encoding.rid
            );
            assert!(
                packets
                    .iter()
                    .all(|(_, packet)| packet.header.payload_type == binding.codec.payload_type)
            );
        } else {
            assert!(
                packets.is_empty(),
                "paused encoding has no admitted packets"
            );
        }
    }
}

fn assert_reference_audio_passage(
    pump: &mut Pump<'_>,
    start: usize,
    sink: SessionReceiverId,
    reference: &RtpBinding,
) {
    publication_passage(pump, start, reference);
    let mut frames = 0;
    while let Some(frame) = pump.session.try_audio_frame(sink).unwrap() {
        assert_eq!(frame.data, [0xf8, 0xff, 0xfe, 0]);
        frames += 1;
    }
    assert!(
        frames > 0,
        "new native delivery on the unaffected audio binding"
    );
}

fn encoding_cycles(
    context: &mut client::Context,
    pump: &mut Pump<'_>,
    audio: SessionSourceId,
    reference: (&RtpConfiguration, SessionReceiverId, client::CandidateId),
) {
    let (reference, audio_sink, stale_candidate) = reference;
    let codecs = video_codecs(&pump.session, "VP8");
    let mut sources = Vec::new();
    let mut transceivers = Vec::new();
    for index in 0..3 {
        let source = pump.session.create_raw_video_source().unwrap();
        let rids = if index == 2 {
            vec!["f".into(), "h".into()]
        } else {
            vec![]
        };
        let transceiver = pump
            .session
            .publish_video(
                pump.peer,
                source,
                &format!("encoding-{index}"),
                RtpTransceiverDirection::SendOnly,
                &rids,
            )
            .unwrap();
        pump.session
            .set_rtp_codec_preferences(transceiver, &codecs)
            .unwrap();
        sources.push(source);
        transceivers.push(transceiver);
    }
    pump.session
        .set_peer_bitrate(pump.peer, Some(3_000_000), Some(3_000_000), Some(5_000_000))
        .unwrap();
    let offer = local_offer(pump.world, &mut pump.session, pump.peer);
    let sections = client::inspect(&offer.sdp).unwrap();
    let requests: Vec<_> = transceivers
        .iter()
        .enumerate()
        .map(|(index, transceiver)| {
            let mid = pump.session.transceiver_mid(*transceiver).unwrap().unwrap();
            let section = sections.iter().find(|section| section.mid == mid).unwrap();
            client::Preparation {
                mid,
                payload_type: section
                    .codecs
                    .iter()
                    .find(|codec| codec.parameters.name == "vp8")
                    .unwrap()
                    .payload_type,
                publication: Some(client::MediaOwner {
                    key: client::MediaKey(format!("encoding-{index}")),
                    group: Some(client::MediaKey(
                        if index == 2 {
                            "rid-quality"
                        } else {
                            "independent-tiers"
                        }
                        .into(),
                    )),
                }),
                reception: None,
            }
        })
        .collect();
    let candidate = context.prepare(&offer.sdp, &requests).unwrap();
    let rid_mid = pump
        .session
        .transceiver_mid(transceivers[2])
        .unwrap()
        .unwrap();
    let rid_binding = candidate
        .bindings()
        .publications
        .iter()
        .find(|binding| binding.mid == rid_mid)
        .unwrap()
        .clone();
    assert_eq!(rid_binding.encodings.len(), 2);
    assert!(
        !rid_binding.complete(),
        "RID preparation is not sender-identity admission"
    );
    apply_answer(pump.world, &mut pump.session, pump.peer, candidate.answer());
    let live_audio = context.bindings().unwrap().clone();
    assert_eq!(
        context.finish(stale_candidate, client::ApplyOutcome::Applied),
        Err(client::Error::CandidateState)
    );
    assert_eq!(context.bindings().unwrap(), &live_audio);
    context
        .finish(candidate.id(), client::ApplyOutcome::Applied)
        .unwrap();
    while pump.session.try_audio_frame(audio_sink).unwrap().is_some() {}
    let before_declaration = pump.received.len();
    for (index, source) in sources.iter().enumerate() {
        video_frames_sized(*source, audio, pump, 70 + index as u8 * 50, 8, 640, 360);
    }
    assert!(
        pump.received[before_declaration..]
            .iter()
            .all(|(mid, _)| mid == &reference.inbound[0].mid),
        "native discovery traffic is not implicitly admitted"
    );
    assert_reference_audio_passage(pump, before_declaration, audio_sink, &reference.inbound[0]);
    assert!(
        rid_binding.rtcp.cname.is_none(),
        "RID SDP must exercise omitted CNAME"
    );
    let native_cname = pump
        .session
        .transceiver_applied_local_cname(transceivers[2])
        .unwrap()
        .unwrap();
    assert!(!native_cname.is_empty());
    let sender = pump.session.sender(transceivers[2]).unwrap();
    let observations = observed_encodings(pump, sender, &rid_binding);
    let actual_rtcp = sender_rtcp(&mut pump.session, transceivers[2]);
    assert_eq!(
        actual_rtcp.cname.as_deref().unwrap().as_bytes(),
        native_cname
    );
    context
        .observe_sender(&rid_mid, &observations, &actual_rtcp)
        .unwrap_or_else(|error| {
            panic!(
                "sender observation {error:?}: prepared RTCP {:?}, native RTCP {actual_rtcp:?}",
                rid_binding.rtcp
            )
        });
    let accepted = context.bindings().unwrap().clone();
    assert!(accepted.publications.iter().all(client::Binding::complete));
    let tiers: Vec<_> = accepted
        .publications
        .iter()
        .filter(|binding| binding.group == Some(client::MediaKey("independent-tiers".into())))
        .collect();
    assert_eq!(tiers.len(), 2);
    assert_ne!(tiers[0].encodings[0].primary, tiers[1].encodings[0].primary);
    let declared = configuration(&accepted);
    let unchanged_descriptions = pump.session.descriptions(pump.peer).unwrap();
    while pump.session.try_audio_frame(audio_sink).unwrap().is_some() {}
    assert_eq!(
        pump.connection.rtp_configuration().as_ref(),
        Some(reference)
    );
    pump.connection
        .update_rtp(configuration_patch(reference, &declared))
        .unwrap();
    assert_eq!(
        pump.connection.rtp_configuration().as_ref(),
        Some(&declared)
    );
    let start = pump.received.len();
    for (index, source) in sources.iter().enumerate() {
        video_frames_sized(*source, audio, pump, 70 + index as u8 * 50, 8, 640, 360);
    }
    for binding in declared
        .inbound
        .iter()
        .filter(|binding| binding.mid != reference.inbound[0].mid)
    {
        publication_passage(pump, start, binding);
    }
    let rid_config = declared
        .inbound
        .iter()
        .find(|binding| binding.mid == rid_mid)
        .unwrap();
    for encoding in &rid_config.encodings {
        assert!(
            pump.received[start..].iter().any(|(mid, packet)| {
                mid == &rid_mid
                    && packet.header.ssrc == encoding.primary
                    && packet.extensions.iter().any(|extension| {
                        extension.uri.as_ref() == pulsebeam_rtc::RID_EXTENSION
                            && extension.value.as_ref() == encoding.rid.as_ref().unwrap().as_bytes()
                    })
            }),
            "actual negotiated RID extension matches its observed primary"
        );
    }
    assert_reference_audio_passage(pump, start, audio_sink, &reference.inbound[0]);
    let mut tier = |transceiver: &SessionTransceiverId| {
        let mid = pump.session.transceiver_mid(*transceiver).unwrap().unwrap();
        declared.inbound.iter().find(|b| b.mid == mid).unwrap()
    };
    let mut collision = tier(&transceivers[0]).clone();
    collision.encodings[0].primary = rid_config.encodings[0].repair.unwrap();
    let would_remove = tier(&transceivers[1]);
    while pump.session.try_audio_frame(audio_sink).unwrap().is_some() {}
    assert_eq!(
        pump.connection.update_rtp(RtpConfigurationPatch {
            inbound: vec![collision],
            remove_encodings: BTreeSet::from([would_remove.encodings[0].primary]),
            ..Default::default()
        }),
        Err(pulsebeam_rtc::RtpConfigurationError::Collision)
    );
    assert_eq!(
        pump.connection.rtp_configuration().as_ref(),
        Some(&declared)
    );
    let start = pump.received.len();
    video_frames_sized(sources[1], audio, pump, 120, 4, 640, 360);
    publication_passage(pump, start, would_remove);
    assert_reference_audio_passage(pump, start, audio_sink, &reference.inbound[0]);

    for active in [false, true] {
        let mut parameters = pump.session.get_sender_parameters(sender).unwrap();
        let mut encodings = parameters.encodings();
        encodings[0].set_active(active);
        encodings[0].set_max_bitrate_bps(Some(400_000));
        parameters.set_encodings(&encodings);
        pump.session
            .set_sender_parameters(sender, &parameters)
            .unwrap();
        let current = context
            .bindings()
            .unwrap()
            .publications
            .iter()
            .find(|binding| binding.mid == rid_mid)
            .unwrap()
            .clone();
        let encodings = pump
            .session
            .get_sender_parameters(sender)
            .unwrap()
            .encodings();
        let mut observed = current.encodings.clone();
        for encoding in &mut observed {
            let runtime = runtime_encoding(&encodings, encoding.rid.as_deref());
            encoding.runtime.active = runtime.active;
            encoding.runtime.max_bitrate = runtime.max_bitrate;
        }
        context
            .observe_sender(
                &rid_mid,
                &observed,
                &sender_rtcp(&mut pump.session, transceivers[2]),
            )
            .unwrap();
        let current = configuration(context.bindings().unwrap());
        pump.connection
            .update_rtp(RtpConfigurationPatch {
                inbound: current
                    .inbound
                    .iter()
                    .filter(|binding| binding.mid == rid_mid)
                    .cloned()
                    .collect(),
                ..Default::default()
            })
            .unwrap();
        pump.audio(audio, 2);
        let start = pump.received.len();
        video_frames_sized(sources[2], audio, pump, 170, 8, 640, 360);
        let rid = current
            .inbound
            .iter()
            .find(|binding| binding.mid == rid_mid)
            .unwrap();
        publication_passage(pump, start, rid);
        for (old, new) in rid_config.encodings.iter().zip(&rid.encodings) {
            assert_eq!(
                (old.primary, old.repair, &old.rid),
                (new.primary, new.repair, &new.rid)
            );
        }
        let descriptions = pump.session.descriptions(pump.peer).unwrap();
        assert_eq!(
            descriptions.current_local,
            unchanged_descriptions.current_local
        );
        assert_eq!(
            descriptions.current_remote,
            unchanged_descriptions.current_remote
        );
    }
    for transceiver in transceivers {
        pump.session.stop_standard(transceiver).unwrap();
    }
    let offer = local_offer(pump.world, &mut pump.session, pump.peer);
    let retired = reconcile(context, pump, &offer.sdp, &[]);
    assert_eq!(configuration(&retired), *reference);
}

fn video_codecs(session: &Native, name: &str) -> Vec<pulsebeam_webrtc_sys::RtpCodecCapability> {
    session
        .get_rtp_sender_capabilities(MediaType::Video)
        .unwrap()
        .into_iter()
        .filter(|codec| {
            let actual = codec.name_bytes();
            let params = codec.parameters();
            let has =
                |key: &[u8], value: &[u8]| params.iter().any(|p| p.key == key && p.value == value);
            actual.eq_ignore_ascii_case(b"rtx")
                || (actual == name.as_bytes()
                    && match name {
                        "H264" => {
                            has(b"packetization-mode", b"1") && has(b"profile-level-id", b"42e01f")
                        }
                        "VP9" => has(b"profile-id", b"0"),
                        _ => true,
                    })
        })
        .collect()
}

fn video_cycles(
    context: &mut client::Context,
    pump: &mut Pump<'_>,
    audio: SessionSourceId,
    reference: &RtpConfiguration,
) {
    let mut previous_primary = None;
    for (index, name) in ["VP8", "H264", "VP9"].into_iter().enumerate() {
        let source = pump.session.create_raw_video_source().unwrap();
        let transceiver = pump
            .session
            .publish_video(
                pump.peer,
                source,
                &format!("video-{index}"),
                RtpTransceiverDirection::SendReceive,
                &[],
            )
            .unwrap();
        let codecs = video_codecs(&pump.session, name);
        assert!(!codecs.is_empty(), "native {name} capability");
        pump.session
            .set_rtp_codec_preferences(transceiver, &codecs)
            .unwrap();
        let offer = local_offer(pump.world, &mut pump.session, pump.peer);
        let media = client::inspect(&offer.sdp)
            .unwrap()
            .into_iter()
            .find(|m| m.kind == client::Kind::Video && !m.stopped)
            .unwrap();
        let selected = media
            .codecs
            .iter()
            .find(|c| c.parameters.name.eq_ignore_ascii_case(name))
            .unwrap();
        let owner = |suffix: &str| {
            Some(client::MediaOwner {
                key: client::MediaKey(format!("video-{index}-{suffix}")),
                group: Some(client::MediaKey("logical-video".into())),
            })
        };
        let bindings = reconcile(
            context,
            pump,
            &offer.sdp,
            &[client::Preparation {
                mid: media.mid.clone(),
                payload_type: selected.payload_type,
                publication: owner("publication"),
                reception: owner("output"),
            }],
        );
        let current = configuration(&bindings);
        assert_eq!(
            current.inbound[0], reference.inbound[0],
            "reference publication remains intact"
        );
        assert_eq!(
            current.outbound[0], reference.outbound[0],
            "reference output remains intact"
        );
        let output = current
            .outbound
            .iter()
            .find(|b| b.mid == media.mid)
            .unwrap();
        let primary = output.encodings[0].primary;
        assert_ne!(
            Some(primary),
            previous_primary,
            "fresh codec section must use fresh protection identity"
        );
        previous_primary = Some(primary);
        let video_sink = pump.session.receiver(transceiver).unwrap();
        pump.session.attach_raw_video(video_sink).unwrap();
        pump.echo_mids.insert(media.mid.clone(), media.mid.clone());
        let value = 48 + u8::try_from(index).unwrap() * 64;
        let reference_before = pump
            .received
            .iter()
            .filter(|(mid, _)| mid == &reference.inbound[0].mid)
            .count();
        video_frames(source, audio, pump, value, 8);
        assert!(
            assert_pixels(&mut pump.session, video_sink, value) > 0,
            "real {name} primary passage through RTC and native decoding"
        );
        assert!(pump.received.iter().any(|(mid, packet)| mid == &media.mid
            && packet.header.payload_type == selected.payload_type));
        assert!(
            pump.received
                .iter()
                .filter(|(mid, _)| mid == &reference.inbound[0].mid)
                .count()
                > reference_before
        );
        if index == 0 {
            let upstream = current
                .inbound
                .iter()
                .find(|binding| binding.mid == media.mid)
                .unwrap()
                .encodings[0]
                .primary;
            let first_repair =
                isolated_frame_repair(source, audio, pump, upstream, output, video_sink);
            pump.session
                .set_direction_value(transceiver, RtpTransceiverDirectionValue::Inactive)
                .unwrap();
            let offer = local_offer(pump.world, &mut pump.session, pump.peer);
            reconcile(context, pump, &offer.sdp, &[]);
            pump.echo_mids.remove(&media.mid);
            pump.drive(100);
            while pump
                .session
                .try_raw_video_frame(video_sink)
                .unwrap()
                .is_some()
            {}
            pump.audio(audio, 3);
            assert!(
                pump.session
                    .try_raw_video_frame(video_sink)
                    .unwrap()
                    .is_none()
            );
            pump.session
                .set_direction_value(transceiver, RtpTransceiverDirectionValue::SendOnly)
                .unwrap();
            let offer = local_offer(pump.world, &mut pump.session, pump.peer);
            reconcile(context, pump, &offer.sdp, &[]);
            let before = pump.received.len();
            video_frames(source, audio, pump, value, 3);
            assert!(
                pump.received.len() > before
                    && pump
                        .session
                        .try_raw_video_frame(video_sink)
                        .unwrap()
                        .is_none()
            );
            pump.session
                .set_direction_value(transceiver, RtpTransceiverDirectionValue::SendReceive)
                .unwrap();
            let offer = local_offer(pump.world, &mut pump.session, pump.peer);
            let readded = reconcile(context, pump, &offer.sdp, &[]);
            assert_eq!(
                readded
                    .receptions
                    .iter()
                    .find(|b| b.mid == media.mid)
                    .unwrap()
                    .encodings[0]
                    .primary,
                Some(primary)
            );
            pump.echo_mids.insert(media.mid.clone(), media.mid.clone());
            let publication = readded
                .publications
                .iter()
                .find(|b| b.mid == media.mid)
                .unwrap();
            pump.connection
                .request_keyframe(publication.encodings[0].primary.unwrap())
                .unwrap();
            pump.drive(20);
            video_frames(source, audio, pump, value, 4);
            assert!(
                assert_pixels(&mut pump.session, video_sink, value) > 0,
                "duplex re-admission retains native receive continuity"
            );
            let next_repair =
                isolated_frame_repair(source, audio, pump, upstream, output, video_sink);
            let repair_delta = next_repair.sequence.wrapping_sub(first_repair.sequence);
            assert!(
                repair_delta > 0 && repair_delta < 32768,
                "exact-binding re-admission retains independent RTX numbering"
            );
        }
        pump.session.stop_standard(transceiver).unwrap();
        let offer = local_offer(pump.world, &mut pump.session, pump.peer);
        let stopped = reconcile(context, pump, &offer.sdp, &[]);
        assert!(
            !stopped
                .publications
                .iter()
                .chain(&stopped.receptions)
                .any(|b| b.mid == media.mid)
        );
        pump.echo_mids.remove(&media.mid);
        pump.audio(audio, 2);
    }
}
