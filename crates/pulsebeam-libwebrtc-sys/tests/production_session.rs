use std::{
    collections::HashSet,
    sync::mpsc::{SyncSender, sync_channel},
    task::{Context, Wake, Waker},
    thread,
    time::{Duration, Instant},
};

#[path = "support/h264.rs"]
mod h264;
use native_test_support::poll_native_until;
use pulsebeam_webrtc_sys::*;

struct Notification(SyncSender<()>);

impl Wake for Notification {
    #[allow(
        clippy::disallowed_types,
        reason = "Wake receives the retained native readiness handle as an Arc"
    )]
    fn wake(self: std::sync::Arc<Self>) {
        // Readiness is level-triggered. One pending notification is enough.
        let _ = self.0.try_send(());
    }
}

fn wait(session: &mut Session) {
    let (notify, notified) = sync_channel(1);
    #[allow(
        clippy::disallowed_types,
        reason = "the test observes the real cross-thread SDK waker"
    )]
    let waker = Waker::from(std::sync::Arc::new(Notification(notify)));
    if session
        .poll_ready(&mut Context::from_waker(&waker))
        .is_pending()
    {
        notified
            .recv_timeout(Duration::from_secs(15))
            .expect("native readiness did not wake the actor");
    }
}

fn finish(
    session: &mut Session,
    peer: SessionPeerId,
    operation: OperationId,
) -> Option<SessionDescription> {
    completion(session, peer, operation).result.unwrap()
}
fn completion(
    session: &mut Session,
    peer: SessionPeerId,
    operation: OperationId,
) -> OperationCompletion {
    loop {
        while let Some(event) = session.try_peer_event(peer).unwrap() {
            if let SessionEvent::OperationComplete(done) = event
                && done.operation_id == operation
            {
                return done;
            }
        }
        wait(session);
    }
}

#[test]
fn migrated_actor_negotiates_trackless_receivers_and_full_audio_init() {
    let mut session = Session::builder(SessionConfig::default())
        .pcm_audio()
        .build()
        .unwrap();
    let receiver = session.create_peer(PeerConfiguration::default()).unwrap();
    let sender = session.create_peer(PeerConfiguration::default()).unwrap();
    let mut receive_init = RtpTransceiverInit::default();
    receive_init.set_direction(RtpTransceiverDirectionValue::ReceiveOnly);
    let receiving: Vec<_> = [MediaType::Audio, MediaType::Video]
        .into_iter()
        .map(|kind| {
            session
                .add_transceiver(receiver, kind, &receive_init)
                .unwrap()
        })
        .collect();
    let mut send_init = RtpTransceiverInit::default();
    send_init.set_direction(RtpTransceiverDirectionValue::SendOnly);
    let source = session.create_pcm_source().unwrap();
    let audio = session
        .publish_audio_with_init(sender, source, "pcm-track", &send_init)
        .unwrap();
    drop(receive_init);
    drop(send_init);
    thread::spawn(move || {
        let operation = session.create_offer(receiver).unwrap();
        let offer = finish(&mut session, receiver, operation).unwrap();
        assert!(offer.sdp.contains("m=audio"));
        assert!(offer.sdp.contains("m=video"));
        assert_eq!(offer.sdp.matches("a=recvonly").count(), 2);
        let operation = session
            .set_local_description(receiver, offer.clone())
            .unwrap();
        finish(&mut session, receiver, operation);
        let operation = session.set_remote_description(sender, offer).unwrap();
        finish(&mut session, sender, operation);
        // Native remote-offer association does not reuse AddTransceiver-created
        // senders. Configure the actual newly associated audio/video endpoints,
        // without fabricating a local track on either receiving transceiver.
        let offered: Vec<_> = session
            .transceivers(sender)
            .unwrap()
            .into_iter()
            .filter(|&id| id != audio)
            .collect();
        assert_eq!(offered.len(), 2);
        for transceiver in offered {
            session
                .set_direction(transceiver, RtpTransceiverDirection::SendOnly)
                .unwrap();
        }
        let operation = session.create_answer(sender).unwrap();
        let answer = finish(&mut session, sender, operation).unwrap();
        assert_eq!(
            answer.sdp.matches("a=sendonly").count(),
            2,
            "{}",
            answer.sdp
        );
        let operation = session
            .set_local_description(sender, answer.clone())
            .unwrap();
        finish(&mut session, sender, operation);
        let operation = session.set_remote_description(receiver, answer).unwrap();
        finish(&mut session, receiver, operation);
        for transceiver in receiving {
            assert_eq!(
                session.current_direction_value(transceiver).unwrap(),
                Some(RtpTransceiverDirectionValue::ReceiveOnly)
            );
        }
        session.shutdown().unwrap();
    })
    .join()
    .unwrap();
}

