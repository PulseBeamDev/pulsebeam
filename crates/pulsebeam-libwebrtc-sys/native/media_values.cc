#include "pulsebeam-webrtc-sys/native/media_values.h"
#include <algorithm>
#include <limits>
#include <iterator>
#include <optional>
#include <string>
#include <utility>
#include <vector>
#include "api/rtp_headers.h"
#include "api/rtp_packet_info.h"
#include "api/rtp_packet_infos.h"
#include "api/units/time_delta.h"
#include "api/units/timestamp.h"
#include "api/video/color_space.h"
#include "api/video/hdr_metadata.h"
#include "pulsebeam-webrtc-sys/src/lib.rs.h"

namespace pulsebeam::webrtc_sys {
namespace {
constexpr auto kMinus = std::numeric_limits<std::int64_t>::min();
constexpr auto kPlus = std::numeric_limits<std::int64_t>::max();
webrtc::Timestamp Timestamp(std::int64_t us) {
  return us == kMinus ? webrtc::Timestamp::MinusInfinity() :
         us == kPlus ? webrtc::Timestamp::PlusInfinity() : webrtc::Timestamp::Micros(us);
}
webrtc::TimeDelta Delta(std::int64_t us) {
  return us == kMinus ? webrtc::TimeDelta::MinusInfinity() :
         us == kPlus ? webrtc::TimeDelta::PlusInfinity() : webrtc::TimeDelta::Micros(us);
}
template <typename T> std::int64_t Bits(T value) {
  return value.IsMinusInfinity() ? kMinus : value.IsPlusInfinity() ? kPlus : value.us();
}
webrtc::AbsoluteCaptureTime Capture(const FfiAbsoluteCaptureTime& value) {
  webrtc::AbsoluteCaptureTime result;
  result.absolute_capture_timestamp = value.absolute_capture_timestamp;
  if (value.has_estimated_capture_clock_offset)
    result.estimated_capture_clock_offset = value.estimated_capture_clock_offset;
  return result;
}
FfiAbsoluteCaptureTime Capture(const webrtc::AbsoluteCaptureTime& value) {
  FfiAbsoluteCaptureTime result{};
  result.absolute_capture_timestamp = value.absolute_capture_timestamp;
  result.has_estimated_capture_clock_offset = value.estimated_capture_clock_offset.has_value();
  result.estimated_capture_clock_offset = value.estimated_capture_clock_offset.value_or(0);
  return result;
}
webrtc::HdrMetadata Hdr(const FfiMediaHdrMetadata& value) {
  webrtc::HdrMetadata result;
  auto& m = result.mastering_metadata;
  m.primary_r.x = value.primary_r_x; m.primary_r.y = value.primary_r_y;
  m.primary_g.x = value.primary_g_x; m.primary_g.y = value.primary_g_y;
  m.primary_b.x = value.primary_b_x; m.primary_b.y = value.primary_b_y;
  m.white_point.x = value.white_point_x; m.white_point.y = value.white_point_y;
  m.luminance_max = value.luminance_max; m.luminance_min = value.luminance_min;
  result.max_content_light_level = value.max_content_light_level;
  result.max_frame_average_light_level = value.max_frame_average_light_level;
  return result;
}
FfiMediaHdrMetadata Hdr(const webrtc::HdrMetadata& value) {
  FfiMediaHdrMetadata result{};
  const auto& m = value.mastering_metadata;
  result.primary_r_x = m.primary_r.x; result.primary_r_y = m.primary_r.y;
  result.primary_g_x = m.primary_g.x; result.primary_g_y = m.primary_g.y;
  result.primary_b_x = m.primary_b.x; result.primary_b_y = m.primary_b.y;
  result.white_point_x = m.white_point.x; result.white_point_y = m.white_point.y;
  result.luminance_max = m.luminance_max; result.luminance_min = m.luminance_min;
  result.max_content_light_level = value.max_content_light_level;
  result.max_frame_average_light_level = value.max_frame_average_light_level;
  return result;
}
webrtc::ColorSpace Color(const FfiMediaColorSpace& value) {
  const auto hdr = Hdr(value.hdr_metadata);
  // These scoped enums have fixed uint8/int underlying types. Unlike the
  // unscoped VideoRotation enum, unnamed raw values are safely representable.
  return webrtc::ColorSpace(static_cast<webrtc::ColorSpace::PrimaryID>(value.primaries),
      static_cast<webrtc::ColorSpace::TransferID>(value.transfer),
      static_cast<webrtc::ColorSpace::MatrixID>(value.matrix),
      static_cast<webrtc::ColorSpace::RangeID>(value.range),
      static_cast<webrtc::ColorSpace::ChromaSiting>(value.chroma_siting_horizontal),
      static_cast<webrtc::ColorSpace::ChromaSiting>(value.chroma_siting_vertical),
      value.has_hdr_metadata ? &hdr : nullptr);
}
FfiMediaColorSpace Color(const webrtc::ColorSpace& value) {
  FfiMediaColorSpace result{};
  result.primaries = static_cast<std::uint8_t>(value.primaries());
  result.transfer = static_cast<std::uint8_t>(value.transfer());
  result.matrix = static_cast<std::uint8_t>(value.matrix());
  result.range = static_cast<std::int32_t>(value.range());
  result.chroma_siting_horizontal = static_cast<std::int32_t>(value.chroma_siting_horizontal());
  result.chroma_siting_vertical = static_cast<std::int32_t>(value.chroma_siting_vertical());
  result.has_hdr_metadata = value.hdr_metadata() != nullptr;
  if (result.has_hdr_metadata) result.hdr_metadata = Hdr(*value.hdr_metadata());
  return result;
}
FfiMediaPlayoutDelay Playout(const webrtc::VideoPlayoutDelay& value) {
  FfiMediaPlayoutDelay result{};
  result.minimum_us = Bits(value.min()); result.maximum_us = Bits(value.max());
  return result;
}
webrtc::VideoPlayoutDelay Playout(const FfiMediaPlayoutDelay& value) {
  return webrtc::VideoPlayoutDelay(Delta(value.minimum_us), Delta(value.maximum_us));
}
}  // namespace

std::int64_t MediaTimestampBits(webrtc::Timestamp value) noexcept { return Bits(value); }
webrtc::ColorSpace MediaColorFromFfi(const FfiMediaColorSpace& value) noexcept { return Color(value); }
FfiMediaColorSpace MediaColorToFfi(const webrtc::ColorSpace& value) noexcept { return Color(value); }
webrtc::VideoPlayoutDelay MediaPlayoutFromFfi(const FfiMediaPlayoutDelay& value) noexcept { return Playout(value); }
FfiMediaPlayoutDelay MediaPlayoutToFfi(const webrtc::VideoPlayoutDelay& value) noexcept { return Playout(value); }

FfiMediaPlayoutDelay media_playout_delay_new(std::int64_t min, std::int64_t max) noexcept {
  return Playout(webrtc::VideoPlayoutDelay(Delta(min), Delta(max)));
}
bool media_playout_delay_set(FfiMediaPlayoutDelay& value, std::int64_t min, std::int64_t max) noexcept {
  auto native = Playout(value);
  if (!native.Set(Delta(min), Delta(max))) return false;
  value = Playout(native);
  return true;
}
bool media_hdr_validate(const FfiMediaHdrMetadata& value) noexcept { return Hdr(value).Validate(); }
rust::String media_color_space_string(const FfiMediaColorSpace& value) noexcept {
  return rust::String(Color(value).AsString());
}
bool media_color_space_set(FfiMediaColorSpace& value, std::uint8_t field, std::uint8_t candidate) noexcept {
  auto native = Color(value);
  bool accepted = false;
  switch (field) {
    case 0: accepted = native.set_primaries_from_uint8(candidate); break;
    case 1: accepted = native.set_transfer_from_uint8(candidate); break;
    case 2: accepted = native.set_matrix_from_uint8(candidate); break;
    case 3: accepted = native.set_range_from_uint8(candidate); break;
    case 4: accepted = native.set_chroma_siting_horizontal_from_uint8(candidate); break;
    case 5: accepted = native.set_chroma_siting_vertical_from_uint8(candidate); break;
  }
  if (accepted) value = Color(native);
  return accepted;
}
webrtc::RtpPacketInfo MediaPacketInfoFromFfi(const FfiRtpReceivedPacketInfo& value) noexcept {
  webrtc::RtpPacketInfo result(value.ssrc, std::vector<std::uint32_t>(value.csrcs.begin(), value.csrcs.end()),
      value.rtp_timestamp, Timestamp(value.receive_time_us));
  result.set_sequence_number(value.sequence_number);
  if (value.has_audio_level) result.set_audio_level(value.audio_level);
  if (value.has_absolute_capture_time) result.set_absolute_capture_time(Capture(value.absolute_capture_time));
  if (value.has_local_capture_clock_offset) result.set_local_capture_clock_offset(Delta(value.local_capture_clock_offset_us));
  return result;
}
FfiRtpReceivedPacketInfo MediaPacketInfoToFfi(const webrtc::RtpPacketInfo& value) noexcept {
  FfiRtpReceivedPacketInfo result{};
  result.sequence_number = value.sequence_number(); result.ssrc = value.ssrc();
  for (auto csrc : value.csrcs()) result.csrcs.push_back(csrc);
  result.rtp_timestamp = value.rtp_timestamp(); result.receive_time_us = Bits(value.receive_time());
  result.has_audio_level = value.audio_level().has_value(); result.audio_level = value.audio_level().value_or(0);
  result.has_absolute_capture_time = value.absolute_capture_time().has_value();
  if (value.absolute_capture_time()) result.absolute_capture_time = Capture(*value.absolute_capture_time());
  result.has_local_capture_clock_offset = value.local_capture_clock_offset().has_value();
  if (value.local_capture_clock_offset()) result.local_capture_clock_offset_us = Bits(*value.local_capture_clock_offset());
  return result;
}
webrtc::RtpPacketInfos MediaPacketInfosFromFfi(rust::Slice<const FfiRtpReceivedPacketInfo> value) noexcept {
  std::vector<webrtc::RtpPacketInfo> entries;
  entries.reserve(value.size());
  for (const auto& entry : value) entries.push_back(MediaPacketInfoFromFfi(entry));
  return webrtc::RtpPacketInfos(std::move(entries));
}
rust::Vec<FfiRtpReceivedPacketInfo> MediaPacketInfosToFfi(const webrtc::RtpPacketInfos& value) noexcept {
  rust::Vec<FfiRtpReceivedPacketInfo> entries;
  entries.reserve(value.size());
  for (const auto& entry : value) entries.push_back(MediaPacketInfoToFfi(entry));
  return entries;
}
}  // namespace pulsebeam::webrtc_sys
