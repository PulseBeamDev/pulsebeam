#[path = "support/threaded_media.rs"]
mod threaded_media;
use std::{
    thread,
    time::{Duration, Instant},
};
use threaded_media::Call;

use pulsebeam_webrtc_sys::*;

fn native_error<T>(result: Result<T, RtpSenderOperationError>, kind: RtcErrorType, message: &[u8]) {
    match result {
        Err(RtpSenderOperationError::Native(error)) => {
            assert_eq!(error.kind(), kind);
            assert_eq!(error.message_bytes(), message);
            assert_eq!(error.error_detail(), RtcErrorDetailType::None);
            assert_eq!(error.sctp_cause_code(), None);
        }
        Err(error) => panic!("expected native {kind:?}, got {error:?}"),
        Ok(_) => panic!("expected native {kind:?}, got success"),
    }
}

#[test]
fn trackless_creation_installs_full_init_and_preserves_native_normalization() {
    let mut session = Session::new(Default::default()).unwrap();
    let peer = session.create_peer(Default::default()).unwrap();
    for kind in [MediaType::Audio, MediaType::Video] {
        let mut init = RtpTransceiverInit::default();
        init.set_direction(RtpTransceiverDirectionValue::ReceiveOnly);
        let mut first = RtpEncodingParameters::default();
        first.set_rid(b"first");
        first.set_max_bitrate_bps(Some(64_000));
        first.set_active(false);
        let mut second = first.clone();
        second.set_rid(b"second");
        init.set_send_encodings(&[first, second]);
        let transceiver = session.add_transceiver(peer, kind, &init).unwrap();
        assert_eq!(session.transceiver_media_type(transceiver).unwrap(), kind);
        assert_eq!(
            session.direction_value(transceiver).unwrap(),
            init.direction()
        );
        let sender = session.sender(transceiver).unwrap();
        assert!(session.set_sender_enabled(sender, true).is_err());
        let installed = session.sender_initial_encodings(sender).unwrap();
        // Native audio drops all but the first encoding, then removes its RID.
        assert_eq!(
            installed.len(),
            if kind == MediaType::Audio { 1 } else { 2 }
        );
        assert_eq!(
            installed[0].rid_bytes(),
            if kind == MediaType::Audio {
                b"".as_slice()
            } else {
                b"first"
            }
        );
        assert_eq!(installed[0].max_bitrate_bps(), Some(64_000));
        assert!(!installed[0].active());
        // Installation never mutates the supplied value or its owned children.
        assert_eq!(init.send_encodings().len(), 2);
        assert_eq!(init.send_encodings()[0].rid_bytes(), b"first");
        assert!(session.transceivers(peer).unwrap().contains(&transceiver));
    }
}

#[test]
fn native_rejections_and_binding_safety_failures_are_distinct_and_non_mutating() {
    let mut session = Session::new(Default::default()).unwrap();
    let peer = session.create_peer(Default::default()).unwrap();
    let mut init = RtpTransceiverInit::default();
    for kind in [MediaType::Data, MediaType::Any, MediaType::Other(i32::MIN)] {
        native_error(
            session.add_transceiver(peer, kind, &init),
            RtcErrorType::InvalidParameter,
            b"media type is not audio or video",
        );
    }
    let mut encoding = RtpEncodingParameters::default();
    encoding.set_ssrc(Some(123));
    init.set_send_encodings(&[encoding]);
    native_error(
        session.add_transceiver(peer, MediaType::Video, &init),
        RtcErrorType::UnsupportedParameter,
        b"Attempted to set an unimplemented parameter of RtpParameters.",
    );
    assert_eq!(init.send_encodings()[0].ssrc(), Some(123));
    assert!(session.transceivers(peer).unwrap().is_empty());
    init.set_send_encodings(&[]);
    init.set_direction(RtpTransceiverDirectionValue::Other(i32::MIN));
    assert!(matches!(
        session.add_transceiver(peer, MediaType::Video, &init),
        Err(RtpSenderOperationError::Binding(PeerError {
            kind: PeerErrorKind::InvalidParameter,
            ..
        }))
    ));
    init.set_direction(RtpTransceiverDirectionValue::ReceiveOnly);
    assert!(
        session
            .add_transceiver(peer, MediaType::Video, &init)
            .is_ok()
    );
    session.close_peer(peer).unwrap();
    assert!(matches!(
        session.add_transceiver(peer, MediaType::Audio, &init),
        Err(RtpSenderOperationError::Binding(PeerError {
            kind: PeerErrorKind::Closed,
            ..
        }))
    ));
}