#[test]
fn migrated_actor_transports_mapped_opus_capture_time_and_independent_levels() {
    const CAPTURE: &str = "http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time";
    #[derive(Default)]
    struct Observations {
        connected: [bool; 2],
        gathered: [bool; 2],
        arrivals: Vec<(SessionTransceiverId, SessionReceiverId)>,
        completed:
            std::collections::HashMap<(SessionPeerId, OperationId), Option<SessionDescription>>,
    }
    impl Observations {
        fn drain(&mut self, session: &mut Session, peers: [SessionPeerId; 2]) {
            for (index, peer) in peers.into_iter().enumerate() {
                while let Some(event) = session.try_peer_event(peer).unwrap() {
                    match event {
                        SessionEvent::OperationComplete(done) => {
                            self.completed
                                .insert((peer, done.operation_id), done.result.unwrap());
                        }
                        SessionEvent::Track {
                            transceiver,
                            receiver,
                        } if index == 1 => {
                            self.arrivals.push((transceiver, receiver));
                        }
                        SessionEvent::ConnectionStateChanged(ConnectionState::Connected) => {
                            self.connected[index] = true
                        }
                        SessionEvent::IceGatheringStateChanged(IceGatheringState::Complete) => {
                            self.gathered[index] = true
                        }
                        _ => {}
                    }
                }
            }
        }
        fn finish(
            &mut self,
            session: &mut Session,
            peers: [SessionPeerId; 2],
            peer: SessionPeerId,
            operation: OperationId,
        ) -> Option<SessionDescription> {
            loop {
                self.drain(session, peers);
                if let Some(result) = self.completed.remove(&(peer, operation)) {
                    return result;
                }
                wait(session);
            }
        }
        fn gather(
            &mut self,
            session: &mut Session,
            peers: [SessionPeerId; 2],
            index: usize,
            description: SessionDescription,
        ) -> SessionDescription {
            let operation = session
                .set_local_description(peers[index], description)
                .unwrap();
            self.finish(session, peers, peers[index], operation);
            while !self.gathered[index] {
                self.drain(session, peers);
                if !self.gathered[index] {
                    wait(session);
                }
            }
            let descriptions = session.descriptions(peers[index]).unwrap();
            descriptions
                .current_local
                .or(descriptions.pending_local)
                .unwrap()
        }
    }
    fn capture_extension(session: &mut Session, transceiver: SessionTransceiverId) {
        let mut extensions = session.header_extensions_to_negotiate(transceiver).unwrap();
        extensions
            .iter_mut()
            .find(|e| e.uri() == CAPTURE)
            .expect("provided native capture extension")
            .direction = RtpHeaderExtensionDirection::SendReceive;
        session
            .set_header_extensions_to_negotiate(transceiver, &extensions)
            .unwrap();
    }
    let mut session = Session::builder(SessionConfig::default())
        .encoded_audio()
        .build()
        .unwrap();
    let peers = [
        session.create_peer(PeerConfiguration::default()).unwrap(),
        session.create_peer(PeerConfiguration::default()).unwrap(),
    ];
    let sources = [
        session.create_opus_source(1).unwrap(),
        session.create_opus_source(1).unwrap(),
    ];
    let mut outgoing = Vec::new();
    for (index, source) in sources.into_iter().enumerate() {
        let transceiver = session
            .publish_opus(
                peers[0],
                source,
                &format!("capture-{index}"),
                RtpTransceiverDirection::SendOnly,
            )
            .unwrap();
        capture_extension(&mut session, transceiver);
        outgoing.push(transceiver);
    }
    let (session, receivers) = thread::spawn(move || {
        let mut session = session;
        let mut observed = Observations::default();
        let op = session.create_offer(peers[0]).unwrap();
        let offer = observed.finish(&mut session, peers, peers[0], op).unwrap();
        let offer = observed.gather(&mut session, peers, 0, offer);
        let op = session.set_remote_description(peers[1], offer).unwrap();
        observed.finish(&mut session, peers, peers[1], op);
        assert_eq!(observed.arrivals.len(), 2);
        for (transceiver, _) in &observed.arrivals {
            capture_extension(&mut session, *transceiver);
        }
        let op = session.create_answer(peers[1]).unwrap();
        let answer = observed.finish(&mut session, peers, peers[1], op).unwrap();
        let answer = observed.gather(&mut session, peers, 1, answer);
        let op = session.set_remote_description(peers[0], answer).unwrap();
        observed.finish(&mut session, peers, peers[0], op);
        while observed.connected != [true; 2] {
            observed.drain(&mut session, peers);
            if observed.connected != [true; 2] {
                wait(&mut session);
            }
        }
        for (_, receiver) in &observed.arrivals {
            for delay in [Some(0.0), Some(f64::INFINITY), None] {
                session
                    .set_receiver_jitter_buffer_minimum_delay(*receiver, delay)
                    .unwrap();
            }
            assert_eq!(
                session.set_receiver_jitter_buffer_minimum_delay(*receiver, Some(f64::NAN)),
                Err(pulsebeam_webrtc_sys::RtpReceiverOperationError::UnsafeDelayNaN)
            );
            session.attach_encoded_audio(*receiver).unwrap();
        }
        for transceiver in outgoing
            .iter()
            .copied()
            .chain(observed.arrivals.iter().map(|v| v.0))
        {
            assert_eq!(
                session
                    .negotiated_header_extensions(transceiver)
                    .unwrap()
                    .iter()
                    .find(|e| e.uri() == CAPTURE)
                    .unwrap()
                    .direction,
                RtpHeaderExtensionDirection::SendReceive
            );
        }
        (
            session,
            observed.arrivals.iter().map(|v| v.1).collect::<Vec<_>>(),
        )
    })
    .join()
    .unwrap();
    let (session, frames) = thread::spawn(move || {
        let mut session = session;
        let mut packet = OpusInputFrame {
            data: vec![0xf8, 0xff, 0xfe],
            rtp_timestamp: 0,
            samples_per_channel: 960,
        };
        // Connected is not proof of first-packet delivery. Prime both native
        // carrier/send paths at audio cadence and require an actual received
        // warmup frame per receiver before the two independently marked probes.
        let warmup_level = OpusAudioLevel::new(0, true).unwrap();
        let mut warmed = [false; 2];
        let warmup_deadline = Instant::now() + Duration::from_secs(15);
        while warmed != [true; 2] {
            let warmup_time =
                session.opus_capture_time_now(sources[0]).unwrap() - Duration::from_secs(1);
            for source in sources {
                session
                    .push_opus_at_with_audio_level(source, &packet, warmup_time, warmup_level)
                    .unwrap();
            }
            packet.rtp_timestamp = packet.rtp_timestamp.wrapping_add(960);
            for (index, receiver) in receivers.iter().enumerate() {
                while let Some(frame) = session.try_audio_frame(*receiver).unwrap() {
                    assert_eq!(frame.data, packet.data);
                    assert_eq!(frame.audio_level_dbov, Some(warmup_level.level_dbov()));
                    assert_eq!(frame.voice_activity, Some(warmup_level.voice_activity()));
                    warmed[index] = true;
                }
            }
            assert!(
                Instant::now() < warmup_deadline,
                "Opus warmup receivers={warmed:?}"
            );
            if warmed != [true; 2] {
                #[allow(
                    clippy::disallowed_methods,
                    reason = "the native warmup fixture sends one Opus frame per audio interval"
                )]
                thread::sleep(Duration::from_millis(20));
            }
        }
        let capture_now = session.opus_capture_time_now(sources[0]).unwrap();
        let wall_ntp_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros() as i64
            + 2_208_988_800_000_000;
        assert!(
            session
                .push_opus_at(sources[0], &packet, capture_now + Duration::from_secs(60))
                .is_err()
        );
        let levels = [
            OpusAudioLevel::new(27, true).unwrap(),
            OpusAudioLevel::new(83, false).unwrap(),
        ];
        let offsets = [Duration::from_millis(400), Duration::from_millis(200)];
        for index in 0..2 {
            session
                .push_opus_at_with_audio_level(
                    sources[index],
                    &packet,
                    capture_now - offsets[index],
                    levels[index],
                )
                .unwrap();
        }
        let mut frames = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        // Actor readiness coalesces peer activity, not encoded sink arrivals.
        let received = poll_native_until(deadline, || {
            for receiver in &receivers {
                while let Some(frame) = session.try_audio_frame(*receiver).unwrap() {
                    if frame.audio_level_dbov == Some(warmup_level.level_dbov()) {
                        assert_eq!(frame.data, packet.data);
                        assert_eq!(frame.voice_activity, Some(warmup_level.voice_activity()));
                        continue;
                    }
                    frames.push(frame);
                }
            }
            (frames.len() >= 2).then_some(())
        });
        assert!(
            received.is_some(),
            "received only {} of two mapped Opus frames",
            frames.len()
        );
        assert_eq!(frames.len(), 2);
        assert_ne!(frames[0].ssrc, frames[1].ssrc);
        for frame in &frames {
            assert_eq!(frame.data, packet.data);
            let index = levels
                .iter()
                .position(|v| Some(v.level_dbov()) == frame.audio_level_dbov)
                .unwrap();
            assert_eq!(frame.voice_activity, Some(levels[index].voice_activity()));
            let capture = frame
                .capture_time_us
                .expect("actual negotiated received capture metadata");
            let expected = wall_ntp_us - offsets[index].as_micros() as i64;
            assert!(
                (capture - expected).abs() < 5_000,
                "capture={capture}, expected={expected}"
            );
        }
        // Retire actor ownership and preserve already-returned owned output.
        for source in sources {
            session.close_source(source).unwrap();
        }
        assert!(session.opus_capture_time_now(sources[0]).is_err());
        (session, frames)
    })
    .join()
    .unwrap();
    thread::spawn(move || {
        let mut session = session;
        session.shutdown().unwrap();
        drop(session);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].data, vec![0xf8, 0xff, 0xfe]);
        let _world = ControlledWorld::acquire(742, Duration::from_secs(1)).unwrap();
    })
    .join()
    .unwrap();
}

