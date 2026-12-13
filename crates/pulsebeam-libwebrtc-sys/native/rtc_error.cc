#include "pulsebeam-webrtc-sys/native/rtc_error.h"
#include "pulsebeam-webrtc-sys/src/lib.rs.h"
#include <string_view>

namespace pulsebeam::webrtc_sys {
FfiRtcError rtc_error_fields(const NativeRtcError& error) noexcept {
  FfiRtcError out;
  out.kind = static_cast<std::int32_t>(error.value().type());
  out.detail = static_cast<std::int32_t>(error.value().error_detail());
  for (unsigned char byte : std::string_view(error.value().message())) {
    out.message_bytes.push_back(byte);
  }
  out.has_sctp_cause_code = error.value().sctp_cause_code().has_value();
  out.sctp_cause_code = error.value().sctp_cause_code().value_or(0);
  return out;
}
}  // namespace pulsebeam::webrtc_sys
