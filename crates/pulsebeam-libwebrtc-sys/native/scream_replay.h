#pragma once
#include "rust/cxx.h"

namespace pulsebeam::webrtc_sys {
class NativeEnvironment;
class NativeManualClock;
struct ReplayStep;
struct ReplayBudget;

rust::Vec<ReplayBudget> replay_bwe(const NativeEnvironment&, const NativeManualClock&,
                                   rust::Slice<const ReplayStep>) noexcept;
}  // namespace pulsebeam::webrtc_sys
