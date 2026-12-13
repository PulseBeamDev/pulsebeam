#include "pulsebeam-webrtc-sys/native/media_values.h"
#include <algorithm>
#include <limits>
#include <iterator>
#include <optional>
#include <string>
#include <utility>
#include "api/units/timestamp.h"
#include "api/video/color_space.h"
#include "api/video/hdr_metadata.h"
#include "pulsebeam-webrtc-sys/src/lib.rs.h"

namespace pulsebeam::webrtc_sys {
namespace {
constexpr auto kMinus = std::numeric_limits<std::int64_t>::min();
constexpr auto kPlus = std::numeric_limits<std::int64_t>::max();
template <typename T> std::int64_t Bits(T value) {
  return value.IsMinusInfinity() ? kMinus : value.IsPlusInfinity() ? kPlus : value.us();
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
}  // namespace

std::int64_t MediaTimestampBits(webrtc::Timestamp value) noexcept { return Bits(value); }
FfiMediaColorSpace MediaColorToFfi(const webrtc::ColorSpace& value) noexcept { return Color(value); }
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
}  // namespace pulsebeam::webrtc_sys