#[test]
fn session_owns_live_media_graph_across_caller_migration_and_final_drop() {
    fn assert_send<T: Send>() {}
    assert_send::<Session>();
    fn assert_send_future(_: impl std::future::Future + Send) {}
    assert_send_future(async {
        let mut session = Session::new(SessionConfig::default()).unwrap();
        session.ready().await;
        session.shutdown().unwrap();
    });

    let h264 = VideoCodecFormat::new("H264")
        .with_parameter("level-asymmetry-allowed", "1")
        .with_parameter("packetization-mode", "1")
        .with_parameter("profile-level-id", "42e01f");
    let mut session = Session::builder(SessionConfig {
        video_format: Some(h264),
    })
    .encoded_audio()
    .build()
    .unwrap();
    let peer = session.create_peer(PeerConfiguration::default()).unwrap();
    let channel = session
        .create_channel(peer, "migrating", DataChannelConfiguration::default())
        .unwrap();
    let opus = session.create_opus_source(1).unwrap();
    session
        .publish_opus(peer, opus, "voice", RtpTransceiverDirection::SendOnly)
        .unwrap();
    let video = session.create_video_source().unwrap();
    let transceiver = session
        .publish_video(
            peer,
            video,
            "camera",
            RtpTransceiverDirection::SendOnly,
            &[],
        )
        .unwrap();
    let sender = session.sender(transceiver).unwrap();
    assert!(ControlledWorld::acquire(9, Duration::from_secs(1)).is_err());

    let capabilities = session
        .get_rtp_sender_capabilities(pulsebeam_webrtc_sys::MediaType::Audio)
        .unwrap();
    assert!(!capabilities.is_empty());
    let (session, offer) = thread::spawn(move || {
        let after = session
            .get_rtp_sender_capabilities(pulsebeam_webrtc_sys::MediaType::Audio)
            .unwrap();
        assert_eq!(after.len(), capabilities.len());
        for (before, after) in capabilities.iter().zip(after) {
            assert_eq!(before.name_bytes(), after.name_bytes());
            assert_eq!(
                before.preferred_payload_type(),
                after.preferred_payload_type()
            );
        }
        assert!(
            !session
                .get_rtp_receiver_capabilities(pulsebeam_webrtc_sys::MediaType::Audio)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            session
                .get_sender_parameters(sender)
                .unwrap()
                .encodings()
                .len(),
            1
        );
        let offer_id = session.create_offer(peer).unwrap();
        let offer = finish(&mut session, peer, offer_id).unwrap();
        assert!(offer.sdp.contains("H264/90000"));
        assert!(offer.sdp.contains("opus/48000"));
        (session, offer)
    })
    .join()
    .unwrap();

    let session = thread::spawn(move || {
        let mut session = session;
        let set_id = session.set_local_description(peer, offer).unwrap();
        finish(&mut session, peer, set_id);
        assert!(session.descriptions(peer).unwrap().pending_local.is_some());
        session.replace_video_source(sender, None, "").unwrap();
        session
            .replace_video_source(sender, Some(video), "replacement")
            .unwrap();
        session
            .push_video(
                video,
                EncodedVideoAccessUnit {
                    data: vec![
                        0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 0x88,
                    ],
                    width: 16,
                    height: 16,
                    timestamp_us: 1_000_000,
                    key_frame: true,
                    qp: None,
                    metadata: EncodedVideoMetadata {
                        codec: EncodedVideoCodec::H264 {
                            base_layer_sync: false,
                        },
                        simulcast_index: None,
                        spatial_index: None,
                        temporal_index: None,
                        end_of_picture: true,
                    },
                },
            )
            .unwrap();
        assert_eq!(
            session
                .send(
                    channel,
                    DataChannelMessage {
                        kind: DataChannelMessageKind::Binary,
                        bytes: vec![1, 2, 3],
                    }
                )
                .unwrap(),
            DataChannelSendResult::NotOpen
        );
        session
    })
    .join()
    .unwrap();

    thread::spawn(move || {
        let mut session = session;
        session.close_channel(channel).unwrap();
        session.close_peer(peer).unwrap();
        session.close_peer(peer).unwrap();
        session.shutdown().unwrap();
        session.shutdown().unwrap();
        drop(session);
        let world = ControlledWorld::acquire(10, Duration::from_secs(1)).unwrap();
        assert_eq!(world.pump(0).dispatched, 0);
        drop(world);
    })
    .join()
    .unwrap();
}

#[test]
fn temporal_actor_keeps_native_extension_control_owned_across_migration() {
    const DD: &str =
        "https://aomediacodec.github.io/av1-rtp-spec/#dependency-descriptor-rtp-header-extension";
    const VLA: &str = "http://www.webrtc.org/experiments/rtp-hdrext/video-layers-allocation00";
    use pulsebeam_webrtc_sys::RtpHeaderExtensionDirection;
    assert!(
        Session::builder(SessionConfig::default())
            .l1t3_input([64, 128, 255])
            .build()
            .is_err()
    );
    let h264 = VideoCodecFormat::new("H264")
        .with_parameter("level-asymmetry-allowed", "1")
        .with_parameter("packetization-mode", "1")
        .with_parameter("profile-level-id", "42e01f");
    let mut session = Session::builder(SessionConfig {
        video_format: Some(h264),
    })
    .l1t3_input([64, 128, 255])
    .build()
    .unwrap();
    let peer = session.create_peer(PeerConfiguration::default()).unwrap();
    let source = session.create_video_source().unwrap();
    let transceiver = session
        .publish_video(
            peer,
            source,
            "temporal",
            RtpTransceiverDirection::SendOnly,
            &[],
        )
        .unwrap();
    let sender = session.sender(transceiver).unwrap();
    let defaults = session.header_extensions_to_negotiate(transceiver).unwrap();
    let (mut session, configured) = thread::spawn(move || {
        let mut configured = defaults.clone();
        for uri in [DD, VLA] {
            let extension = configured
                .iter_mut()
                .find(|extension| extension.uri() == uri)
                .unwrap();
            assert_eq!(extension.direction, RtpHeaderExtensionDirection::Stopped);
            extension.direction = RtpHeaderExtensionDirection::SendReceive;
        }
        session
            .set_header_extensions_to_negotiate(transceiver, &configured)
            .unwrap();
        assert_eq!(
            session.header_extensions_to_negotiate(transceiver).unwrap(),
            configured
        );
        assert!(
            session
                .negotiated_header_extensions(transceiver)
                .unwrap()
                .iter()
                .all(|extension| extension.direction == RtpHeaderExtensionDirection::Stopped)
        );
        let mut parameters = session.get_sender_parameters(sender).unwrap();
        let mut encodings = parameters.encodings();
        encodings[0].set_scalability_mode(Some(b"L1T3"));
        parameters.set_encodings(&encodings);
        assert!(session.set_sender_parameters(sender, &parameters).is_err());
        assert_eq!(session.take_video_encoder_error(source).unwrap(), None);
        assert_eq!(session.video_feedback(source).unwrap(), (false, None));
        let operation = session.create_offer(peer).unwrap();
        let offer = finish(&mut session, peer, operation).unwrap();
        assert!(offer.sdp.contains("H264/90000"));
        assert!(offer.sdp.contains(DD));
        assert!(offer.sdp.contains(VLA));
        (session, configured)
    })
    .join()
    .unwrap();
    thread::spawn(move || {
        assert_eq!(
            session.header_extensions_to_negotiate(transceiver).unwrap(),
            configured
        );
        session.close_peer(peer).unwrap();
        assert!(session.header_extensions_to_negotiate(transceiver).is_err());
        session.shutdown().unwrap();
        drop(session);
        // Snapshots are independently owned, not handles into the native graph.
        assert!(configured.iter().any(|extension| extension.uri() == DD));
    })
    .join()
    .unwrap();
}

