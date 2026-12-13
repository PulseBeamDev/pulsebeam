#pragma once
#include "rust/cxx.h"
#include <cstdint>
namespace webrtc {
class RtpPacketInfo;
class RtpPacketInfos;
class ColorSpace;
class VideoPlayoutDelay;
class Timestamp;
} // namespace webrtc
namespace pulsebeam::webrtc_sys {
struct FfiMediaPlayoutDelay;
struct FfiMediaHdrMetadata;
struct FfiMediaColorSpace;
struct FfiRtpReceivedPacketInfo;

std::int64_t MediaTimestampBits(webrtc::Timestamp) noexcept;
webrtc::ColorSpace MediaColorFromFfi(const FfiMediaColorSpace &) noexcept;
FfiMediaColorSpace MediaColorToFfi(const webrtc::ColorSpace &) noexcept;
webrtc::VideoPlayoutDelay
MediaPlayoutFromFfi(const FfiMediaPlayoutDelay &) noexcept;
FfiMediaPlayoutDelay
MediaPlayoutToFfi(const webrtc::VideoPlayoutDelay &) noexcept;

// Reusable lossless native value conversion for owning media products.
webrtc::RtpPacketInfo
MediaPacketInfoFromFfi(const FfiRtpReceivedPacketInfo &) noexcept;
FfiRtpReceivedPacketInfo
MediaPacketInfoToFfi(const webrtc::RtpPacketInfo &) noexcept;
webrtc::RtpPacketInfos MediaPacketInfosFromFfi(
    rust::Slice<const FfiRtpReceivedPacketInfo>) noexcept;
rust::Vec<FfiRtpReceivedPacketInfo>
MediaPacketInfosToFfi(const webrtc::RtpPacketInfos &) noexcept;

FfiMediaPlayoutDelay media_playout_delay_new(std::int64_t,
                                             std::int64_t) noexcept;
bool media_playout_delay_set(FfiMediaPlayoutDelay &, std::int64_t,
                             std::int64_t) noexcept;
bool media_hdr_validate(const FfiMediaHdrMetadata &) noexcept;
rust::String media_color_space_string(const FfiMediaColorSpace &) noexcept;
bool media_color_space_set(FfiMediaColorSpace &, std::uint8_t,
                           std::uint8_t) noexcept;
} // namespace pulsebeam::webrtc_sys
