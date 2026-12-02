// Test-only fixtures for the H264 padding and full-native codec controls.
const KEY: &[u8] = &[
    0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x0a, 0xd9, 0x1e, 0x84, 0, 0, 3, 0, 4, 0, 0, 3, 0, 0xf0, 0x3c,
    0x48, 0x99, 0x20, 0, 0, 0, 1, 0x68, 0xcb, 0x80, 0xc4, 0xb2, 0, 0, 0, 1, 0x65, 0x88, 0x84, 0xf1,
    0x18, 0xa0, 0, 0x20, 0x5b, 0x1c, 0, 4, 7, 0xe3, 0x80, 0, 0x80, 0xfe,
];
const FRAME_TAG: &[u8; 16] = b"pulsebeam-frame:";

fn frame(id: usize) -> Vec<u8> {
    let size = if id.is_multiple_of(60) {
        20_000
    } else {
        4_000 + id % 5 * 700
    };
    // Preserve the complete test-fixture slice from libwebrtc-sys/tests/video.rs.
    // The source API admits SEI, not filler_data NALs. Unregistered user data
    // carries identity and padding without modifying the coded picture.
    let payload_len = (1..=size / 255 + 1)
        .find_map(|header_len| {
            let payload_len = size - KEY.len() - 7 - header_len;
            (payload_len / 255 + 1 == header_len).then_some(payload_len)
        })
        .unwrap();
    let mut bytes = KEY[..34].to_vec();
    bytes.extend_from_slice(&[0, 0, 0, 1, 6, 5]);
    bytes.resize(bytes.len() + payload_len / 255, 255);
    bytes.push(u8::try_from(payload_len % 255).unwrap());
    bytes.extend_from_slice(FRAME_TAG);
    bytes.extend_from_slice(format!("{id:08x}").as_bytes());
    bytes.resize(size - (KEY.len() - 34) - 1, 0x55);
    bytes.push(0x80);
    bytes.extend_from_slice(&KEY[34..]);
    assert_eq!(bytes.len(), size);
    bytes
}