#[test]
fn migrated_temporal_actor_receives_native_dd_and_wakes_for_rejection() {
    const DD: &str =
        "https://aomediacodec.github.io/av1-rtp-spec/#dependency-descriptor-rtp-header-extension";
    use h264::{DELTAS, KEY};
    fn outcome(
        session: &mut Session,
        peers: [SessionPeerId; 2],
        source: SessionSourceId,
        receiver: SessionReceiverId,
    ) -> Result<EncodedReceivedVideoFrame, CodecError> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            for peer in peers {
                while session.try_peer_event(peer).unwrap().is_some() {}
            }
            if let Some(error) = session.take_video_encoder_error(source).unwrap() {
                return Err(error);
            }
            if let Some(frame) = session.try_video_frame(receiver).unwrap() {
                return Ok(frame);
            }
            assert!(
                Instant::now() < deadline,
                "temporal media or rejection did not arrive"
            );
            wait(session);
        }
    }

    for (simulcast, selected, negotiate_dd, initial) in [
        (false, false, true, false),
        (false, true, true, false),
        (true, false, true, false),
        (true, true, true, false),
        (false, true, false, true),
        (true, true, false, true),
    ] {
        let format = VideoCodecFormat::new("H264")
            .with_parameter("level-asymmetry-allowed", "1")
            .with_parameter("packetization-mode", "1")
            .with_parameter("profile-level-id", "42e01f");
        let builder = Session::builder(SessionConfig {
            video_format: Some(format),
        })
        .l1t3_input([64, 128, 255]);
        let mut session = if simulcast {
            builder.h264_profiles([64, 128, 255])
        } else {
            builder
        }
        .build()
        .unwrap();
        let peers = [
            session.create_peer(PeerConfiguration::default()).unwrap(),
            session.create_peer(PeerConfiguration::default()).unwrap(),
        ];
        if !simulcast {
            assert_eq!(
                session
                    .create_h264_source_with_profile(H264SourceProfile::SimulcastL1T3)
                    .unwrap_err()
                    .kind,
                PeerErrorKind::UnsupportedParameter
            );
        }
        let source = if simulcast {
            session
                .create_h264_source_with_profile(H264SourceProfile::SimulcastL1T3)
                .unwrap()
        } else {
            session.create_video_source().unwrap()
        };
        let rids: Vec<String> = if simulcast {
            vec!["q".into(), "h".into(), "f".into()]
        } else {
            vec![]
        };
        let outgoing = if initial {
            let mut init = RtpTransceiverInit::default();
            init.set_direction(RtpTransceiverDirectionValue::SendOnly);
            let encodings: Vec<_> = (0..if simulcast { 3 } else { 1 })
                .map(|index| {
                    let mut encoding = RtpEncodingParameters::default();
                    if simulcast {
                        encoding.set_rid(rids[index].as_bytes());
                    }
                    encoding.set_scalability_mode(Some(b"L1T3"));
                    encoding.set_num_temporal_layers(Some(3));
                    encoding
                })
                .collect();
            init.set_send_encodings(&encodings);
            session
                .publish_video_with_init(peers[0], source, "temporal", &init)
                .unwrap()
        } else {
            session
                .publish_video(
                    peers[0],
                    source,
                    "temporal",
                    RtpTransceiverDirection::SendOnly,
                    &rids,
                )
                .unwrap()
        };
        let sender = session.sender(outgoing).unwrap();
        let mut layered = session.get_sender_parameters(sender).unwrap();
        let mut encodings = layered.encodings();
        for encoding in &mut encodings {
            encoding.set_scalability_mode(Some(b"L1T3"));
        }
        layered.set_encodings(&encodings);
        assert_eq!(
            session
                .set_sender_parameters(sender, &layered)
                .unwrap_err()
                .kind,
            PeerErrorKind::UnsupportedParameter
        );
        if simulcast {
            let mut wrong_count = session.get_sender_parameters(sender).unwrap();
            let mut encodings = wrong_count.encodings();
            encodings.pop();
            wrong_count.set_encodings(&encodings);
            assert_eq!(
                session
                    .set_sender_parameters(sender, &wrong_count)
                    .unwrap_err()
                    .kind,
                PeerErrorKind::UnsupportedParameter
            );
            let mut wrong_mode = session.get_sender_parameters(sender).unwrap();
            let mut encodings = wrong_mode.encodings();
            encodings[0].set_scalability_mode(Some(b"L1T1"));
            wrong_mode.set_encodings(&encodings);
            assert_eq!(
                session
                    .set_sender_parameters(sender, &wrong_mode)
                    .unwrap_err()
                    .kind,
                PeerErrorKind::UnsupportedParameter
            );
            let mut wrong_layers = session.get_sender_parameters(sender).unwrap();
            let mut encodings = wrong_layers.encodings();
            encodings[1].set_num_temporal_layers(Some(2));
            wrong_layers.set_encodings(&encodings);
            assert_eq!(
                session
                    .set_sender_parameters(sender, &wrong_layers)
                    .unwrap_err()
                    .kind,
                PeerErrorKind::UnsupportedParameter
            );
            session
                .set_peer_bitrate(peers[0], Some(3_000_000), Some(3_000_000), Some(4_000_000))
                .unwrap();
        }
        {
            let mut extensions = session.header_extensions_to_negotiate(outgoing).unwrap();
            extensions
                .iter_mut()
                .find(|extension| extension.uri() == DD)
                .unwrap()
                .direction = if negotiate_dd {
                RtpHeaderExtensionDirection::SendReceive
            } else {
                RtpHeaderExtensionDirection::Stopped
            };
            session
                .set_header_extensions_to_negotiate(outgoing, &extensions)
                .unwrap();
        }
        assert!(
            session
                .transceiver_applied_local_cname(outgoing)
                .unwrap()
                .is_none()
        );
        let session = thread::spawn(move || {
            let offer = if initial {
                let operation = session.set_local_description_auto(peers[0]).unwrap();
                gather_local(&mut session, peers[0], operation)
            } else {
                let operation = session.create_offer(peers[0]).unwrap();
                let offer = finish(&mut session, peers[0], operation).unwrap();
                set_local_and_gather(&mut session, peers[0], offer)
            };
            let operation = session.set_remote_description(peers[1], offer).unwrap();
            let mut completed = false;
            let mut arrival = None;
            while !completed || arrival.is_none() {
                while let Some(event) = session.try_peer_event(peers[1]).unwrap() {
                    match event {
                        SessionEvent::OperationComplete(done) if done.operation_id == operation => {
                            done.result.unwrap();
                            completed = true;
                        }
                        SessionEvent::Track {
                            transceiver,
                            receiver,
                        } => {
                            arrival = Some((transceiver, receiver));
                        }
                        _ => {}
                    }
                }
                if !completed || arrival.is_none() {
                    wait(&mut session);
                }
            }
            let (incoming, receiver) = arrival.unwrap();
            // Native JSEP creates the offered receiver instead of reusing a
            // locally addTransceiver-created resource. Configure the actual
            // owned arrival after the offer, before creating the answer.
            let mut extensions = session.header_extensions_to_negotiate(incoming).unwrap();
            extensions
                .iter_mut()
                .find(|extension| extension.uri() == DD)
                .unwrap()
                .direction = if negotiate_dd {
                RtpHeaderExtensionDirection::SendReceive
            } else {
                RtpHeaderExtensionDirection::Stopped
            };
            session
                .set_header_extensions_to_negotiate(incoming, &extensions)
                .unwrap();
            let operation = session.create_answer(peers[1]).unwrap();
            let answer = finish(&mut session, peers[1], operation).unwrap();
            let mut answer = set_local_and_gather(&mut session, peers[1], answer);
            if simulcast {
                // Same sender-only SFU acceptance fixture as controlled_media.
                // The stock receiver still observes only one native rung.
                answer.sdp.push_str(
                    "a=rid:q recv\r\na=rid:h recv\r\na=rid:f recv\r\na=simulcast:recv q;h;f\r\n",
                );
            }
            let operation = session.set_remote_description(peers[0], answer).unwrap();
            finish(&mut session, peers[0], operation);
            if initial {
                let cname = session
                    .transceiver_applied_local_cname(outgoing)
                    .unwrap()
                    .unwrap();
                assert!(!cname.is_empty());
                let parameters = session
                    .get_sender_parameters(sender)
                    .unwrap()
                    .rtcp()
                    .cname_bytes();
                assert!(parameters.is_empty() || parameters == cname);
            }
            for transceiver in [outgoing, incoming] {
                let extensions = session.negotiated_header_extensions(transceiver).unwrap();
                let dd = extensions.iter().find(|extension| extension.uri() == DD);
                if negotiate_dd {
                    assert_eq!(
                        dd.unwrap().direction,
                        RtpHeaderExtensionDirection::SendReceive
                    );
                } else {
                    assert!(dd.is_none_or(
                        |extension| extension.direction == RtpHeaderExtensionDirection::Stopped
                    ));
                }
            }
            if selected && negotiate_dd {
                let sender = session.sender(outgoing).unwrap();
                let mut parameters = session.get_sender_parameters(sender).unwrap();
                let mut encodings = parameters.encodings();
                for encoding in &mut encodings {
                    encoding.set_scalability_mode(Some(b"L1T3"));
                }
                parameters.set_encodings(&encodings);
                session.set_sender_parameters(sender, &parameters).unwrap();
            }
            assert_eq!(session.receiver(incoming).unwrap(), receiver);
            session.attach_encoded_video(receiver).unwrap();
            assert!(session.dropped_raw_video_frames(receiver).is_err());
            assert_eq!(session.dropped_encoded_video_frames(receiver).unwrap(), 0);
            (session, receiver)
        })
        .join()
        .unwrap();
        let (session, receiver) = session;
        let (session, owned) = thread::spawn(move || {
            let mut session = session;
            let mut unit = EncodedVideoAccessUnit {
                data: KEY.to_vec(),
                width: 16,
                height: 16,
                timestamp_us: i64::try_from(SystemClock.now().as_micros()).unwrap(),
                key_frame: true,
                qp: None,
                metadata: EncodedVideoMetadata {
                    codec: EncodedVideoCodec::H264 {
                        base_layer_sync: false,
                    },
                    simulcast_index: None,
                    spatial_index: None,
                    temporal_index: Some(0),
                    end_of_picture: true,
                },
            };
            let mut invalid = unit.clone();
            invalid.metadata.temporal_index = Some(3);
            if !simulcast {
                assert!(session.push_video(source, invalid).is_err());
            }
            if simulcast {
                // Actual distinct spatial keyframes, all at T0. This exercises
                // native 3xT3 configuration and base DD, not enhancement media.
                let batch = [
                    (
                        320,
                        180,
                        include_bytes!("../../pulsebeam-testdata/src/quality_s0_180p.h264")
                            .as_slice(),
                    ),
                    (
                        640,
                        360,
                        include_bytes!("../../pulsebeam-testdata/src/quality_s0_360p.h264")
                            .as_slice(),
                    ),
                    (
                        1280,
                        720,
                        include_bytes!("../../pulsebeam-testdata/src/quality_s0_720p.h264")
                            .as_slice(),
                    ),
                ]
                .map(|(width, height, bytes)| {
                    // These corpus streams delimit every access unit with AUD.
                    let second_aud = bytes
                        .windows(4)
                        .enumerate()
                        .filter(|(_, nal)| *nal == [0, 0, 1, 9])
                        .nth(1)
                        .unwrap()
                        .0;
                    let end = second_aud - usize::from(bytes[second_aud - 1] == 0);
                    EncodedVideoAccessUnit {
                        data: bytes[..end].to_vec(),
                        width,
                        height,
                        ..unit.clone()
                    }
                });
                let mut batch = batch;
                for (index, frame) in batch.iter_mut().enumerate() {
                    frame.metadata.simulcast_index = Some(index.try_into().unwrap());
                }
                assert!(session.push_video(source, unit.clone()).is_err());
                for malformed in 0..5 {
                    let mut invalid = batch.clone();
                    match malformed {
                        0 => invalid[1].metadata.temporal_index = None,
                        1 => invalid[1].metadata.temporal_index = Some(2),
                        2 => invalid[1].metadata.simulcast_index = Some(0),
                        3 => invalid[1].timestamp_us += 1,
                        _ => invalid[1].width = invalid[0].width,
                    }
                    assert_eq!(
                        session
                            .push_video_simulcast(source, invalid)
                            .unwrap_err()
                            .kind,
                        PeerErrorKind::InvalidParameter
                    );
                }
                if !negotiate_dd {
                    assert_eq!(
                        session
                            .push_video_simulcast(source, batch)
                            .unwrap_err()
                            .kind,
                        PeerErrorKind::InvalidParameter
                    );
                    return (session, None);
                }
                session.push_video_simulcast(source, batch).unwrap();
            } else {
                if !negotiate_dd {
                    assert_eq!(
                        session.push_video(source, unit).unwrap_err().kind,
                        PeerErrorKind::InvalidParameter
                    );
                    return (session, None);
                }
                session.push_video(source, unit.clone()).unwrap();
            }
            if simulcast && selected {
                // Sender publication only: the unmodified stock receiver does
                // not negotiate simultaneous receipt of these three RIDs.
                let deadline = Instant::now() + Duration::from_secs(15);
                let mut observed = HashSet::new();
                while observed.len() < 3 {
                    let operation = session.request_stats(peers[0]).unwrap();
                    let mut complete = false;
                    while !complete {
                        while let Some(event) = session.try_peer_event(peers[0]).unwrap() {
                            if let SessionEvent::Stats(snapshot) = event
                                && snapshot.operation_id == operation
                            {
                                complete = true;
                                for record in snapshot.records() {
                                    if let PeerStatsRecord::OutboundRtp(stats) = record
                                        && stats.packets_sent.unwrap_or(0) > 0
                                        && stats.frames_encoded.unwrap_or(0) > 0
                                    {
                                        observed.insert(stats.rid.unwrap());
                                    }
                                }
                            }
                        }
                        assert!(
                            Instant::now() < deadline,
                            "native three-RID publication missing: {observed:?}"
                        );
                        if !complete {
                            wait(&mut session);
                        }
                    }
                }
                assert_eq!(
                    observed,
                    HashSet::from([b"q".to_vec(), b"h".to_vec(), b"f".to_vec()])
                );
                let rates = session.video_feedback(source).unwrap().1.unwrap();
                for row in &rates.layer_bitrates_bps[..3] {
                    assert!(row[2].is_some());
                }
                return (session, None);
            }
            let first = outcome(&mut session, peers, source, receiver);
            if !selected {
                assert_eq!(first.unwrap_err(), CodecError::InvalidConfiguration);
                assert!(session.try_video_frame(receiver).unwrap().is_none());
                return (session, None);
            }
            let first = first.unwrap();
            assert_eq!(first.data, KEY);
            assert!(first.key_frame);
            assert_eq!(first.temporal_index, Some(0));
            assert!(first.dependencies.is_empty());
            let mut base_id = first.frame_id.unwrap();
            assert_eq!(
                first.decode_target_indications,
                vec![DecodeTargetIndication::Switch; 4]
            );
            let rates = session.video_feedback(source).unwrap().1.unwrap();
            assert_eq!(
                rates
                    .layer_bitrates_bps
                    .iter()
                    .flatten()
                    .flatten()
                    .copied()
                    .map(u64::from)
                    .sum::<u64>(),
                u64::from(rates.bitrate_bps)
            );
            assert!(rates.layer_bitrates_bps[0][0].is_some());
            assert!(rates.layer_bitrates_bps[0][1].is_some());
            assert!(rates.layer_bitrates_bps[0][2].is_some());
            assert!(rates.layer_bitrates_bps[0][3].is_none());
            assert!(
                rates.layer_bitrates_bps[1..]
                    .iter()
                    .flatten()
                    .all(Option::is_none)
            );
            let mut last_id = base_id;
            let mut retained = None;
            let mut delta_index = 0;
            for temporal in [2, 1, 2, 0] {
                let mut delivered = None;
                for _ in 0..4 {
                    unit.timestamp_us += 33_333;
                    unit.data = DELTAS[delta_index].to_vec();
                    unit.key_frame = false;
                    unit.metadata.temporal_index = Some(temporal);
                    unit.metadata.codec = EncodedVideoCodec::H264 {
                        base_layer_sync: temporal != 0,
                    };
                    session.push_video(source, unit.clone()).unwrap();
                    match outcome(&mut session, peers, source, receiver) {
                        Ok(frame) => {
                            delivered = Some(frame);
                            break;
                        }
                        Err(error) => {
                            assert_eq!(error, CodecError::InvalidFrame);
                            assert!(session.video_feedback(source).unwrap().0);
                            let mut key = unit.clone();
                            key.timestamp_us += 33_333;
                            key.data = KEY.to_vec();
                            key.key_frame = true;
                            key.metadata.temporal_index = Some(0);
                            key.metadata.codec = EncodedVideoCodec::H264 {
                                base_layer_sync: false,
                            };
                            session.push_video(source, key.clone()).unwrap();
                            let frame = outcome(&mut session, peers, source, receiver).unwrap();
                            assert_eq!(frame.data, KEY);
                            base_id = frame.frame_id.unwrap();
                            assert!(base_id > last_id);
                            last_id = base_id;
                            session.video_feedback(source).unwrap();
                            unit.timestamp_us = key.timestamp_us;
                            delta_index = 0;
                        }
                    }
                }
                let received = delivered.expect("delta after honoring native keyframe feedback");
                assert_eq!(received.data, unit.data);
                assert!(!received.key_frame);
                assert_eq!(received.ssrc, first.ssrc);
                assert_eq!(received.payload_type, first.payload_type);
                assert_eq!(received.spatial_index, Some(0));
                assert_eq!(received.temporal_index, Some(i32::from(temporal)));
                let id = received.frame_id.expect("delta native DD frame id");
                assert!(id > last_id);
                last_id = id;
                assert_eq!(received.dependencies, vec![base_id]);
                assert_eq!(received.decode_target_indications.len(), 4);
                for (target, indication) in received.decode_target_indications.iter().enumerate() {
                    assert_eq!(
                        *indication,
                        if target < usize::from(temporal) {
                            DecodeTargetIndication::NotPresent
                        } else {
                            DecodeTargetIndication::Switch
                        }
                    );
                }
                delta_index += 1;
                retained = Some(received);
            }
            assert_eq!(session.dropped_frames(receiver).unwrap(), 0);
            (session, retained)
        })
        .join()
        .unwrap();
        thread::spawn(move || {
            let mut session = session;
            session.shutdown().unwrap();
            drop(session);
            if let Some(frame) = owned {
                assert!(DELTAS.iter().any(|delta| frame.data == *delta));
            }
            let world = ControlledWorld::acquire(741, Duration::from_secs(1)).unwrap();
            assert_eq!(world.pump(0).dispatched, 0);
            drop(world);
        })
        .join()
        .unwrap();
    }
}

