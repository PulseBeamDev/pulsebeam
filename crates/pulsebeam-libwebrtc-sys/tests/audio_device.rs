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
    session.shutdown().unwrap();
    assert_eq!(
        session.audio_devices(true).unwrap_err().kind,
        PeerErrorKind::Closed
    );
}
