use pulsebeam_webrtc_sys::*;
use std::{
    collections::HashMap,
    thread,
    time::{Duration, Instant},
};

#[derive(Default)]
struct Call {
    operations: HashMap<(SessionPeerId, OperationId), Option<SessionDescription>>,
    gathered: [bool; 2],
    connected: [bool; 2],
    audio: Option<SessionReceiverId>,
    audio_arrivals: Vec<SessionReceiverId>,
    all_audio: Vec<(usize, SessionReceiverId, SessionTransceiverId)>,
    video: Option<SessionReceiverId>,
}
impl Call {
    fn drain(&mut self, session: &mut Session, peers: [SessionPeerId; 2]) {
        for (index, peer) in peers.into_iter().enumerate() {
            while let Some(event) = session.try_peer_event(peer).unwrap() {
                match event {
                    SessionEvent::OperationComplete(done) => {
                        self.operations
                            .insert((peer, done.operation_id), done.result.unwrap());
                    }
                    SessionEvent::Track {
                        receiver,
                        transceiver,
                    } => match session.receiver_media_type(receiver).unwrap() {
                        MediaType::Audio => {
                            self.all_audio.push((index, receiver, transceiver));
                            if index == 1 {
                                self.audio = Some(receiver);
                                self.audio_arrivals.push(receiver);
                            }
                        }
                        MediaType::Video if index == 1 => self.video = Some(receiver),
                        MediaType::Video => {}
                        kind => panic!("unexpected track kind: {kind:?}"),
                    },
                    SessionEvent::IceGatheringStateChanged(IceGatheringState::Complete) => {
                        self.gathered[index] = true
                    }
                    SessionEvent::ConnectionStateChanged(ConnectionState::Connected) => {
                        self.connected[index] = true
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
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            self.drain(session, peers);
            if let Some(result) = self.operations.remove(&(peer, operation)) {
                return result;
            }
            assert!(
                Instant::now() < deadline,
                "native operation did not complete"
            );
            thread::yield_now();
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
        let deadline = Instant::now() + Duration::from_secs(15);
        while !self.gathered[index] {
            self.drain(session, peers);
            assert!(Instant::now() < deadline, "ICE gathering did not complete");
            thread::yield_now();
        }
        let descriptions = session.descriptions(peers[index]).unwrap();
        descriptions
            .current_local
            .or(descriptions.pending_local)
            .unwrap()
    }
    fn negotiate(&mut self, session: &mut Session, peers: [SessionPeerId; 2]) {
        self.offer(session, peers);
        self.answer(session, peers, false);
    }
    fn offer(&mut self, session: &mut Session, peers: [SessionPeerId; 2]) {
        let operation = session.create_offer(peers[0]).unwrap();
        let offer = self.finish(session, peers, peers[0], operation).unwrap();
        let offer = self.gather(session, peers, 0, offer);
        let operation = session.set_remote_description(peers[1], offer).unwrap();
        self.finish(session, peers, peers[1], operation);
    }
    fn answer(&mut self, session: &mut Session, peers: [SessionPeerId; 2], stereo: bool) {
        let operation = session.create_answer(peers[1]).unwrap();
        let mut answer = self.finish(session, peers, peers[1], operation).unwrap();
        if stereo {
            // Bundled audio m-lines sharing one PT must share its fmtp.
            answer.sdp = answer
                .sdp
                .replace("useinbandfec=1", "useinbandfec=1;stereo=1");
        }
        assert_eq!(answer.sdp.contains(";stereo=1"), stereo);
        let answer = self.gather(session, peers, 1, answer);
        let operation = session.set_remote_description(peers[0], answer).unwrap();
        self.finish(session, peers, peers[0], operation);
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.connected != [true; 2] {
            self.drain(session, peers);
            assert!(Instant::now() < deadline, "native peers did not connect");
            thread::yield_now();
        }
    }
}

fn drive_pcm_tones(
    session: &mut Session,
    call: &mut Call,
    peers: [SessionPeerId; 2],
    sources: [SessionSourceId; 2],
) -> Vec<DecodedAudioFrame> {
    let tones = [1000, 1500].map(|frequency| {
        let samples = (0..480)
            .map(|index| {
                if index * frequency * 2 / 48000 % 2 == 0 {
                    12000
                } else {
                    -12000
                }
            })
            .collect();
        AudioPcmFrame::i16_interleaved(48000, 1, 0, samples).unwrap()
    });
    let periods = [48, 32];
    let mut received = [false; 2];
    let mut frames = Vec::new();
    let start = Instant::now();
    let mut next = Duration::ZERO;
    while received != [true; 2] {
        let elapsed = start.elapsed();
        if elapsed >= next {
            for index in 0..2 {
                let capture = session.pcm_capture_time_now(sources[index]).unwrap();
                session
                    .push_pcm_at(sources[index], &tones[index], capture)
                    .unwrap();
            }
            next = elapsed + Duration::from_millis(10);
        }
        call.drain(session, peers);
        for &(peer_index, receiver, _) in &call.all_audio {
            if let Some(frame) = session.try_pcm_frame(receiver).unwrap() {
                let correlation = |lag: usize| {
                    frame
                        .samples
                        .iter()
                        .zip(frame.samples.iter().skip(lag))
                        .fold((0i64, 0i64), |(dot, energy), (&a, &b)| {
                            (
                                dot + i64::from(a) * i64::from(b),
                                energy + i64::from(a) * i64::from(a),
                            )
                        })
                };
                let period = periods[1 - peer_index];
                let (dot, energy) = correlation(period);
                let (opposite, half_energy) = correlation(period / 2);
                if energy > 1_000_000 && dot > energy / 2 && opposite < -half_energy / 2 {
                    assert_eq!(frame.samples.len(), 480);
                    assert_eq!(
                        (
                            frame.sample_rate_hz,
                            frame.channels,
                            frame.samples_per_channel
                        ),
                        (48000, 1, 480)
                    );
                    received[peer_index] = true;
                    frames.push(frame);
                }
            }
        }
        assert!(
            elapsed < Duration::from_secs(15),
            "bidirectional PCM missing: {received:?}"
        );
        thread::yield_now();
    }
    frames
}

fn check_pcm_interception(
    session: &mut Session,
    source: SessionSourceId,
    receiver: SessionReceiverId,
    ssrc: u32,
    level: bool,
) {
    session.attach_encoded_audio(receiver).unwrap();
    assert_eq!(
        session.attach_pcm(receiver).unwrap_err().kind,
        PeerErrorKind::InvalidState
    );
    assert!(session.attach_encoded_audio(receiver).is_err());
    let tone = AudioPcmFrame::i16_interleaved(48000, 1, 0, vec![1000; 480]).unwrap();
    let start = Instant::now();
    let mut next = Duration::ZERO;
    let frame = loop {
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "missing Opus after sink change"
        );
        if elapsed >= next {
            session.push_pcm(source, &tone).unwrap();
            next = elapsed + Duration::from_millis(10);
        }
        if let Some(frame) = session.try_audio_frame(receiver).unwrap() {
            break frame;
        }
        thread::yield_now();
    };
    assert!(!frame.data.is_empty());
    assert!((1..=5760).contains(&frame.samples_per_channel));
    assert_ne!(ssrc, 0);
    assert_eq!(frame.ssrc, ssrc);
    assert!(frame.sequence_number.is_some());
    assert_eq!(frame.voice_activity, level.then_some(true));
    assert_eq!(frame.audio_level_dbov.is_some(), level);
    assert!(frame.audio_level_dbov.is_none_or(|v| v <= 127));
    session.close_media_sink(receiver).unwrap();
    session.close_media_sink(receiver).unwrap();
    assert!(session.try_audio_frame(receiver).is_err());
}

#[test]
fn two_way_pcm_survives_session_migration() {
    for level in [false, true] {
        two_way_pcm(level);
    }
}

fn two_way_pcm(level: bool) {
    let mut session = Session::new(SessionConfig::default()).unwrap();
    let peers = [
        session.create_peer(PeerConfiguration::default()).unwrap(),
        session.create_peer(PeerConfiguration::default()).unwrap(),
    ];
    let sources = [
        session.create_pcm_source().unwrap(),
        session.create_pcm_source().unwrap(),
    ];
    let outgoing = session
        .publish_pcm(
            peers[0],
            sources[0],
            "tone-0",
            RtpTransceiverDirection::SendReceive,
        )
        .unwrap();
    let opus = session
        .get_rtp_sender_capabilities(MediaType::Audio)
        .unwrap()
        .into_iter()
        .find(|codec| codec.name_bytes().eq_ignore_ascii_case(b"opus"))
        .unwrap();
    session
        .set_rtp_codec_preferences(outgoing, &[opus])
        .unwrap();
    if !level {
        let mut extensions = session.header_extensions_to_negotiate(outgoing).unwrap();
        extensions
            .iter_mut()
            .find(|ext| ext.uri() == "urn:ietf:params:rtp-hdrext:ssrc-audio-level")
            .unwrap()
            .direction = RtpHeaderExtensionDirection::Stopped;
        session
            .set_header_extensions_to_negotiate(outgoing, &extensions)
            .unwrap();
    }
    let (session, call, warm, ssrc) = thread::spawn(move || {
        let mut session = session;
        let mut call = Call::default();
        call.offer(&mut session, peers);
        let transceiver = call
            .all_audio
            .iter()
            .find(|(index, _, _)| *index == 1)
            .unwrap()
            .2;
        let sender = session.sender(transceiver).unwrap();
        session
            .replace_audio_source(sender, Some(sources[1]), "tone-1")
            .unwrap();
        session
            .set_direction(transceiver, RtpTransceiverDirection::SendReceive)
            .unwrap();
        call.answer(&mut session, peers, false);
        let sender = session.sender(outgoing).unwrap();
        let ssrc = session.sender_ssrc(sender).unwrap();
        let receiver = call.audio.unwrap();
        for delay in [Some(-1.0), Some(f64::NEG_INFINITY), Some(f64::MAX), None] {
            session
                .set_receiver_jitter_buffer_minimum_delay(receiver, delay)
                .unwrap();
        }
        assert_eq!(
            session.set_receiver_jitter_buffer_minimum_delay(receiver, Some(f64::NAN)),
            Err(RtpReceiverOperationError::UnsafeDelayNaN)
        );
        check_pcm_interception(&mut session, sources[0], receiver, ssrc, level);
        assert_eq!(call.all_audio.len(), 2);
        for &(_, receiver, _) in &call.all_audio {
            session.attach_pcm(receiver).unwrap();
        }
        let warm = drive_pcm_tones(&mut session, &mut call, peers, sources);
        (session, call, warm, ssrc)
    })
    .join()
    .unwrap();
    let (session, later) = thread::spawn(move || {
        let mut session = session;
        let mut call = call;
        let later = drive_pcm_tones(&mut session, &mut call, peers, sources);
        let receiver = call.audio.unwrap();
        session.close_media_sink(receiver).unwrap();
        check_pcm_interception(&mut session, sources[0], receiver, ssrc, level);
        (session, later)
    })
    .join()
    .unwrap();
    thread::spawn(move || {
        let mut session = session;
        session.shutdown().unwrap();
        drop(session);
        assert!(!warm.is_empty() && !later.is_empty());
        assert!(
            warm.iter()
                .chain(&later)
                .all(|frame| frame.samples.iter().any(|&sample| sample != 0))
        );
    })
    .join()
    .unwrap();
}

fn receive_encoded_audio(
    session: &mut Session,
    call: &mut Call,
    peers: [SessionPeerId; 2],
    expected: &[&[u8]],
) -> Vec<EncodedAudioFrame> {
    let mut frames = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !expected.iter().all(|payload| {
        frames
            .iter()
            .any(|frame: &EncodedAudioFrame| frame.data == *payload)
    }) {
        call.drain(session, peers);
        for receiver in &call.audio_arrivals {
            while let Some(frame) = session.try_audio_frame(*receiver).unwrap() {
                frames.push(frame);
            }
        }
        assert!(
            Instant::now() < deadline,
            "encoded audio did not arrive: {frames:?}"
        );
        thread::yield_now();
    }
    frames
}

#[test]
fn replacing_one_opus_source_preserves_native_sender_and_unrelated_payloads() {
    for stereo in [false, true] {
        replace_opus(stereo);
    }
}

fn replace_opus(stereo: bool) {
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
        session.create_opus_source(2).unwrap(),
    ];
    let transceivers = sources.map(|source| {
        session
            .publish_opus(
                peers[0],
                source,
                &format!("opus-{}", source.get()),
                RtpTransceiverDirection::SendOnly,
            )
            .unwrap()
    });
    let opus: Vec<_> = session
        .get_rtp_sender_capabilities(MediaType::Audio)
        .unwrap()
        .into_iter()
        .filter(|codec| codec.name_bytes().eq_ignore_ascii_case(b"opus"))
        .collect();
    assert_eq!(opus.len(), 1);
    for transceiver in transceivers {
        session
            .set_rtp_codec_preferences(transceiver, &opus)
            .unwrap();
    }
    let senders = transceivers.map(|transceiver| session.sender(transceiver).unwrap());
    let old = vec![0xf8, 0x11, 0x01];
    let independent = vec![0xfc, 0x12, 0x34, 0x56];
    let replacement = vec![0xf8, 0x33, 0x03];
    let (session, mut call, first, ssrcs, independent) = thread::spawn(move || {
        let mut session = session;
        let mut call = Call::default();
        call.offer(&mut session, peers);
        call.answer(&mut session, peers, stereo);
        assert_eq!(call.audio_arrivals.len(), 2);
        for receiver in &call.audio_arrivals {
            session.attach_encoded_audio(*receiver).unwrap();
        }
        let ssrcs = senders.map(|sender| session.sender_ssrc(sender).unwrap());
        assert_ne!(ssrcs[0], ssrcs[1]);
        for ((source, data), level) in sources
            .into_iter()
            .zip([old.clone(), independent.clone()])
            .zip([
                OpusAudioLevel::new(17, true).unwrap(),
                OpusAudioLevel::new(83, false).unwrap(),
            ])
        {
            session
                .push_opus_with_audio_level(
                    source,
                    &OpusInputFrame {
                        data,
                        rtp_timestamp: 0,
                        samples_per_channel: 960,
                    },
                    level,
                )
                .unwrap();
        }
        let frames = receive_encoded_audio(&mut session, &mut call, peers, &[&old, &independent]);
        assert!(
            frames
                .iter()
                .any(|frame| frame.data == old && frame.ssrc == ssrcs[0])
        );
        assert!(
            frames
                .iter()
                .any(|frame| frame.data == independent && frame.ssrc == ssrcs[1])
        );
        let previous = frames.iter().find(|frame| frame.data == old).unwrap();
        assert_eq!(previous.samples_per_channel, 960);
        assert_eq!(
            (previous.audio_level_dbov, previous.voice_activity),
            (Some(17), Some(true))
        );
        let unrelated = frames
            .iter()
            .find(|frame| frame.data == independent)
            .unwrap();
        assert_eq!(unrelated.samples_per_channel, 960);
        assert_eq!(
            (unrelated.audio_level_dbov, unrelated.voice_activity),
            (Some(83), Some(false))
        );
        (session, call, frames, ssrcs, independent)
    })
    .join()
    .unwrap();
    let (session, second) = thread::spawn(move || {
        let mut session = session;
        // Leave old input queued at the same native sender while replacing its
        // producer. Already accepted output may retain the old payload.
        session
            .push_opus(
                sources[0],
                &OpusInputFrame {
                    data: vec![0xf8, 0x11, 0x01],
                    rtp_timestamp: 960,
                    samples_per_channel: 960,
                },
            )
            .unwrap();
        let new_source = session.create_opus_source(1).unwrap();
        session
            .replace_audio_source(senders[0], Some(new_source), "new-opus")
            .unwrap();
        session.close_source(sources[0]).unwrap();
        assert!(
            session
                .push_opus(
                    sources[0],
                    &OpusInputFrame {
                        data: replacement.clone(),
                        rtp_timestamp: 1920,
                        samples_per_channel: 960
                    }
                )
                .is_err()
        );
        session
            .push_opus_with_audio_level(
                new_source,
                &OpusInputFrame {
                    data: replacement.clone(),
                    rtp_timestamp: 1920,
                    samples_per_channel: 960,
                },
                OpusAudioLevel::new(0, false).unwrap(),
            )
            .unwrap();
        session
            .push_opus_with_audio_level(
                sources[1],
                &OpusInputFrame {
                    data: independent.clone(),
                    rtp_timestamp: 960,
                    samples_per_channel: 960,
                },
                OpusAudioLevel::new(83, false).unwrap(),
            )
            .unwrap();
        let frames = receive_encoded_audio(
            &mut session,
            &mut call,
            peers,
            &[&replacement, &independent],
        );
        assert!(
            frames
                .iter()
                .any(|frame| frame.data == replacement && frame.ssrc == ssrcs[0])
        );
        assert!(
            frames
                .iter()
                .any(|frame| frame.data == independent && frame.ssrc == ssrcs[1])
        );
        let current = frames
            .iter()
            .find(|frame| frame.data == replacement)
            .unwrap();
        assert_eq!(
            (current.audio_level_dbov, current.voice_activity),
            (Some(0), Some(false))
        );
        let unrelated = frames
            .iter()
            .find(|frame| frame.data == independent)
            .unwrap();
        assert_eq!(
            (unrelated.audio_level_dbov, unrelated.voice_activity),
            (Some(83), Some(false))
        );
        assert_eq!(
            senders.map(|sender| session.sender_ssrc(sender).unwrap()),
            ssrcs
        );
        session
            .replace_audio_source(senders[0], None, "unused")
            .unwrap();
        assert!(session.set_sender_enabled(senders[0], true).is_err());
        session
            .replace_audio_source(senders[0], Some(new_source), "reattached-opus")
            .unwrap();
        let variants = [
            (vec![0xf0, 0x11], 480, 127, true),
            (vec![0xff, 3, 0x11, 0x12, 0x13], 2880, 0, false),
        ];
        for (index, (data, samples, level, voice)) in variants.iter().enumerate() {
            session
                .push_opus_with_audio_level(
                    [new_source, sources[1]][index],
                    &OpusInputFrame {
                        data: data.clone(),
                        rtp_timestamp: [2880, 1920][index],
                        samples_per_channel: *samples,
                    },
                    OpusAudioLevel::new(*level, *voice).unwrap(),
                )
                .unwrap();
        }
        let output = receive_encoded_audio(
            &mut session,
            &mut call,
            peers,
            &[&variants[0].0, &variants[1].0],
        );
        for (index, (data, samples, level, voice)) in variants.into_iter().enumerate() {
            let packet = output.iter().find(|packet| packet.data == data).unwrap();
            assert_eq!(
                (packet.ssrc, packet.samples_per_channel),
                (ssrcs[index], samples)
            );
            assert_eq!(
                (packet.audio_level_dbov, packet.voice_activity),
                (Some(level), Some(voice))
            );
        }
        (session, frames)
    })
    .join()
    .unwrap();
    thread::spawn(move || {
        let mut session = session;
        session.shutdown().unwrap();
        drop(session);
        assert!(first.iter().any(|frame| frame.data == [0xf8, 0x11, 0x01]));
        assert!(second.iter().any(|frame| frame.data == [0xf8, 0x33, 0x03]));
    })
    .join()
    .unwrap();
}

fn video(luma: u8, timestamp_us: i64) -> VideoFrame {
    let mut pixels = vec![128; 64 * 48 * 3 / 2];
    pixels[..64 * 48].fill(luma);
    VideoFrame::i420(64, 48, pixels, timestamp_us, 0).unwrap()
}

#[test]
fn raw_media_crosses_native_call_and_retains_owned_output_after_replacement_and_migration() {
    let mut session = Session::new(SessionConfig::default()).unwrap();
    let peers = [
        session.create_peer(PeerConfiguration::default()).unwrap(),
        session.create_peer(PeerConfiguration::default()).unwrap(),
    ];
    let pcm = session.create_pcm_source().unwrap();
    let raw = session.create_raw_video_source().unwrap();
    let audio_transceiver = session
        .publish_pcm(peers[0], pcm, "pcm", RtpTransceiverDirection::SendOnly)
        .unwrap();
    let audio_sender = session.sender(audio_transceiver).unwrap();
    let transceiver = session
        .publish_video(peers[0], raw, "raw", RtpTransceiverDirection::SendOnly, &[])
        .unwrap();
    let sender = session.sender(transceiver).unwrap();
    // Wrong-kind operations reject before handing input to a native source.
    assert!(session.push_raw_video(pcm, &video(40, 0)).is_err());
    assert!(
        session
            .publish_pcm(peers[0], raw, "wrong", RtpTransceiverDirection::SendOnly,)
            .is_err()
    );

    let (session, mut call) = thread::spawn(move || {
        let mut session = session;
        let mut call = Call::default();
        for capabilities in [
            session
                .get_rtp_sender_capabilities(MediaType::Video)
                .unwrap(),
            session
                .get_rtp_receiver_capabilities(MediaType::Video)
                .unwrap(),
        ] {
            assert!(
                capabilities
                    .iter()
                    .any(|codec| codec.name_bytes() == b"VP8")
            );
        }
        call.negotiate(&mut session, peers);
        session.attach_pcm(call.audio.unwrap()).unwrap();
        session.attach_raw_video(call.video.unwrap()).unwrap();
        assert!(session.attach_encoded_audio(call.audio.unwrap()).is_err());
        assert!(session.attach_encoded_video(call.video.unwrap()).is_err());
        (session, call)
    })
    .join()
    .unwrap();

    let (session, first_video, first_audio) = thread::spawn(move || {
        let mut session = session;
        let samples: Vec<i16> = (0..480)
            .map(|i| if i % 48 < 24 { 12000 } else { -12000 })
            .collect();
        let pcm_frame = AudioPcmFrame::i16_interleaved(48000, 1, 0, samples).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let start = Instant::now();
        let mut next_audio = Duration::ZERO;
        let mut next_video = Duration::ZERO;
        let mut audio = None;
        let mut image = None;
        while audio.is_none() || image.is_none() {
            let elapsed = start.elapsed();
            if elapsed >= next_audio {
                let capture_time = session.pcm_capture_time_now(pcm).unwrap();
                session.push_pcm_at(pcm, &pcm_frame, capture_time).unwrap();
                next_audio = elapsed + Duration::from_millis(10);
            }
            if elapsed >= next_video {
                let capture_us = session.clock_timestamp().unwrap().microseconds().unwrap();
                session.push_raw_video(raw, &video(40, capture_us)).unwrap();
                next_video = elapsed + Duration::from_millis(33);
            }
            call.drain(&mut session, peers);
            if let Some(frame) = session.try_pcm_frame(call.audio.unwrap()).unwrap() {
                // Ignore startup concealment/silence. A real nonzero source
                // must survive the native encoder, RTP and decoder paths.
                if frame
                    .samples
                    .iter()
                    .any(|sample| sample.unsigned_abs() > 2000)
                {
                    audio = Some(frame);
                }
            }
            if let Some(frame) = session.try_raw_video_frame(call.video.unwrap()).unwrap() {
                image = Some(frame);
            }
            assert!(Instant::now() < deadline, "raw media was not decoded");
            thread::yield_now();
        }
        let audio = audio.unwrap();
        assert_eq!((audio.sample_rate_hz, audio.channels), (48000, 1));
        assert_eq!(audio.samples.len(), audio.samples_per_channel as usize);
        let image = image.unwrap();
        assert_eq!((image.width, image.height), (64, 48));
        let average = image.buffer.as_bytes()[..64 * 48]
            .iter()
            .map(|&v| u64::from(v))
            .sum::<u64>()
            / (64 * 48);
        assert!(
            (35..=45).contains(&average),
            "unexpected decoded luma {average}"
        );

        let replacement = session.create_raw_video_source().unwrap();
        session
            .replace_video_source(sender, Some(replacement), "replacement")
            .unwrap();
        assert!(!session.set_sender_enabled(sender, false).unwrap());
        assert!(session.set_sender_enabled(sender, true).unwrap());
        let replacement_pcm = session.create_pcm_source().unwrap();
        session
            .replace_audio_source(audio_sender, Some(replacement_pcm), "replacement-pcm")
            .unwrap();
        let replacement_samples = (0..441)
            .map(|index| {
                if index * 3000 / 44100 % 2 == 0 {
                    12000
                } else {
                    -12000
                }
            })
            .collect();
        let replacement_frame =
            AudioPcmFrame::i16_interleaved(44100, 1, 0, replacement_samples).unwrap();
        session.close_source(pcm).unwrap();
        assert!(session.push_pcm(pcm, &pcm_frame).is_err());
        session.close_source(raw).unwrap();
        assert!(session.push_raw_video(raw, &video(40, 0)).is_err());
        // Closing and replacing sinks must release their native reservation.
        session.close_media_sink(call.video.unwrap()).unwrap();
        session.attach_raw_video(call.video.unwrap()).unwrap();
        session.close_media_sink(call.audio.unwrap()).unwrap();
        session.attach_pcm(call.audio.unwrap()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let start = Instant::now();
        let mut next_video = Duration::ZERO;
        let mut next_audio = Duration::ZERO;
        let mut saw_video = false;
        let mut saw_audio = false;
        while !saw_video || !saw_audio {
            let elapsed = start.elapsed();
            if elapsed >= next_audio {
                let capture_time = session.pcm_capture_time_now(replacement_pcm).unwrap();
                session
                    .push_pcm_at(replacement_pcm, &replacement_frame, capture_time)
                    .unwrap();
                next_audio = elapsed + Duration::from_millis(10);
            }
            if elapsed >= next_video {
                let capture_us = session.clock_timestamp().unwrap().microseconds().unwrap();
                session
                    .push_raw_video(replacement, &video(200, capture_us))
                    .unwrap();
                next_video = elapsed + Duration::from_millis(33);
            }
            call.drain(&mut session, peers);
            if let Some(frame) = session.try_raw_video_frame(call.video.unwrap()).unwrap() {
                let average = frame.buffer.as_bytes()[..64 * 48]
                    .iter()
                    .map(|&v| u64::from(v))
                    .sum::<u64>()
                    / (64 * 48);
                saw_video |= (195..=205).contains(&average);
            }
            if let Some(frame) = session.try_pcm_frame(call.audio.unwrap()).unwrap() {
                // The 44.1 kHz replacement carries 1500 Hz, unlike the retired
                // 1000 Hz input. Observe native resampling and actual new media,
                // not silence or PLC decay after detaching the old producer.
                let correlation = |lag: usize| {
                    frame
                        .samples
                        .iter()
                        .zip(frame.samples.iter().skip(lag))
                        .fold((0i64, 0i64), |(dot, energy), (&a, &b)| {
                            (
                                dot + i64::from(a) * i64::from(b),
                                energy + i64::from(a) * i64::from(a),
                            )
                        })
                };
                let (period, energy) = correlation(32);
                let (opposite, opposite_energy) = correlation(48);
                saw_audio |=
                    energy > 1_000_000 && period > energy / 2 && opposite < -opposite_energy / 2;
            }
            assert!(
                Instant::now() < deadline,
                "replacement media missing: video={saw_video}, audio={saw_audio}"
            );
            thread::yield_now();
        }
        // Leave queued native work for migrated final shutdown.
        let capture_us = session.clock_timestamp().unwrap().microseconds().unwrap();
        session
            .push_raw_video(replacement, &video(200, capture_us))
            .unwrap();
        (session, image, audio)
    })
    .join()
    .unwrap();
    thread::spawn(move || {
        let mut session = session;
        session.close_peer(peers[0]).unwrap();
        session.close_peer(peers[1]).unwrap();
        session.shutdown().unwrap();
        session.shutdown().unwrap();
        drop(session);
        // Caller-owned output has no session, sink or native-buffer borrow.
        assert!((35..=45).contains(&first_video.buffer.as_bytes()[0]));
        assert!(
            first_audio
                .samples
                .iter()
                .any(|sample| sample.unsigned_abs() > 2000)
        );
    })
    .join()
    .unwrap();
}