fn set_local_and_gather(
    session: &mut Session,
    peer: SessionPeerId,
    description: SessionDescription,
) -> SessionDescription {
    let operation = session.set_local_description(peer, description).unwrap();
    gather_local(session, peer, operation)
}

fn gather_local(
    session: &mut Session,
    peer: SessionPeerId,
    operation: OperationId,
) -> SessionDescription {
    let mut complete = false;
    let mut gathered = false;
    while !complete || !gathered {
        while let Some(event) = session.try_peer_event(peer).unwrap() {
            match event {
                SessionEvent::OperationComplete(done) if done.operation_id == operation => {
                    done.result.unwrap();
                    complete = true;
                }
                SessionEvent::IceGatheringStateChanged(IceGatheringState::Complete) => {
                    gathered = true;
                }
                _ => {}
            }
        }
        if !complete || !gathered {
            wait(session);
        }
    }
    let descriptions = session.descriptions(peer).unwrap();
    descriptions
        .current_local
        .or(descriptions.pending_local)
        .unwrap()
}

#[test]
fn rollback_restores_stable_descriptions_and_rejects_nonempty_sdp() {
    let mut session = Session::new(Default::default()).unwrap();
    let peer = session.create_peer(Default::default()).unwrap();
    assert_eq!(session.descriptions(peer).unwrap(), Default::default());
    let offer_id = session.create_offer(peer).unwrap();
    let offer = finish(&mut session, peer, offer_id).unwrap();
    let local_id = session.set_local_description(peer, offer).unwrap();
    finish(&mut session, peer, local_id);
    assert!(session.descriptions(peer).unwrap().pending_local.is_some());
    let rollback = session
        .set_local_description(
            peer,
            SessionDescription {
                kind: SessionDescriptionType::Rollback,
                sdp: String::new(),
            },
        )
        .unwrap();
    finish(&mut session, peer, rollback);
    assert_eq!(session.descriptions(peer).unwrap(), Default::default());
    let invalid = session
        .set_local_description(
            peer,
            SessionDescription {
                kind: SessionDescriptionType::Rollback,
                sdp: "unexpected SDP".into(),
            },
        )
        .unwrap();
    let error = completion(&mut session, peer, invalid).result.unwrap_err();
    assert_eq!(error.kind, PeerErrorKind::Syntax);
    session.close_peer(peer).unwrap();
    assert_eq!(
        session.descriptions(peer).unwrap_err().kind,
        PeerErrorKind::Closed
    );
}

