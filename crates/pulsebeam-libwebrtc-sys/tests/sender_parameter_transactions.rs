use pulsebeam_webrtc_sys::*;

#[test]
fn native_sender_refuses_stale_and_invalid_updates_without_changing_the_encoding() {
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
            "transactions",
            RtpTransceiverDirection::SendOnly,
        )
        .unwrap();
    let sender = session.sender(transceiver).unwrap();
    let stale = session.get_sender_parameters(sender).unwrap();
    let current = session.get_sender_parameters(sender).unwrap();
    let error = session.set_sender_parameters(sender, &stale).unwrap_err();
    assert!(!error.message.is_empty());
    let initial = current.encodings();
    let mut changed = session.get_sender_parameters(sender).unwrap();
    let mut encodings = changed.encodings();
    encodings[0].set_active(false);
    changed.set_encodings(&encodings);
    session.set_sender_parameters(sender, &changed).unwrap();
    assert!(!session.get_sender_parameters(sender).unwrap().encodings()[0].active());
    let mut invalid = session.get_sender_parameters(sender).unwrap();
    let mut encodings = invalid.encodings();
    // Native validation explicitly rejects a scale below one even before
    // negotiation. A negative max bitrate alone is accepted on that path.
    encodings[0].set_scale_resolution_down_by(Some(0.5));
    invalid.set_encodings(&encodings);
    assert!(session.set_sender_parameters(sender, &invalid).is_err());
    let effective = session.get_sender_parameters(sender).unwrap().encodings();
    assert!(!effective[0].active());
    assert_eq!(
        effective[0].scale_resolution_down_by(),
        initial[0].scale_resolution_down_by()
    );
    session.shutdown().unwrap();
}
