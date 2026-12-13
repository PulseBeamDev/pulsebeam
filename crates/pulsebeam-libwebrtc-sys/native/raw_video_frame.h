#pragma once

#include <cstddef>
#include <cstdint>
#include <memory>
#include <utility>

#include "api/video/video_frame.h"
#include "rust/cxx.h"

namespace pulsebeam::webrtc_sys {
struct FfiVideoFrameInfo;

class NativeVideoFrame final {
 public:
  explicit NativeVideoFrame(webrtc::VideoFrame frame) : value(std::move(frame)) {}
  const webrtc::VideoFrame value;
};

std::size_t raw_buffer_queue_bytes(const webrtc::VideoFrameBuffer&, std::size_t limit) noexcept;
std::size_t video_source_i420_allocation_size(std::uint32_t width, std::uint32_t height) noexcept;
std::unique_ptr<NativeVideoFrame> video_frame_from_i420(
    FfiVideoFrameInfo, rust::Slice<const std::uint8_t>) noexcept;
FfiVideoFrameInfo video_frame_info(const NativeVideoFrame&) noexcept;
bool video_frame_copy_i420(const NativeVideoFrame&, rust::Slice<std::uint8_t>) noexcept;

}  // namespace pulsebeam::webrtc_sys