#[test]
fn ice_server_policy_and_restart_offer_are_explicit() {
    let mut session = Session::new(Default::default()).unwrap();
    for urls in [
        vec![],
        vec!["http://invalid.example".into()],
        vec!["turn:".into()],
    ] {
        let error = session
            .create_peer(PeerConfiguration {
                ice_servers: vec![IceServer {
                    urls,
                    username: "user".into(),
                    password: "secret".into(),
                }],
                ..Default::default()
            })
            .expect_err("invalid URL should fail");
        assert_eq!(error.kind, PeerErrorKind::Syntax);
    }
    let error = session
        .create_peer(PeerConfiguration {
            ice_servers: vec![IceServer {
                urls: vec!["turn:relay.example.test:3478?transport=udp".into()],
                username: String::new(),
                password: String::new(),
            }],
            ..Default::default()
        })
        .expect_err("TURN requires credentials");
    assert_eq!(error.kind, PeerErrorKind::InvalidParameter);
    for invalid_ca in ["", "not a PEM certificate"] {
        let error = session
            .create_peer(PeerConfiguration {
                turn_tls_ca_pem: Some(invalid_ca.into()),
                ..Default::default()
            })
            .expect_err("invalid TURN CA should fail");
        assert_eq!(error.kind, PeerErrorKind::InvalidParameter);
    }

    let config = PeerConfiguration {
        ice_servers: vec![
            IceServer {
                urls: vec!["stun:stun.example.test:3478".into()],
                username: String::new(),
                password: String::new(),
            },
            IceServer {
                urls: vec![
                    "turn:relay.example.test:3478?transport=udp".into(),
                    "turn:relay.example.test:3478?transport=tcp".into(),
                    "turns:relay.example.test:5349?transport=tcp".into(),
                ],
                username: "user".into(),
                password: "secret".into(),
            },
        ],
        ice_transport_policy: IceTransportPolicy::RelayOnly,
        ..Default::default()
    };
    assert!(!format!("{config:?}").contains("secret"));
    let peer = session.create_peer(config).unwrap();
    let op = session.create_offer(peer).unwrap();
    let first = finish(&mut session, peer, op).unwrap();
    let op = session.set_local_description(peer, first).unwrap();
    finish(&mut session, peer, op);
    session.restart_ice(peer).unwrap();
    let op = session.create_offer(peer).unwrap();
    let restart = finish(&mut session, peer, op).unwrap();
    assert!(restart.sdp.contains("a=ice-ufrag:"));
}

#[test]
fn repeated_partial_lifecycles_quiesce_on_drop() {
    for _ in 0..32 {
        let mut session = Session::new(Default::default()).unwrap();
        let peer = session.create_peer(Default::default()).unwrap();
        session.create_offer(peer).unwrap();
        session.close_peer(peer).unwrap();
    }
}

#[test]
fn migrated_actor_preserves_native_signaling_choices() {
    let mut session = Session::new(SessionConfig::default()).unwrap();
    let alice = session.create_peer(PeerConfiguration::default()).unwrap();
    let bob = session.create_peer(PeerConfiguration::default()).unwrap();
    assert_eq!(
        session.peer_signaling_state(alice).unwrap(),
        SignalingState::Stable
    );
    assert_eq!(
        session.peer_connection_state(alice).unwrap(),
        ConnectionState::New
    );
    assert_eq!(
        session.peer_ice_gathering_state(alice).unwrap(),
        IceGatheringState::New
    );
    session
        .create_channel(alice, "auto", DataChannelConfiguration::default())
        .unwrap();
    let operation = session.set_local_description_auto(alice).unwrap();
    let (session, offer) = thread::spawn(move || {
        let mut session = session;
        assert_eq!(finish(&mut session, alice, operation), None);
        let offer = session
            .descriptions(alice)
            .unwrap()
            .local()
            .unwrap()
            .clone();
        assert_eq!(offer.kind, SessionDescriptionType::Offer);
        assert!(offer.sdp.contains("UDP/DTLS/SCTP webrtc-datachannel"));
        assert!(offer.sdp.contains("a=group:BUNDLE"));
        assert_eq!(
            session.peer_signaling_state(alice).unwrap(),
            SignalingState::HaveLocalOffer
        );
        let operation = session.set_remote_description(bob, offer.clone()).unwrap();
        finish(&mut session, bob, operation);
        assert_eq!(
            session.peer_signaling_state(bob).unwrap(),
            SignalingState::HaveRemoteOffer
        );
        let operation = session.set_local_description_auto(bob).unwrap();
        assert_eq!(finish(&mut session, bob, operation), None);
        let answer = session.descriptions(bob).unwrap().local().unwrap().clone();
        assert_eq!(answer.kind, SessionDescriptionType::Answer);
        let operation = session.set_remote_description(alice, answer).unwrap();
        finish(&mut session, alice, operation);
        let stable = session.descriptions(alice).unwrap();
        assert!(stable.pending_local.is_none());
        assert_eq!(stable.local(), stable.current_local.as_ref());
        (session, offer)
    })
    .join()
    .unwrap();
    thread::spawn(move || {
        let mut session = session;
        assert!(
            !session
                .should_fire_negotiation_needed(alice, u32::MAX)
                .unwrap()
        );
        session.restart_ice(alice).unwrap();
        let operation = session.create_offer(alice).unwrap();
        let restart = finish(&mut session, alice, operation).unwrap();
        let ufrag = |sdp: &str| {
            sdp.lines()
                .find_map(|line| line.strip_prefix("a=ice-ufrag:"))
                .unwrap()
                .to_owned()
        };
        assert_ne!(ufrag(&offer.sdp), ufrag(&restart.sdp));
        session.shutdown().unwrap();
        assert_eq!(
            session.peer_signaling_state(alice).unwrap(),
            SignalingState::Closed
        );
        assert_eq!(
            session.peer_connection_state(alice).unwrap(),
            ConnectionState::Closed
        );
        assert_eq!(
            session.restart_ice(alice).unwrap_err().kind,
            PeerErrorKind::Closed
        );
        assert_eq!(
            session.set_local_description_auto(alice).unwrap_err().kind,
            PeerErrorKind::Closed
        );
    })
    .join()
    .unwrap();
}

