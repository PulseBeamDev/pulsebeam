#pragma once
#include "rust/cxx.h"
#include <cstdint>
namespace webrtc {
class ColorSpace;
class Timestamp;
} // namespace webrtc
namespace pulsebeam::webrtc_sys {
struct FfiMediaHdrMetadata;
struct FfiMediaColorSpace;

std::int64_t MediaTimestampBits(webrtc::Timestamp) noexcept;
FfiMediaColorSpace MediaColorToFfi(const webrtc::ColorSpace &) noexcept;
bool media_hdr_validate(const FfiMediaHdrMetadata &) noexcept;
rust::String media_color_space_string(const FfiMediaColorSpace &) noexcept;
bool media_color_space_set(FfiMediaColorSpace &, std::uint8_t,
                           std::uint8_t) noexcept;
} // namespace pulsebeam::webrtc_sys
