#pragma once

#include <cstdint>
#include <functional>
#include <memory>

#include "api/environment/environment.h"
#include "api/rtc_event_log/rtc_event.h"
#include "api/rtc_event_log/rtc_event_log.h"
#include "api/rtc_event_log/rtc_event_log_factory_interface.h"
#include "rust/cxx.h"

namespace pulsebeam::webrtc_sys {
struct FfiRtcEventPayload;
using NativeRtcEvent = webrtc::RtcEvent;
struct RustRtcEventLog;
struct RustRtcEventLogFactory;
class NativeEnvironment;
FfiRtcEventPayload rtc_event_payload(const NativeRtcEvent& event) noexcept;
std::uint32_t rtc_event_kind(const NativeRtcEvent& event) noexcept;
std::int64_t rtc_event_timestamp_us(const NativeRtcEvent& event) noexcept;

class NativeRtcEventLogFactory final {
 public:
  explicit NativeRtcEventLogFactory(rust::Box<RustRtcEventLogFactory> factory) noexcept;
  ~NativeRtcEventLogFactory();
  std::unique_ptr<webrtc::RtcEventLogFactoryInterface> CreateAdapter() const noexcept;
 private:
  std::shared_ptr<rust::Box<RustRtcEventLogFactory>> factory_;
};
std::unique_ptr<NativeRtcEventLogFactory> new_rtc_event_log_factory(rust::Box<RustRtcEventLogFactory> factory) noexcept;

// Environment's leaf takes ownership of the custom logger; it does not borrow
// Rust registration storage or require access to the application actor.
std::unique_ptr<webrtc::RtcEventLog> rtc_event_log_adapter(rust::Box<RustRtcEventLog> logger) noexcept;
std::unique_ptr<NativeEnvironment> rtc_event_log_factory_environment(const webrtc::Environment& environment) noexcept;
}  // namespace pulsebeam::webrtc_sys
