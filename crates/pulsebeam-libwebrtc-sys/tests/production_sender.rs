use pulsebeam_webrtc_sys::*;

#[test]
fn migrated_sender_observations_use_native_state() {
    let mut session = Session::builder(SessionConfig::default())
        .encoded_audio()
        .build()
        .unwrap();
    let peer = session.create_peer(PeerConfiguration::default()).unwrap();
    let source = session.create_opus_source(1).unwrap();
    let transceiver = session
        .publish_opus(
            peer,
            source,
            "actor-stream-values",
            RtpTransceiverDirection::SendOnly,
        )
        .unwrap();
    let sender = session.sender(transceiver).unwrap();
    let native_id = session.sender_native_id(sender).unwrap();
    assert!(!native_id.is_empty());

    let (mut session, mut initial) = std::thread::spawn(move || {
        assert_eq!(
            session.transceiver_media_type(transceiver).unwrap(),
            MediaType::Audio
        );
        assert_eq!(session.sender_ssrc(sender).unwrap(), 0);
        assert_eq!(session.sender_native_id(sender).unwrap(), native_id);
        let error = session
            .generate_sender_keyframe(sender, &[vec![0xff, 0]])
            .unwrap_err();
        let RtpSenderOperationError::Native(error) = error else {
            panic!("actual audio native error required")
        };
        assert_eq!(error.kind(), RtcErrorType::UnsupportedOperation);
        assert!(!error.message_bytes().is_empty());
        let initial = session.get_sender_parameters(sender).unwrap().encodings();
        assert_eq!(initial, vec![RtpEncodingParameters::default()]);
        (session, initial)
    })
    .join()
    .unwrap();

    initial[0].set_max_bitrate_bps(Some(64_000));
    assert_eq!(
        session.get_sender_parameters(sender).unwrap().encodings()[0].max_bitrate_bps(),
        None
    );
    std::thread::spawn(move || {
        session.shutdown().unwrap();
        assert_eq!(
            session.sender_ssrc(sender).unwrap_err().kind,
            PeerErrorKind::Closed
        );
        drop(session);
        assert_eq!(initial[0].max_bitrate_bps(), Some(64_000));
    })
    .join()
    .unwrap();
}