#[test]
fn migrated_actor_is_woken_for_real_reliable_channel_delivery() {
    let mut session = Session::new(SessionConfig::default()).unwrap();
    let alice = session.create_peer(PeerConfiguration::default()).unwrap();
    let bob = session.create_peer(PeerConfiguration::default()).unwrap();
    let config = DataChannelConfiguration {
        negotiated: true,
        id: Some(0),
        ..DataChannelConfiguration::default()
    };
    let outgoing = session
        .create_channel(alice, "actor", config.clone())
        .unwrap();
    let incoming = session.create_channel(bob, "actor", config).unwrap();
    let session = thread::spawn(move || {
        let mut session = session;
        let operation = session.create_offer(alice).unwrap();
        let offer = finish(&mut session, alice, operation).unwrap();
        let offer = set_local_and_gather(&mut session, alice, offer);
        let operation = session.set_remote_description(bob, offer).unwrap();
        finish(&mut session, bob, operation);
        let operation = session.create_answer(bob).unwrap();
        let answer = finish(&mut session, bob, operation).unwrap();
        let answer = set_local_and_gather(&mut session, bob, answer);
        let operation = session.set_remote_description(alice, answer).unwrap();
        finish(&mut session, alice, operation);
        session
    })
    .join()
    .unwrap();
    let session = thread::spawn(move || {
        let mut session = session;
        assert!(Session::<ThreadedRuntime>::channel_send_queue_capacity() > 0);
        assert_eq!(session.channel_error(outgoing).unwrap(), None);
        assert_eq!(session.channel_error(incoming).unwrap(), None);
        let mut opened = HashSet::new();
        while opened.len() != 2 {
            for channel in [outgoing, incoming] {
                while let Some(event) = session.try_channel_event(channel).unwrap() {
                    if let DataChannelEvent::StateChanged(DataChannelState::Open) = event {
                        opened.insert(channel);
                    }
                }
            }
            if opened.len() != 2 {
                wait(&mut session);
            }
        }
        assert_eq!(session.channel_label(outgoing).unwrap(), b"actor");
        let config = session.channel_configuration(outgoing).unwrap();
        assert_eq!(config.id, Some(0));
        assert_eq!(
            session.channel_state(outgoing).unwrap(),
            DataChannelState::Open
        );
        assert!(config.reliable);
        assert_eq!(
            session.channel_counters(outgoing).unwrap(),
            DataChannelCounters::default()
        );
        session
            .set_channel_event_observation(outgoing, false)
            .unwrap();
        let mut outstanding = HashSet::new();
        for index in 0..64u32 {
            outstanding.insert(
                session
                    .send_async(outgoing, DataChannelMessage::binary(index.to_be_bytes()))
                    .unwrap(),
            );
        }
        assert_eq!(
            session
                .send_async(outgoing, DataChannelMessage::binary([0]))
                .unwrap_err()
                .kind,
            PeerErrorKind::ResourceExhausted
        );
        let mut received = Vec::new();
        while received.len() < 64 || !outstanding.is_empty() {
            while let Some(event) = session.try_channel_event(outgoing).unwrap() {
                if let DataChannelEvent::SendComplete(done) = event {
                    assert!(outstanding.remove(&done.send_id));
                    assert_eq!(done.result, Ok(()));
                }
            }
            while let Some(event) = session.try_channel_event(incoming).unwrap() {
                if let DataChannelEvent::Message(message) = event {
                    received.push(message.bytes);
                }
            }
            if received.len() < 64 || !outstanding.is_empty() {
                wait(&mut session);
            }
        }
        assert_eq!(
            received,
            (0..64u32)
                .map(|n| n.to_be_bytes().to_vec())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            session.channel_counters(outgoing).unwrap().messages_sent,
            64
        );
        assert_eq!(session.channel_counters(outgoing).unwrap().bytes_sent, 256);
        assert_eq!(
            session
                .channel_counters(incoming)
                .unwrap()
                .messages_received,
            64
        );
        assert_eq!(
            session.channel_counters(incoming).unwrap().bytes_received,
            256
        );
        assert_eq!(session.channel_buffered_amount(outgoing).unwrap(), 0);
        for peer in [alice, bob] {
            assert_eq!(
                session.peer_connection_state(peer).unwrap(),
                ConnectionState::Connected
            );
            assert_eq!(
                session.peer_ice_gathering_state(peer).unwrap(),
                IceGatheringState::Complete
            );
        }
        let limits = Session::<ThreadedRuntime>::channel_receive_queue_limits();
        for index in 0..limits.max_messages + 2 {
            assert_eq!(
                session
                    .send(
                        outgoing,
                        DataChannelMessage::binary((index as u32).to_be_bytes())
                    )
                    .unwrap(),
                DataChannelSendResult::Sent,
            );
        }
        while session
            .channel_counters(incoming)
            .unwrap()
            .messages_received
            < 64 + limits.max_messages as u32 + 2
        {
            wait(&mut session);
        }
        // Migrate with the full inbox and overflow notification still pending.
        session
    })
    .join()
    .unwrap();
    thread::spawn(move || {
        let mut session = session;
        let limits = Session::<ThreadedRuntime>::channel_receive_queue_limits();
        let mut received = Vec::new();
        let mut dropped = (0, 0);
        while let Some(event) = session.try_channel_event(incoming).unwrap() {
            match event {
                DataChannelEvent::Message(message) => received.push(message.bytes),
                DataChannelEvent::MessagesDropped { messages, bytes } => {
                    dropped.0 += messages;
                    dropped.1 += bytes;
                }
                _ => {}
            }
        }
        assert_eq!(
            received,
            (0..limits.max_messages as u32)
                .map(|n| n.to_be_bytes().to_vec())
                .collect::<Vec<_>>()
        );
        assert_eq!(dropped, (2, 8));
        assert_eq!(
            session.channel_state(incoming).unwrap(),
            DataChannelState::Open
        );
        assert_eq!(session.channel_error(incoming).unwrap(), None);
        let deliver = |session: &mut Session, outgoing, incoming, payload: [u8; 2]| {
            let send = session
                .send_async(outgoing, DataChannelMessage::binary(payload))
                .unwrap();
            let mut delivered = false;
            let mut settled = false;
            while !delivered || !settled {
                for channel in [outgoing, incoming] {
                    while let Some(event) = session.try_channel_event(channel).unwrap() {
                        match event {
                            DataChannelEvent::Message(message) => {
                                assert_eq!(channel, incoming);
                                assert_eq!(message.bytes, payload);
                                assert!(!delivered);
                                delivered = true;
                            }
                            DataChannelEvent::SendComplete(completion) => {
                                assert_eq!(completion.send_id, send);
                                assert_eq!(completion.result, Ok(()));
                                assert!(!settled);
                                settled = true;
                            }
                            _ => {}
                        }
                    }
                }
                if !delivered || !settled {
                    wait(session);
                }
            }
        };
        let information = session.sctp_status(alice).unwrap().unwrap();
        let association = information.association;
        assert!(information.connected);
        let capacity = information.max_channels.expect("negotiated SCTP streams");
        assert!(capacity > 1);
        assert_eq!(
            session.sctp_status(bob).unwrap().unwrap().max_channels,
            Some(capacity)
        );
        let payload_config = DataChannelConfiguration {
            negotiated: true,
            id: Some(capacity - 1),
            ordered: false,
            max_retransmits: Some(0),
            ..DataChannelConfiguration::default()
        };
        let mut retired = HashSet::new();
        for lifetime in 0..3u8 {
            let payload_out = session
                .create_channel(alice, "payload", payload_config.clone())
                .unwrap();
            let payload_in = session
                .create_channel(bob, "payload", payload_config.clone())
                .unwrap();
            for channel in [payload_out, payload_in] {
                assert!(!retired.contains(&channel));
                assert_eq!(
                    session.channel_configuration(channel).unwrap().id,
                    payload_config.id
                );
            }
            let mut opened = HashSet::new();
            while opened.len() != 2 {
                for channel in [payload_out, payload_in] {
                    while let Some(event) = session.try_channel_event(channel).unwrap() {
                        if event == DataChannelEvent::StateChanged(DataChannelState::Open) {
                            opened.insert(channel);
                        }
                    }
                }
                if opened.len() != 2 {
                    wait(&mut session);
                }
            }
            deliver(&mut session, payload_out, payload_in, [7, lifetime]);
            let send = session
                .send_async(payload_out, DataChannelMessage::binary([7, lifetime, 0xff]))
                .unwrap();
            session.close_channel(payload_out).unwrap();
            let mut closed = HashSet::new();
            let mut settled = false;
            while closed.len() != 2 || !settled {
                for channel in [payload_out, payload_in] {
                    while let Some(event) = session.try_channel_event(channel).unwrap() {
                        match event {
                            DataChannelEvent::StateChanged(DataChannelState::Closed) => {
                                closed.insert(channel);
                            }
                            DataChannelEvent::SendComplete(completion) => {
                                assert_eq!(channel, payload_out);
                                assert_eq!(completion.send_id, send);
                                assert!(!settled);
                                settled = true;
                            }
                            _ => {}
                        }
                    }
                }
                if closed.len() != 2 || !settled {
                    wait(&mut session);
                }
            }
            let current = session.sctp_status(alice).unwrap().unwrap();
            assert_eq!(current.association, association);
            assert!(current.connected);
            for channel in [payload_out, payload_in] {
                assert_eq!(session.channel_error(channel).unwrap(), None);
                assert!(session.try_channel_event(channel).unwrap().is_none());
                session.release_channel(channel);
                assert!(session.channel_configuration(channel).is_err());
                retired.insert(channel);
            }
            deliver(&mut session, outgoing, incoming, [0, lifetime]);
        }
        for channel in [outgoing, incoming] {
            assert_eq!(
                session.channel_state(channel).unwrap(),
                DataChannelState::Open
            );
        }
        for peer in [alice, bob] {
            assert_eq!(
                session.peer_connection_state(peer).unwrap(),
                ConnectionState::Connected
            );
        }
        session.close_peer(bob).unwrap();
        assert_eq!(
            session.channel_state(incoming).unwrap(),
            DataChannelState::Closed
        );
        assert_eq!(
            session
                .send(incoming, DataChannelMessage::text("closed"))
                .unwrap(),
            DataChannelSendResult::NotOpen
        );
        session.shutdown().unwrap();
    })
    .join()
    .unwrap();
}

