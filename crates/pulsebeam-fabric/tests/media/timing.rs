use pulsebeam_clock::{deadline::Timing, domain::Quality, time::GlobalInstant};
use pulsebeam_core::fabric::Profile;
use pulsebeam_fabric::media::timing::WindowTiming;

#[test]
fn capture_timing_is_exact_to_the_media_position_and_clock() {
    let position = (1 << 32) | 0x7fff;
    let timing = WindowTiming {
        position,
        capture: Timing {
            instant: GlobalInstant::from_nanos(1_000_000_000),
            absolute_uncertainty_ns: None,
            quality: Quality::Degraded,
        },
    };
    assert_eq!(
        timing.capture_for(Profile::Opus, position, 48_000),
        Some(timing.capture),
    );
    assert_eq!(
        timing.capture_for(Profile::Vp9, position, 90_000),
        Some(timing.capture),
    );
    assert_eq!(timing.capture_for(Profile::Opus, 1, 48_000), None);
    assert_eq!(timing.capture_for(Profile::Opus, position, 90_000), None);
    assert_eq!(timing.capture_for(Profile::Data, position, 48_000), None);
}
