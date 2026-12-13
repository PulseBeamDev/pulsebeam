#[path = "support/h264.rs"]
mod h264;
#[path = "support/threaded_media.rs"]
mod threaded_media;

use native_test_support::poll_native_until;
use pulsebeam_webrtc_sys::*;
use std::time::{Duration, Instant};
use threaded_media::Call;

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

fn connect(
    session: &mut Session,
    peers: [SessionPeerId; 2],
    transceiver: SessionTransceiverId,
    format: &VideoCodecFormat,
) -> SessionReceiverId {
    let matches = |codec: &RtpCodecCapability| {
        codec.name_bytes() == format.name.as_bytes()
            && format.parameters.iter().all(|expected| {
                codec.parameters().iter().any(|actual| {
                    actual.key == expected.key.as_bytes()
                        && actual.value == expected.value.as_bytes()
                })
            })
    };
    let codecs: Vec<_> = session
        .get_rtp_sender_capabilities(MediaType::Video)
        .unwrap()
        .into_iter()
        .filter(matches)
        .collect();
    assert!(!codecs.is_empty());
    assert!(
        session
            .get_rtp_receiver_capabilities(MediaType::Video)
            .unwrap()
            .iter()
            .any(matches)
    );
    session
        .set_rtp_codec_preferences(transceiver, &codecs)
        .unwrap();
    let mut call = Call::default();
    call.negotiate(session, peers);
    let receiver = call.video.unwrap();
    let remote = session.transceivers(peers[1]).unwrap()[0];
    assert_eq!(
        session.current_direction_value(remote).unwrap(),
        Some(RtpTransceiverDirectionValue::ReceiveOnly)
    );
    assert_eq!(
        session.current_direction_value(transceiver).unwrap(),
        Some(RtpTransceiverDirectionValue::SendOnly)
    );
    receiver
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn builtin_h264_encodes_and_decodes_over_real_peer_transport() {
    let mut session = Session::new(Default::default()).unwrap();
    let peers = [(); 2].map(|_| session.create_peer(Default::default()).unwrap());
    let source = session.create_raw_video_source().unwrap();
    let transceiver = session
        .publish_video(
            peers[0],
            source,
            "builtin-h264",
            RtpTransceiverDirection::SendOnly,
            &[],
        )
        .unwrap();
    let sender = session.sender(transceiver).unwrap();
    assert_eq!(
        session.sender_initial_encodings(sender).unwrap(),
        session.get_sender_parameters(sender).unwrap().encodings()
    );
    let receiver = connect(
        &mut session,
        peers,
        transceiver,
        &VideoCodecFormat::new("H264").with_parameter("packetization-mode", "1"),
    );
    assert!(session.sender_initial_encodings(sender).unwrap().is_empty());
    let encodings = session.get_sender_parameters(sender).unwrap().encodings();
    session.request_keyframe(receiver).unwrap();
    session.attach_raw_video(receiver).unwrap();
    let mut invalid = VideoFrame::i420(2, 2, vec![0; 6], 0, 0).unwrap();
    for (width, height) in [(65536, 65536), (i32::MAX as u32, 1), (1, u32::MAX)] {
        invalid.width = width;
        invalid.height = height;
        assert!(session.push_raw_video(source, &invalid).is_err());
        assert!(session.try_raw_video_frame(receiver).unwrap().is_none());
        assert_eq!(session.dropped_raw_video_frames(receiver).unwrap(), 0);
    }
    let mut pixels = vec![48; 64 * 64];
    pixels.extend(vec![96; 32 * 32]);
    pixels.extend(vec![160; 32 * 32]);
    let mut next = Instant::now();
    let mut push = |session: &mut Session, luma| {
        if Instant::now() < next {
            return;
        }
        let mut samples = pixels.clone();
        samples[..64 * 64].fill(luma);
        let now = session.clock_timestamp().unwrap().microseconds().unwrap();
        let frame = VideoFrame::i420(64, 64, samples, now, 0).unwrap();
        session.push_raw_video(source, &frame).unwrap();
        next = Instant::now() + Duration::from_micros(33333);
    };
    let received = poll_native_until(deadline(), || {
        push(&mut session, 48);
        session.try_raw_video_frame(receiver).unwrap()
    })
    .expect("bundled OpenH264/FFmpeg decoded output");
    assert_eq!((received.width, received.height), (64, 64));
    let output = received.buffer.as_bytes();
    assert_eq!(output.len(), pixels.len());
    assert!(
        output
            .iter()
            .zip(&pixels)
            .all(|(&actual, &expected)| actual.abs_diff(expected) <= 2)
    );
    assert_eq!(
        session.get_sender_parameters(sender).unwrap().encodings(),
        encodings
    );
    assert_ne!(received.rtp_timestamp, 0);
    session.close_media_sink(receiver).unwrap();
    session.attach_encoded_video(receiver).unwrap();
    assert!(session.attach_encoded_video(receiver).is_err());
    session.generate_sender_keyframe(sender, &[]).unwrap();
    let encoded = poll_native_until(deadline(), || {
        push(&mut session, 96);
        session
            .try_video_frame(receiver)
            .unwrap()
            .filter(|f| f.key_frame)
    })
    .expect("requested H.264 keyframe was not intercepted");
    assert!(encoded.data.starts_with(&[0, 0, 0, 1, 0x67]));
    assert!(encoded.mime_type.eq_ignore_ascii_case("video/H264"));
    assert_ne!(encoded.ssrc, 0);
    assert_eq!(encoded.spatial_index.is_some(), encoded.frame_id.is_some());
    assert_eq!(encoded.temporal_index.is_some(), encoded.frame_id.is_some());
    assert_eq!(session.dropped_encoded_video_frames(receiver).unwrap(), 0);
    session.close_media_sink(receiver).unwrap();
    session.attach_raw_video(receiver).unwrap();
    session.generate_sender_keyframe(sender, &[]).unwrap();
    let resumed = poll_native_until(deadline(), || {
        push(&mut session, 144);
        session
            .try_raw_video_frame(receiver)
            .unwrap()
            .filter(|frame| frame.buffer.as_bytes()[0].abs_diff(144) <= 2)
    })
    .expect("decoded receive did not resume after closing encoded sink");
    assert_eq!((resumed.width, resumed.height), (64, 64));
    assert!(
        resumed.buffer.as_bytes()[..64 * 64]
            .iter()
            .all(|&v| v.abs_diff(144) <= 2)
    );
    session.close_media_sink(receiver).unwrap();
    session.close_source(source).unwrap();
}

fn send_key(
    session: &mut Session,
    source: SessionSourceId,
    receiver: SessionReceiverId,
    frame: EncodedVideoAccessUnit,
) -> EncodedReceivedVideoFrame {
    session.push_video(source, frame.clone()).unwrap();
    let output = poll_native_until(deadline(), || {
        assert_eq!(session.take_video_encoder_error(source).unwrap(), None);
        session.try_video_frame(receiver).unwrap()
    })
    .expect("encoded access unit did not reach receiver");
    assert_eq!(output.data, frame.data);
    assert!(output.key_frame);
    assert_ne!(output.ssrc, 0);
    output
}

#[test]
fn direct_encoded_h264_input_reaches_remote_unchanged() {
    let format = VideoCodecFormat::new("H264")
        .with_parameter("level-asymmetry-allowed", "1")
        .with_parameter("packetization-mode", "1")
        .with_parameter("profile-level-id", "42e01f");
    let mut session = Session::new(SessionConfig {
        video_format: Some(format.clone()),
    })
    .unwrap();
    let peers = [(); 2].map(|_| session.create_peer(Default::default()).unwrap());
    let source = session.create_video_source().unwrap();
    assert_eq!(
        session
            .publish_video(
                peers[0],
                source,
                "encoded-h264",
                RtpTransceiverDirection::SendOnly,
                &["low".into(), "high".into()]
            )
            .unwrap_err()
            .kind,
        PeerErrorKind::UnsupportedParameter
    );
    let transceiver = session
        .publish_video(
            peers[0],
            source,
            "encoded-h264",
            RtpTransceiverDirection::SendOnly,
            &[],
        )
        .unwrap();
    let sender = session.sender(transceiver).unwrap();
    let mut unsupported = session.get_sender_parameters(sender).unwrap();
    let mut encodings = unsupported.encodings();
    encodings[0].set_scale_resolution_down_by(Some(2.0));
    unsupported.set_encodings(&encodings);
    assert_eq!(
        session
            .set_sender_parameters(sender, &unsupported)
            .unwrap_err()
            .kind,
        PeerErrorKind::UnsupportedParameter
    );
    let receiver = connect(&mut session, peers, transceiver, &format);
    session.attach_encoded_video(receiver).unwrap();
    let mut frame = EncodedVideoAccessUnit {
        data: h264::KEY.to_vec(),
        width: 16,
        height: 16,
        timestamp_us: session.clock_timestamp().unwrap().microseconds().unwrap(),
        key_frame: true,
        qp: Some(20),
        metadata: EncodedVideoMetadata {
            codec: EncodedVideoCodec::H264 {
                base_layer_sync: false,
            },
            simulcast_index: None,
            spatial_index: None,
            temporal_index: None,
            end_of_picture: true,
        },
    };
    let first = send_key(&mut session, source, receiver, frame.clone());
    assert!(first.mime_type.eq_ignore_ascii_case("video/H264"));
    assert!(session.video_feedback(source).unwrap().1.is_some());
    session.generate_sender_keyframe(sender, &[]).unwrap();
    // The encoder consumes a pending request on the next 30 fps capture.
    native_test_support::pause_for_native_progress(Duration::from_micros(33_333));
    frame.timestamp_us += 33_333;
    session
        .push_video(
            source,
            EncodedVideoAccessUnit {
                data: h264::DELTAS[0].to_vec(),
                key_frame: false,
                ..frame.clone()
            },
        )
        .unwrap();
    let rejection = poll_native_until(deadline(), || {
        session.take_video_encoder_error(source).unwrap()
    })
    .expect("keyframe request did not reach encoder");
    assert_eq!(rejection, CodecError::InvalidFrame);
    assert!(session.video_feedback(source).unwrap().0);
    frame.timestamp_us += 33_333;
    let next = send_key(&mut session, source, receiver, frame.clone());
    assert_eq!(next.ssrc, first.ssrc);
    assert!(
        session
            .push_video(
                source,
                EncodedVideoAccessUnit {
                    key_frame: false,
                    ..frame.clone()
                }
            )
            .is_err()
    );
    session.close_source(source).unwrap();
    assert!(session.push_video(source, frame).is_err());
}

fn verify_direct_encoded_codec(
    name: &str,
    unit: &[u8],
    width: u32,
    height: u32,
    codec: EncodedVideoCodec,
) {
    let format = match name {
        "AV1" => VideoCodecFormat::new(name)
            .with_parameter("level-idx", "5")
            .with_parameter("profile", "0")
            .with_parameter("tier", "0"),
        _ => VideoCodecFormat::new(name),
    };
    let mut session = Session::new(SessionConfig {
        video_format: Some(VideoCodecFormat::new(name)),
    })
    .unwrap();
    let peers = [(); 2].map(|_| session.create_peer(Default::default()).unwrap());
    let source = session.create_video_source().unwrap();
    let transceiver = session
        .publish_video(
            peers[0],
            source,
            "encoded-input",
            RtpTransceiverDirection::SendOnly,
            &[],
        )
        .unwrap();
    let receiver = connect(&mut session, peers, transceiver, &format);
    session.attach_encoded_video(receiver).unwrap();
    let metadata = EncodedVideoMetadata {
        codec,
        simulcast_index: None,
        spatial_index: None,
        temporal_index: None,
        end_of_picture: true,
    };
    let frame = EncodedVideoAccessUnit {
        data: unit.to_vec(),
        width,
        height,
        timestamp_us: session.clock_timestamp().unwrap().microseconds().unwrap(),
        key_frame: true,
        qp: None,
        metadata,
    };
    let mut invalid = frame.clone();
    invalid.metadata.codec = EncodedVideoCodec::H264 {
        base_layer_sync: false,
    };
    assert!(session.push_video(source, invalid).is_err());
    let received = send_key(&mut session, source, receiver, frame);
    assert!(
        received
            .mime_type
            .eq_ignore_ascii_case(&format!("video/{name}"))
    );
}

#[test]
fn direct_encoded_vp8_is_packetized_without_a_software_encoder() {
    // Valid 16x16 VP8 keyframe generated with libvpx; IVF framing removed.
    let unit = [
        16, 2, 0, 157, 1, 42, 16, 0, 16, 0, 0, 71, 8, 133, 133, 136, 153, 132, 136, 2, 2, 0, 12,
        13, 96, 0, 254, 255, 171, 80, 128,
    ];
    verify_direct_encoded_codec(
        "VP8",
        &unit,
        16,
        16,
        EncodedVideoCodec::Vp8 {
            non_reference: false,
            layer_sync: false,
            key_index: None,
        },
    );
}

#[test]
fn direct_encoded_av1_is_packetized() {
    let av1 = [
        10, 11, 2, 0, 0, 5, 21, 127, 252, 74, 249, 0, 64, 50, 14, 16, 0, 243, 130, 63, 254, 105,
        131, 0, 0, 8, 148, 19, 216,
    ];
    verify_direct_encoded_codec("AV1", &av1, 64, 64, EncodedVideoCodec::Av1);
}