#[test]
fn audio_track_init_retains_track_and_forwards_complete_native_fields() {
    let mut session = Session::new(Default::default()).unwrap();
    let peer = session.create_peer(Default::default()).unwrap();
    let source = session.create_pcm_source().unwrap();
    let mut init = RtpTransceiverInit::default();
    init.set_direction(RtpTransceiverDirectionValue::SendOnly);
    let mut encoding = RtpEncodingParameters::default();
    encoding.set_max_bitrate_bps(Some(48_000));
    init.set_send_encodings(&[encoding]);
    let mut rejected_init = init.clone();
    let mut rejected_encoding = RtpEncodingParameters::default();
    rejected_encoding.set_ssrc(Some(123));
    rejected_init.set_send_encodings(&[rejected_encoding]);
    native_error(
        session.publish_audio_with_init(peer, source, "pcm", &rejected_init),
        RtcErrorType::UnsupportedParameter,
        b"Attempted to set an unimplemented parameter of RtpParameters.",
    );
    assert!(session.transceivers(peer).unwrap().is_empty());
    assert_eq!(rejected_init.send_encodings()[0].ssrc(), Some(123));
    let transceiver = session
        .publish_audio_with_init(peer, source, "pcm", &init)
        .unwrap();
    let sender = session.sender(transceiver).unwrap();
    assert_eq!(
        session.sender_initial_encodings(sender).unwrap()[0].max_bitrate_bps(),
        Some(48_000)
    );
    assert_eq!(
        session.direction_value(transceiver).unwrap(),
        RtpTransceiverDirectionValue::SendOnly
    );
    session.close_source(source).unwrap();
    assert_eq!(session.sender_native_id(sender).unwrap(), "pcm");
    assert_eq!(session.transceivers(peer).unwrap().len(), 1);
}

#[test]
fn video_track_init_preserves_native_error_and_retains_the_successful_product() {
    let mut session = Session::new(Default::default()).unwrap();
    let peer = session.create_peer(Default::default()).unwrap();
    let source = session.create_raw_video_source().unwrap();
    let mut init = RtpTransceiverInit::default();
    init.set_direction(RtpTransceiverDirectionValue::SendOnly);
    let mut encoding = RtpEncodingParameters::default();
    encoding.set_ssrc(Some(123));
    init.set_send_encodings(&[encoding.clone()]);
    native_error(
        session.publish_video_with_init(peer, source, "camera", &init),
        RtcErrorType::UnsupportedParameter,
        b"Attempted to set an unimplemented parameter of RtpParameters.",
    );
    assert!(session.transceivers(peer).unwrap().is_empty());
    assert_eq!(init.send_encodings()[0].ssrc(), Some(123));

    encoding.set_ssrc(None);
    encoding.set_rid(b"main");
    encoding.set_max_bitrate_bps(Some(256_000));
    let mut smaller = encoding.clone();
    smaller.set_rid(b"small");
    smaller.set_max_bitrate_bps(Some(64_000));
    smaller.set_scale_resolution_down_by(Some(2.0));
    init.set_send_encodings(&[encoding, smaller]);
    let transceiver = session
        .publish_video_with_init(peer, source, "camera", &init)
        .unwrap();
    let sender = session.sender(transceiver).unwrap();
    assert_eq!(
        session.transceiver_media_type(transceiver).unwrap(),
        MediaType::Video
    );
    assert_eq!(
        session.direction_value(transceiver).unwrap(),
        init.direction()
    );
    let installed = session.sender_initial_encodings(sender).unwrap();
    assert_eq!(installed.len(), 2);
    assert_eq!(installed[0].rid_bytes(), b"main");
    assert_eq!(installed[0].max_bitrate_bps(), Some(256_000));
    assert_eq!(installed[1].rid_bytes(), b"small");
    assert_eq!(installed[1].max_bitrate_bps(), Some(64_000));
    assert_eq!(installed[1].scale_resolution_down_by(), Some(2.0));
    session.close_source(source).unwrap();
    assert_eq!(session.sender_native_id(sender).unwrap(), "camera");
    assert!(session.transceivers(peer).unwrap().contains(&transceiver));
}

fn update(
    session: &mut Session,
    sender: SessionSenderId,
    edit: fn(&mut RtpEncodingParameters),
) -> Result<(), PeerError> {
    let mut snapshot = session.get_sender_parameters(sender)?;
    let mut encodings = snapshot.encodings();
    assert_eq!(encodings.len(), 1);
    edit(&mut encodings[0]);
    snapshot.set_encodings(&encodings);
    session.set_sender_parameters(sender, &snapshot)
}

