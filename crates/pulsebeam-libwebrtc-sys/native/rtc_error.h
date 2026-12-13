#pragma once
#include <cstdint>
#include <memory>
#include <utility>
#include "api/rtc_error.h"
#include "rust/cxx.h"

namespace pulsebeam::webrtc_sys {
struct FfiRtcError;
class NativeRtcError final {
 public:
  explicit NativeRtcError(webrtc::RTCError value) : value_(std::move(value)) {}
  const webrtc::RTCError& value() const noexcept { return value_; }
 private:
  webrtc::RTCError value_;
};
FfiRtcError rtc_error_fields(const NativeRtcError& error) noexcept;
}  // namespace pulsebeam::webrtc_sys
