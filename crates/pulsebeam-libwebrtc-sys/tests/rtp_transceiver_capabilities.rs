//! Direct owning SDK capability installation.

#[path = "support/native_wake.rs"]
mod native_wake;

use native_wake::wait_for_readiness;
use pulsebeam_webrtc_sys::*;
use std::{
    thread,
    time::{Duration, Instant},
};

fn finish_offer(
    session: &mut Session,
    peer: SessionPeerId,
    operation: OperationId,
) -> SessionDescription {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        while let Some(event) = session.try_peer_event(peer).unwrap() {
            if let SessionEvent::OperationComplete(done) = event
                && done.operation_id == operation
            {
                return done.result.unwrap().unwrap();
            }
        }
        wait_for_readiness(
            session,
            || deadline,
            "native capability offer did not complete",
        );
    }
}

#[test]
fn codec_preferences_survive_refused_replacement_and_migration() {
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
            "capability-values",
            RtpTransceiverDirection::SendOnly,
        )
        .unwrap();
    assert_eq!(
        session.transceiver_media_type(transceiver).unwrap(),
        MediaType::Audio
    );
    assert!(!session.transceiver_stopping(transceiver).unwrap());
    assert!(!session.transceiver_receptive(transceiver).unwrap());
    assert_eq!(session.fired_direction(transceiver).unwrap(), None);
    assert_eq!(
        session.direction_value(transceiver).unwrap(),
        RtpTransceiverDirectionValue::SendOnly
    );
    assert_eq!(session.current_direction_value(transceiver).unwrap(), None);
    assert!(matches!(
        session.set_direction_value(transceiver, RtpTransceiverDirectionValue::Other(i32::MIN)),
        Err(RtpTransceiverOperationError::UnsafeDirection(i32::MIN)),
    ));
    assert_eq!(
        session.direction_value(transceiver).unwrap(),
        RtpTransceiverDirectionValue::SendOnly
    );
    let RtpTransceiverOperationError::Native(error) = session
        .set_direction_value(transceiver, RtpTransceiverDirectionValue::Other(4))
        .unwrap_err()
    else {
        panic!("Stopped must reach SDK policy validation");
    };
    assert_eq!(error.kind(), RtcErrorType::InvalidParameter);
    assert_eq!(
        error.message_bytes(),
        b"The set direction 'stopped' is invalid."
    );
    session
        .set_direction_value(transceiver, RtpTransceiverDirectionValue::Inactive)
        .unwrap();
    session
        .set_direction_value(transceiver, RtpTransceiverDirectionValue::Other(1))
        .unwrap();
    assert_eq!(
        session.direction_value(transceiver).unwrap(),
        RtpTransceiverDirectionValue::SendOnly
    );
    session.set_rtp_codec_preferences(transceiver, &[]).unwrap();
    let codec = session
        .get_rtp_sender_capabilities(MediaType::Audio)
        .unwrap()
        .codecs()
        .into_iter()
        .find(|codec| codec.name_bytes() == b"opus")
        .unwrap();
    session
        .set_rtp_codec_preferences(transceiver, &[codec])
        .unwrap();
    let video = session
        .get_rtp_sender_capabilities(MediaType::Video)
        .unwrap()
        .codecs();
    assert!(!video.is_empty());
    let RtpCapabilityInstallError::Native(error) = session
        .set_rtp_codec_preferences(transceiver, &video)
        .unwrap_err()
    else {
        panic!("expected SDK rejection");
    };
    assert_eq!(error.kind(), RtcErrorType::InvalidModification);
    assert!(!error.message_bytes().is_empty());
    let mut session = thread::spawn(move || {
        let mut session = session;
        assert_eq!(
            session.transceiver_media_type(transceiver).unwrap(),
            MediaType::Audio
        );
        assert!(!session.transceiver_stopping(transceiver).unwrap());
        assert!(!session.transceiver_receptive(transceiver).unwrap());
        assert_eq!(session.fired_direction(transceiver).unwrap(), None);
        assert_eq!(
            session.direction_value(transceiver).unwrap(),
            RtpTransceiverDirectionValue::SendOnly
        );
        assert_eq!(session.current_direction_value(transceiver).unwrap(), None);
        let operation = session.create_offer(peer).unwrap();
        let offer = finish_offer(&mut session, peer, operation);
        assert!(offer.sdp.to_ascii_lowercase().contains("opus/48000"));
        session
    })
    .join()
    .unwrap();
    // Public stop is idempotent and native direction errors remain owning SDK errors.
    session.stop_standard(transceiver).unwrap();
    session.stop_standard(transceiver).unwrap();
    assert!(session.transceiver_stopping(transceiver).unwrap());
    assert_eq!(
        session.direction_value(transceiver).unwrap(),
        RtpTransceiverDirectionValue::Stopped
    );
    let RtpTransceiverOperationError::Native(error) = session
        .set_direction_value(transceiver, RtpTransceiverDirectionValue::SendOnly)
        .unwrap_err()
    else {
        panic!("stopping-transceiver direction failure must come from SDK");
    };
    assert_eq!(error.kind(), RtcErrorType::InvalidState);
    // Teardown on another caller thread keeps SDK metadata independent.
    session.close_peer(peer).unwrap();
    assert!(session.transceiver_stopped(transceiver).unwrap());
    assert!(session.transceiver_stopping(transceiver).unwrap());
    assert_eq!(
        session.direction_value(transceiver).unwrap(),
        RtpTransceiverDirectionValue::Stopped
    );
    assert_eq!(
        session.current_direction_value(transceiver).unwrap(),
        Some(RtpTransceiverDirectionValue::Stopped)
    );
    assert!(matches!(
        session.set_rtp_codec_preferences(transceiver, &[]),
        Err(RtpCapabilityInstallError::Binding(PeerError {
            kind: PeerErrorKind::Closed,
            ..
        }))
    ));
    session.shutdown().unwrap();
}
