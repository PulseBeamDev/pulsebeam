use pulsebeam_webrtc_sys::{AudioProcessingConfig, GainControl, NoiseSuppression, Session};

#[test]
fn upstream_audio_processing_choices_can_be_constructed_headlessly() {
    for suppression in [
        NoiseSuppression::Off,
        NoiseSuppression::Low,
        NoiseSuppression::Moderate,
        NoiseSuppression::High,
        NoiseSuppression::VeryHigh,
    ] {
        for gain in [
            GainControl::Off,
            GainControl::AdaptiveAnalog,
            GainControl::AdaptiveDigital,
            GainControl::FixedDigital,
            GainControl::AdaptiveDigitalV2,
        ] {
            let _session = Session::builder(Default::default())
                .audio_processing(AudioProcessingConfig {
                    echo_cancellation: true,
                    noise_suppression: suppression,
                    gain_control: gain,
                })
                .build()
                .unwrap();
        }
    }
}
