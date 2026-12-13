use pulsebeam_webrtc_sys::*;
#[test]
fn selected_stock_factories_survive_session_migration() {
    let encoder = VideoEncoderFactoryHandle::builtin().unwrap();
    let decoder = VideoDecoderFactoryHandle::builtin_vp8().unwrap();
    let audio_encoder = AudioEncoderFactory::builtin().unwrap();
    let audio_decoder = AudioDecoderFactory::builtin().unwrap();
    let mut session = Session::builder(SessionConfig::default())
        .video_encoder_factory(&encoder)
        .video_decoder_factory(&decoder)
        .audio_encoder_factory(&audio_encoder)
        .audio_decoder_factory(&audio_decoder)
        .build()
        .unwrap();
    drop(encoder);
    drop(decoder);
    drop(audio_encoder);
    drop(audio_decoder);
    let peer = session.create_peer(PeerConfiguration::default()).unwrap();
    std::thread::spawn(move || {
        let capabilities = session
            .get_rtp_sender_capabilities(MediaType::Video)
            .unwrap();
        assert!(
            capabilities
                .iter()
                .any(|codec| codec.name_bytes() == b"VP8")
        );
        let receive = session
            .get_rtp_receiver_capabilities(MediaType::Video)
            .unwrap();
        assert!(receive.iter().any(|codec| codec.name_bytes() == b"VP8"));
        // Explicit stock audio selection must not silently substitute the Opus
        // carrier required by this separate compressed-input convenience.
        assert_eq!(
            session.create_opus_source(1).unwrap_err().kind,
            PeerErrorKind::UnsupportedOperation
        );
        session.close_peer(peer).unwrap();
        session.shutdown().unwrap();
        drop(session);
        assert!(!capabilities.is_empty());
    })
    .join()
    .unwrap();
}
#[test]
fn absent_audio_choice_selects_stock_pcm_and_conflicting_input_is_rejected() {
    let mut session = Session::new(SessionConfig::default()).unwrap();
    assert!(session.create_pcm_source().is_ok());
    assert!(session.create_opus_source(1).is_err());
    session.shutdown().unwrap();
    drop(session);
    let encoder = VideoEncoderFactoryHandle::builtin().unwrap();
    let result = Session::builder(SessionConfig {
        video_format: Some(VideoCodecFormat {
            name: "VP8".into(),
            parameters: vec![],
            scalability_modes: vec![],
        }),
    })
    .video_encoder_factory(&encoder)
    .build();
    assert!(matches!(
        result,
        Err(PeerError {
            kind: PeerErrorKind::InvalidParameter,
            ..
        })
    ));
}
