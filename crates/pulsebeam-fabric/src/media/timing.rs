//! Qualification of capture timing against an admitted media position.

use pulsebeam_clock::{deadline::Timing, time::ClockRate};
use pulsebeam_core::fabric::Profile;

#[derive(Clone, Copy, Debug)]
pub struct WindowTiming {
    pub position: u64,
    pub capture: Timing,
}

impl WindowTiming {
    pub fn capture_for(self, profile: Profile, position: u64, timestamp: u32) -> Option<Timing> {
        if self.position != position {
            return None;
        }
        let rate = match profile {
            Profile::Opus => ClockRate::OPUS,
            Profile::Av1 | Profile::H264 | Profile::Vp8 | Profile::Vp9 => ClockRate::VIDEO,
            Profile::Data => return None,
        };
        (rate.timestamp(self.capture.instant).ok()?.0 == timestamp).then_some(self.capture)
    }
}