#[test]
fn video_sender_updates_and_stop_preserve_the_negotiated_session_identity() {
    let mut session = Session::new(Default::default()).unwrap();
    let peers = [(); 2].map(|_| session.create_peer(Default::default()).unwrap());
    let source = session.create_raw_video_source().unwrap();
    let transceiver = session
        .publish_video(
            peers[0],
            source,
            "params",
            RtpTransceiverDirection::SendReceive,
            &[],
        )
        .unwrap();
    session
        .set_direction_value(transceiver, RtpTransceiverDirectionValue::SendOnly)
        .unwrap();
    let sender = session.sender(transceiver).unwrap();
    assert_eq!(session.sender_ssrc(sender).unwrap(), 0);
    assert_eq!(session.transceiver_mid(transceiver).unwrap(), None);
    // The SDK skips RID validation without an active channel.
    session
        .generate_sender_keyframe(sender, &[vec![], vec![0xff, 0]])
        .unwrap();
    let mut call = Call::default();
    call.negotiate(&mut session, peers);
    let mid = session.transceiver_mid(transceiver).unwrap().unwrap();
    assert_eq!(session.transceivers(peers[0]).unwrap(), [transceiver]);
    let remote = session.transceivers(peers[1]).unwrap();
    assert_eq!(remote.len(), 1);
    assert_eq!(session.transceiver_mid(remote[0]).unwrap(), Some(mid));
    assert_eq!(session.receiver(remote[0]).unwrap(), call.video.unwrap());
    assert_eq!(
        session.current_direction_value(transceiver).unwrap(),
        Some(RtpTransceiverDirectionValue::SendOnly)
    );
    for (rid, message) in [
        (vec![], b"Attempted to specify an empty rid.".as_slice()),
        (vec![0xff, 0], b"Attempted to specify a rid not configured."),
    ] {
        native_error(
            session.generate_sender_keyframe(sender, &[rid]),
            RtcErrorType::InvalidParameter,
            message,
        );
    }
    update(&mut session, sender, |encoding| {
        encoding.set_max_bitrate_bps(Some(150_000));
        encoding.set_scale_resolution_down_by(Some(2.0));
        encoding.set_scale_resolution_down_to(Some(&Resolution::new(8, 8)));
        encoding.set_max_framerate(Some(24.0));
        encoding.set_active(false);
    })
    .unwrap();
    let current = session.get_sender_parameters(sender).unwrap().encodings();
    assert_eq!(current[0].max_bitrate_bps(), Some(150_000));
    assert_eq!(current[0].scale_resolution_down_by(), Some(2.0));
    assert_eq!(
        current[0].scale_resolution_down_to(),
        Some(Resolution::new(8, 8))
    );
    assert_eq!(current[0].max_framerate(), Some(24.0));
    assert!(!current[0].active());
    assert!(
        update(&mut session, sender, |e| e
            .set_scale_resolution_down_by(Some(f64::NAN)))
        .is_err()
    );
    assert!(
        update(&mut session, sender, |e| e
            .set_scale_resolution_down_to(Some(&Resolution::new(0, 8))))
        .is_err()
    );
    assert!(update(&mut session, sender, |e| e.set_rid("changed")).is_err());
    assert!(
        update(&mut session, sender, |e| e
            .set_max_framerate(Some(f64::from(i32::MAX) + 1.0)))
        .is_err()
    );
    assert!(
        update(&mut session, sender, |e| e.set_scale_resolution_down_to(
            Some(&Resolution::new(i32::MAX, 2))
        ))
        .is_err()
    );
    update(&mut session, sender, |encoding| {
        encoding.set_active(true);
        encoding.set_scale_resolution_down_by(None);
        encoding.set_scale_resolution_down_to(None);
        encoding.set_max_framerate(None);
    })
    .unwrap();
    assert!(session.get_sender_parameters(sender).unwrap().encodings()[0].active());
    session.stop_standard(transceiver).unwrap();
    session
        .generate_sender_keyframe(sender, &[vec![], vec![0xff, 0]])
        .unwrap();
    call.negotiate(&mut session, peers);
    assert!(session.transceiver_stopped(transceiver).unwrap());
    assert!(session.transceivers(peers[0]).unwrap().is_empty());
    session.close_peer(peers[0]).unwrap();
    assert!(session.transceivers(peers[0]).is_err());
    assert!(session.stop_standard(transceiver).is_err());
}

