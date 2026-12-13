//! Explicit builtin APM processing through the same real PCM Calls.
#[path = "support/managed_pcm.rs"]
mod managed_pcm;

use pulsebeam_webrtc_sys::{AudioProcessingConfig, GainControl};

#[test]
fn stock_pcm_fixed_digital_gain_uses_managed_worker_and_replays() {
    let config = AudioProcessingConfig {
        gain_control: GainControl::FixedDigital,
        ..Default::default()
    };
    managed_pcm::check_replay(Some(&config), "PULSEBEAM_PCM_PROCESSING_TRACE_PATH");
}
