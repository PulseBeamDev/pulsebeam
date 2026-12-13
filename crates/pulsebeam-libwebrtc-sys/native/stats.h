#pragma once

#include <cstdint>
#include <utility>
#include "api/stats/rtc_stats_report.h"
#include "rust/cxx.h"

namespace pulsebeam::webrtc_sys {
struct FfiStatsRecord;

class NativeRtcStatsReport final {
 public:
  explicit NativeRtcStatsReport(webrtc::scoped_refptr<const webrtc::RTCStatsReport> report)
      : value(std::move(report)) {}
  const webrtc::scoped_refptr<const webrtc::RTCStatsReport> value;
};

bool rtc_stats_report_json(const NativeRtcStatsReport&, rust::Vec<std::uint8_t>&) noexcept;
rust::Vec<FfiStatsRecord> rtc_stats_records(const NativeRtcStatsReport&) noexcept;
}  // namespace pulsebeam::webrtc_sys
