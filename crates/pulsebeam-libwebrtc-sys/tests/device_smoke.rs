#![cfg(all(feature = "native", target_os = "linux"))]

use pulsebeam_webrtc_sys::*;

#[test]
#[ignore = "requires live PulseAudio/PipeWire service; metadata only, no recording or playout"]
fn live_pulse_metadata_uses_the_selected_backend_without_starting_audio() {
    let mut session = Session::builder(SessionConfig::default())
        .native_audio(AudioDeviceLayer::LinuxPulse)
        .build()
        .unwrap();
    let playout = session.audio_devices(false).unwrap().len();
    let recording = session.audio_devices(true).unwrap().len();
    println!("native Pulse metadata: {playout} playout devices, {recording} recording devices");
    session.shutdown().unwrap();
}

#[test]
fn dummy_device_lifetime_is_bound_to_session() {
    let mut session = Session::builder(SessionConfig::default())
        .native_audio(AudioDeviceLayer::Dummy)
        .build()
        .unwrap();
    for recording in [true, false] {
        // The SDK dummy initializes but returns -1 for both device counts.
        assert_eq!(
            session.audio_devices(recording).unwrap_err().kind,
            PeerErrorKind::UnsupportedOperation
        );
        assert_eq!(
            session.select_audio_device(recording, 0).unwrap_err().kind,
            PeerErrorKind::InvalidState
        );
    }
    let peer = session.create_peer(PeerConfiguration::default()).unwrap();
    for recording in [true, false] {
        session
            .set_native_audio_enabled(peer, recording, false)
            .unwrap();
        session
            .set_native_audio_enabled(peer, recording, true)
            .unwrap();
    }
    session.close_peer(peer).unwrap();
    assert_eq!(
        session
            .set_native_audio_enabled(peer, true, false)
            .unwrap_err()
            .kind,
        PeerErrorKind::Closed
    );
    session.shutdown().unwrap();
    assert_eq!(
        session.audio_devices(true).unwrap_err().kind,
        PeerErrorKind::Closed
    );
}

#[test]
fn native_session_without_device_opt_in_rejects_audio_device_calls() {
    let mut session = Session::new(SessionConfig::default()).unwrap();
    assert_eq!(
        session.audio_devices(true).unwrap_err().kind,
        PeerErrorKind::UnsupportedOperation
    );
    let peer = session.create_peer(PeerConfiguration::default()).unwrap();
    assert_eq!(
        session
            .publish_microphone(peer, "mic", RtpTransceiverDirection::SendOnly)
            .err()
            .unwrap()
            .kind,
        PeerErrorKind::UnsupportedOperation
    );
    for recording in [true, false] {
        assert_eq!(
            session
                .set_native_audio_enabled(peer, recording, false)
                .unwrap_err()
                .kind,
            PeerErrorKind::UnsupportedOperation
        );
    }
}

#[test]
#[ignore = "requires a usable camera and desktop; opens a real capture device"]
fn live_camera_and_desktop_use_session_ownership() {
    let mut session = Session::new(SessionConfig::default()).unwrap();
    let mut captured = false;
    'devices: for device in session.camera_devices().unwrap() {
        assert!(!device.id.is_empty());
        assert!(!device.name.is_empty());
        for format in session.camera_formats(&device.id).unwrap() {
            assert!(format.width > 0 && format.height > 0 && format.max_fps > 0);
            let Ok(source) =
                session.open_camera(&device.id, format.width, format.height, format.max_fps)
            else {
                continue;
            };
            let status = session
                .camera_capture_status(source, std::time::Duration::from_secs(3))
                .unwrap();
            assert!(matches!(
                status,
                CameraCaptureStatus::Starting | CameraCaptureStatus::Streaming
            ));
            session.close_source(source).unwrap();
            session.close_source(source).unwrap();
            assert_eq!(
                session
                    .camera_capture_status(source, std::time::Duration::ZERO)
                    .unwrap_err()
                    .kind,
                PeerErrorKind::InvalidParameter
            );
            captured = true;
            break 'devices;
        }
    }
    assert!(captured, "no usable capture device");
    for source in session
        .screen_sources()
        .unwrap()
        .into_iter()
        .chain(session.window_sources().unwrap())
    {
        assert_ne!(source.id, i64::MIN);
    }
    assert!(session.open_screen(i64::MIN).is_err());
    assert!(session.open_window(i64::MIN).is_err());
}