#[test]
fn video_rids_are_validated_and_fixed_before_negotiation() {
    let mut session = Session::new(Default::default()).unwrap();
    let peers = [(); 2].map(|_| session.create_peer(Default::default()).unwrap());
    let source = session.create_raw_video_source().unwrap();
    for rids in [
        vec!["f".into(), "f".into()],
        vec!["".into()],
        vec!["rid-too-long-for-rtp".into()],
        vec!["bad rid".into()],
    ] {
        assert_eq!(
            session
                .publish_video(
                    peers[0],
                    source,
                    "rid",
                    RtpTransceiverDirection::SendOnly,
                    &rids
                )
                .unwrap_err()
                .kind,
            PeerErrorKind::InvalidParameter
        );
    }
    assert!(session.transceivers(peers[0]).unwrap().is_empty());
    let transceiver = session
        .publish_video(
            peers[0],
            source,
            "rid",
            RtpTransceiverDirection::SendOnly,
            &["f".into(), "h".into()],
        )
        .unwrap();
    let sender = session.sender(transceiver).unwrap();
    let mut snapshot = session.get_sender_parameters(sender).unwrap();
    let mut encodings = snapshot.encodings();
    let rids = |encodings: &[pulsebeam_webrtc_sys::RtpEncodingParameters]| {
        encodings
            .iter()
            .map(|entry| entry.rid_bytes())
            .collect::<Vec<_>>()
    };
    assert_eq!(rids(&encodings), [*b"f", *b"h"]);
    assert!(encodings.iter().all(|entry| entry.active()));
    encodings[0].set_scale_resolution_down_by(Some(8.0));
    encodings[1].set_scale_resolution_down_by(Some(4.0));
    snapshot.set_encodings(&encodings);
    session.set_sender_parameters(sender, &snapshot).unwrap();
    assert_eq!(session.transceivers(peers[0]).unwrap(), [transceiver]);
    let mut call = Call::default();
    call.offer(&mut session, peers);
    let mut answer = call.answer(&mut session, peers, |_| {});
    // Model an SFU accepting both offered RIDs in its answer.
    answer
        .sdp
        .push_str("a=rid:f recv\r\na=rid:h recv\r\na=simulcast:recv f;h\r\n");
    call.connect(&mut session, peers, answer);
    let receiver = call.video.unwrap();
    session.attach_encoded_video(receiver).unwrap();
    let negotiated = session.get_sender_parameters(sender).unwrap().encodings();
    assert_eq!(rids(&negotiated), [*b"f", *b"h"]);
    let mut ssrcs = std::collections::HashSet::new();
    for index in 0..12 {
        let timestamp = session.clock_timestamp().unwrap().microseconds().unwrap();
        let frame = VideoFrame::i420(640, 360, synthetic_i420(640, 360), timestamp, index).unwrap();
        session.push_raw_video(source, &frame).unwrap();
        let next = Instant::now() + Duration::from_micros(33_333);
        while ssrcs.len() < 2 && Instant::now() < next {
            call.drain(&mut session, peers);
            while let Some(packet) = session.try_video_frame(receiver).unwrap() {
                ssrcs.insert(packet.ssrc);
            }
            thread::yield_now();
        }
        if ssrcs.len() == 2 {
            break;
        }
    }
    assert!(!ssrcs.is_empty());
    let operation = session.request_stats(peers[0]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let snapshot = loop {
        if let Some(SessionEvent::Stats(stats)) = session.try_peer_event(peers[0]).unwrap()
            && stats.operation_id == operation
        {
            break stats;
        }
        assert!(Instant::now() < deadline, "sender stats missing");
        thread::yield_now();
    };
    let records = snapshot.records();
    let outgoing = records
        .iter()
        .filter_map(|record| match record {
            PeerStatsRecord::OutboundRtp(stats)
                if stats.kind.as_deref() == Some(b"video".as_slice()) =>
            {
                Some((stats.rid.as_deref(), stats.ssrc, stats.packets_sent))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        outgoing
            .iter()
            .filter_map(|(rid, _, _)| *rid)
            .collect::<std::collections::HashSet<_>>(),
        std::collections::HashSet::from([b"f".as_slice(), b"h".as_slice()]),
        "each simulcast RID needs an outbound stream: {outgoing:?}"
    );
    assert_eq!(
        outgoing
            .iter()
            .filter_map(|(_, ssrc, _)| *ssrc)
            .collect::<std::collections::HashSet<_>>()
            .len(),
        2,
        "simulcast layers must use distinct SSRCs: {outgoing:?}"
    );
    assert!(
        outgoing
            .iter()
            .all(|(_, _, packets)| packets.unwrap_or(0) > 0),
        "both layers must send RTP: {outgoing:?}"
    );
    session.close_media_sink(receiver).unwrap();
}
fn synthetic_i420(width: u32, height: u32) -> Vec<u8> {
    let len = (width * height + 2 * width.div_ceil(2) * height.div_ceil(2)) as usize;
    (0..len).map(|index| index as u8).collect()
}