struct Native {
    peers: [PeerConnection; 2],
    source: Option<EncodedVideoSource>,
    raw_source: Option<VideoSource>,
    sender: RtpSender,
    sinks: Vec<EncodedVideoSink>,
    decoded_sinks: Vec<VideoSink>,
    decode_video: bool,
    operations: Vec<(usize, OperationCompletion)>,
    gathered: [bool; 2],
    connected: [bool; 2],
    network: ControlledSimulatedNetwork,
    _endpoints: Vec<NetworkEndpoint>,
    _factories: Vec<PeerConnectionFactory>,
    _input: EncodedVideoInput,
    _track: VideoTrack,
    world: ControlledWorld,
    link: Link<u64>,
    ip_udp_overhead: usize,
    scream_feedback: std::sync::mpsc::Receiver<()>,
}
impl Native {
    fn configured(seed: u64, scenario: Scenario, options: NativeOptions) -> Self {
        let NativeOptions {
            decode_video,
            raw_video,
            disable_frame_dropper,
            controller,
            initial_bps,
            minimum_bps,
        } = options;
        assert!(!disable_frame_dropper || raw_video);
        let (controller_log, scream_feedback) = ControllerLog::channel();
        let world = ControlledWorld::acquire(seed, Duration::from_secs(10)).unwrap();
        let network = world.create_network().unwrap();
        let endpoints: Vec<_> = [Ipv4Addr::new(10, 79, 0, 1), Ipv4Addr::new(10, 79, 0, 2)]
            .into_iter()
            .map(|ip| network.register_endpoint(ip.into()).unwrap())
            .collect();
        let input = EncodedVideoInput::new().unwrap();
        let decoder = if decode_video {
            VideoDecoderFactoryHandle::builtin().unwrap()
        } else {
            input.encoded_receive_factory().unwrap()
        };
        let factories: Vec<_> = endpoints
            .iter()
            .enumerate()
            .map(|(who, endpoint)| {
                let builder = world
                    .peer_factory_builder()
                    .unwrap()
                    .network_manager(endpoint.network_manager().unwrap())
                    .packet_socket_factory(endpoint.packet_socket_factory().unwrap())
                    .video_encoder_factory(if raw_video {
                        VideoEncoderFactoryHandle::builtin().unwrap()
                    } else {
                        input.encoder_factory()
                    })
                    .video_decoder_factory(decoder.clone());
                let builder = if who == 0 {
                    builder.event_log_factory(controller_log.clone())
                } else {
                    builder
                };
                builder.build().unwrap()
            })
            .collect();
        let peers = [
            factories[0]
                .create_peer_connection_with_dependencies(
                    PeerConfiguration::default().into(),
                    PeerConnectionDependencies::default().field_trials(NativeTrials {
                        base: factories[0].field_trials(),
                        controller,
                        disable_frame_dropper,
                    }),
                )
                .unwrap(),
            factories[1]
                .create_peer_connection(PeerConfiguration::default())
                .unwrap(),
        ];
        peers[0]
            .set_bitrate(minimum_bps, Some(initial_bps), None)
            .unwrap();
        let source = (!raw_video).then(|| input.create_source(&factories[0]).unwrap());
        let raw_source = raw_video.then(|| factories[0].create_video_source().unwrap());
        let track = if let Some(raw) = &raw_source {
            factories[0]
                .create_video_track("udp-baseline", raw)
                .unwrap()
        } else {
            source
                .as_ref()
                .unwrap()
                .create_track(&factories[0], "encoded-trace")
                .unwrap()
        };
        let transceiver = peers[0]
            .add_video_transceiver(&track, RtpTransceiverDirection::SendOnly)
            .unwrap();
        let codecs: Vec<_> = peers[0]
            .video_sender_capabilities()
            .unwrap()
            .into_iter()
            .filter(|codec| codec.format().name == "H264")
            .collect();
        assert!(!codecs.is_empty());
        transceiver.set_codec_preferences(&codecs).unwrap();
        let mut native = Self {
            peers,
            source,
            raw_source,
            sender: transceiver.sender(),
            sinks: Vec::new(),
            decoded_sinks: Vec::new(),
            decode_video,
            operations: Vec::new(),
            gathered: [false; 2],
            connected: [false; 2],
            network,
            _endpoints: endpoints,
            _factories: factories,
            _input: input,
            _track: track,
            world,
            link: Link::new(scenario, seed, u64::MAX / 4),
            ip_udp_overhead: if decode_video { 28 } else { 0 },
            scream_feedback,
        };
        let offer_op = native.peers[0].create_offer().unwrap();
        let offer = native.operation(0, offer_op).unwrap();
        let set_op = native.peers[0].set_local_description(offer).unwrap();
        native.operation(0, set_op);
        let offer = native.gather(0);
        let set_op = native.peers[1].set_remote_description(offer).unwrap();
        native.operation(1, set_op);
        let answer_op = native.peers[1].create_answer().unwrap();
        let answer = native.operation(1, answer_op).unwrap();
        let set_op = native.peers[1].set_local_description(answer).unwrap();
        native.operation(1, set_op);
        let answer = native.gather(1);
        let set_op = native.peers[0].set_remote_description(answer).unwrap();
        native.operation(0, set_op);
        for _ in 0..2000 {
            native.warm_tick();
            if native.connected == [true; 2]
                && (!native.sinks.is_empty() || !native.decoded_sinks.is_empty())
            {
                break;
            }
        }
        assert_eq!(native.connected, [true; 2]);
        assert!(!native.sinks.is_empty() || !native.decoded_sinks.is_empty());
        for _ in 0..200 {
            native.warm_tick();
        }
        native
    }
    fn events(&mut self) {
        for who in 0..2 {
            while let Some(event) = self.peers[who].try_next_event() {
                match event {
                    PeerConnectionEvent::OperationComplete(result) => {
                        self.operations.push((who, result));
                    }
                    PeerConnectionEvent::IceGatheringStateChanged(state) => {
                        self.gathered[who] = state == IceGatheringState::Complete;
                    }
                    PeerConnectionEvent::ConnectionStateChanged(state) => {
                        self.connected[who] = state == ConnectionState::Connected;
                    }
                    PeerConnectionEvent::Track(transceiver) if who == 1 => {
                        if self.decode_video {
                            self.decoded_sinks.push(
                                transceiver
                                    .receiver()
                                    .track()
                                    .unwrap()
                                    .attach_sink()
                                    .unwrap(),
                            );
                        } else {
                            self.sinks
                                .push(transceiver.receiver().attach_encoded_sink().unwrap());
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    fn pump(&self) {
        for _ in 0..32 {
            let result = self.world.pump(512);
            assert!(!result.blocked, "native dispatch unexpectedly blocked");
            if !result.ready {
                return;
            }
            assert!(result.dispatched > 0);
        }
        panic!("native continuation did not settle");
    }
    fn warm_tick(&mut self) {
        let at = u64::try_from(self.world.now().as_millis()).unwrap() - 10_000;
        self.pump();
        while let Some((_, id)) = self.link.pop(at) {
            self.network.deliver(id).unwrap();
        }
        self.pump();
        while let Some(packet) = self.network.next_packet() {
            let from = usize::from(packet.source.ip() != Ipv4Addr::new(10, 79, 0, 1));
            if let Err(id) = self.link.push(
                at,
                from,
                packet.payload.len() + self.ip_udp_overhead,
                packet.id,
            ) {
                self.network.drop_packet(id).unwrap();
            }
        }
        self.events();
        self.world.advance(Duration::from_millis(1)).unwrap();
    }
    fn operation(&mut self, who: usize, id: OperationId) -> Option<SessionDescription> {
        for _ in 0..2000 {
            self.warm_tick();
            if let Some(at) = self
                .operations
                .iter()
                .position(|(owner, op)| *owner == who && op.operation_id == id)
            {
                return self.operations.remove(at).1.result.unwrap();
            }
        }
        panic!("native operation timed out");
    }
    fn gather(&mut self, who: usize) -> SessionDescription {
        for _ in 0..2000 {
            self.warm_tick();
            if self.gathered[who] {
                let descriptions = self.peers[who].descriptions().unwrap();
                return descriptions
                    .pending_local
                    .or(descriptions.current_local)
                    .unwrap();
            }
        }
        panic!("native gathering timed out");
    }
}
impl Drop for Native {
    fn drop(&mut self) {
        if let Some(source) = &mut self.source {
            source.close().unwrap();
        }
        if let Some(source) = &mut self.raw_source {
            source.close().unwrap();
        }
        self.decoded_sinks.clear();
        for sink in &mut self.sinks {
            sink.close();
        }
        for peer in &mut self.peers {
            peer.close().unwrap();
        }
    }
}