#[test]
fn accepted_operations_are_bounded_until_outcomes_are_consumed_and_survive_close() {
    let mut session = Session::new(SessionConfig::default()).unwrap();
    let peer = session.create_peer(PeerConfiguration::default()).unwrap();
    let invalid = || SessionDescription {
        kind: SessionDescriptionType::Offer,
        sdp: "invalid".into(),
    };
    let mut accepted = HashSet::new();
    for _ in 0..64 {
        assert!(accepted.insert(session.set_remote_description(peer, invalid()).unwrap()));
    }
    let full = session.peer_event_observation(peer).unwrap();
    assert_eq!(full.admitted_operations, 64);
    assert_eq!(full.pending_operations, 0);
    for _ in 0..256 {
        assert_eq!(
            session.create_offer(peer).unwrap_err().kind,
            PeerErrorKind::ResourceExhausted
        );
    }
    assert_eq!(
        session.request_stats(peer).unwrap_err().kind,
        PeerErrorKind::ResourceExhausted
    );
    assert_eq!(session.peer_event_observation(peer).unwrap(), full);
    let Some(SessionEvent::OperationComplete(first)) = session.try_peer_event(peer).unwrap() else {
        panic!("missing first terminal result")
    };
    assert!(accepted.remove(&first.operation_id));
    assert_eq!(first.result.unwrap_err().kind, PeerErrorKind::Syntax);
    assert_eq!(
        session
            .peer_event_observation(peer)
            .unwrap()
            .admitted_operations,
        63
    );
    assert!(accepted.insert(session.set_remote_description(peer, invalid()).unwrap()));
    let session = thread::spawn(move || {
        let mut session = session;
        assert_eq!(
            session.descriptions(peer).unwrap(),
            PeerDescriptions::default()
        );
        session.close_peer(peer).unwrap();
        session.close_peer(peer).unwrap();
        assert_eq!(
            session.create_offer(peer).unwrap_err().kind,
            PeerErrorKind::Closed
        );
        assert_eq!(
            session.request_stats(peer).unwrap_err().kind,
            PeerErrorKind::Closed
        );
        assert_eq!(
            session
                .peer_event_observation(peer)
                .unwrap()
                .admitted_operations,
            64
        );
        let mut closed = 0;
        while let Some(event) = session.try_peer_event(peer).unwrap() {
            match event {
                SessionEvent::OperationComplete(done) => {
                    assert!(
                        accepted.remove(&done.operation_id),
                        "duplicate or unaccepted terminal outcome"
                    );
                    let error = done.result.unwrap_err();
                    assert_eq!(error.kind, PeerErrorKind::Syntax);
                    assert!(!error.message.is_empty());
                }
                SessionEvent::Closed => closed += 1,
                event => panic!("unexpected closed-peer event: {event:?}"),
            }
        }
        assert!(accepted.is_empty());
        assert_eq!(closed, 1);
        assert_eq!(
            session
                .peer_event_observation(peer)
                .unwrap()
                .admitted_operations,
            0
        );
        session
    })
    .join()
    .unwrap();
    drop(session);
}

#[test]
fn foreign_ids_cannot_import_local_ownership_and_controlled_acquisition_is_exclusive() {
    let mut first = Session::new(SessionConfig::default()).unwrap();
    let peer = first.create_peer(PeerConfiguration::default()).unwrap();
    let mut second = Session::new(SessionConfig::default()).unwrap();
    assert_eq!(
        second.peer_signaling_state(peer).unwrap_err().kind,
        PeerErrorKind::InvalidParameter
    );
    assert_eq!(
        second.peer_connection_state(peer).unwrap_err().kind,
        PeerErrorKind::InvalidParameter
    );
    assert_eq!(
        second.peer_ice_gathering_state(peer).unwrap_err().kind,
        PeerErrorKind::InvalidParameter
    );
    assert_eq!(
        second.create_offer(peer).unwrap_err().kind,
        PeerErrorKind::InvalidParameter
    );
    drop(second);
    drop(first);
    let world = ControlledWorld::acquire(11, Duration::from_secs(1)).unwrap();
    assert_eq!(
        Session::new(SessionConfig::default()).err().unwrap().kind,
        PeerErrorKind::InvalidState
    );
    drop(world);
}
