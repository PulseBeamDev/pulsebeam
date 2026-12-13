#include "pulsebeam-webrtc-sys/native/raw_video_frame.h"
#include "pulsebeam-webrtc-sys/src/lib.rs.h"

#include <limits>
#include <span>

#include "api/video/i420_buffer.h"
#include "common_video/libyuv/include/webrtc_libyuv.h"

namespace pulsebeam::webrtc_sys {

std::size_t video_source_i420_allocation_size(std::uint32_t width,
                                             std::uint32_t height) noexcept {
  static_assert(std::numeric_limits<int>::max() == INT32_MAX);
  if (width == 0 || height == 0 || width > INT32_MAX || height > INT32_MAX) return 0;
  // I420Buffer::I420DataSize narrows this exact packed allocation to int.
  // Widen first. For int32 dimensions the products and sum fit uint64_t.
  const std::uint64_t w = width, h = height;
  const auto size = w * h + 2 * ((w + 1) / 2) * ((h + 1) / 2);
  if (size > INT32_MAX) return 0;
  // This bound also proves width+1 and height+1 in the SDK constructors
  // cannot overflow int, including their odd-dimension chroma rounding.
  return static_cast<std::size_t>(size);
}

std::unique_ptr<NativeVideoFrame> video_frame_from_i420(
    FfiVideoFrameInfo info, rust::Slice<const std::uint8_t> data) noexcept {
  const auto size = video_source_i420_allocation_size(info.width, info.height);
  if (!size || data.size() != size || info.timestamp_us == INT64_MIN ||
      info.timestamp_us == INT64_MAX || info.rotation > 270 || info.rotation % 90)
    return nullptr;
  const int w = info.width, h = info.height;
  const int cw = (w + 1) / 2;
  const std::span<const std::uint8_t> pixels(data.data(), data.size());
  const auto u = pixels.subspan(w * h);
  const auto v = u.subspan(cw * ((h + 1) / 2));
  auto buffer = webrtc::I420Buffer::Copy(w, h, pixels.data(), w, u.data(), cw, v.data(), cw);
  return std::make_unique<NativeVideoFrame>(
      webrtc::VideoFrame::Builder()
          .set_video_frame_buffer(std::move(buffer))
          .set_timestamp_us(info.timestamp_us)
          .set_rtp_timestamp(info.rtp_timestamp)
          .set_rotation(static_cast<webrtc::VideoRotation>(info.rotation))
          .build());
}

FfiVideoFrameInfo video_frame_info(const NativeVideoFrame& frame) noexcept {
  const auto& f = frame.value;
  return {static_cast<std::uint32_t>(f.width()), static_cast<std::uint32_t>(f.height()),
          f.timestamp_us(), f.rtp_timestamp(), static_cast<std::uint16_t>(f.rotation())};
}

bool video_frame_copy_i420(const NativeVideoFrame& frame, rust::Slice<std::uint8_t> out) noexcept {
  const auto& f = frame.value;
  if (out.empty() || out.size() != video_source_i420_allocation_size(f.width(), f.height()))
    return false;
  return webrtc::ExtractBuffer(f, out.size(), out.data()) == static_cast<int>(out.size());
}

namespace {
const webrtc::PlanarYuvBuffer* Planar(const webrtc::VideoFrameBuffer& buffer) {
  using T = webrtc::VideoFrameBuffer::Type;
  switch (buffer.type()) {
    case T::kI420: case T::kI420A: return buffer.GetI420();
    case T::kI422: return buffer.GetI422();
    case T::kI444: return buffer.GetI444();
    case T::kI010: return buffer.GetI010();
    case T::kI210: return buffer.GetI210();
    case T::kI410: return buffer.GetI410();
    default: return nullptr;
  }
}
}  // namespace

std::size_t raw_buffer_queue_bytes(const webrtc::VideoFrameBuffer& b, std::size_t limit) noexcept {
  if (b.width() <= 0 || b.height() <= 0) return limit + 1;
  std::uint64_t total = 0;
  auto add = [&](std::int32_t stride, std::int32_t rows, std::uint32_t bytes = 1) {
    if (stride < 0 || rows < 0) return false;
    const auto size = static_cast<std::uint64_t>(stride) * rows * bytes;
    if (size > limit - total) return false;
    total += size; return true;
  };
  using T = webrtc::VideoFrameBuffer::Type;
  if (b.type() == T::kNative) {
    // Opaque storage has no accessible allocation size. Charge packed geometry.
    const auto size = video_source_i420_allocation_size(b.width(), b.height());
    return size && size <= limit ? size : limit + 1;
  }
  if (b.type() == T::kNV12) {
    const auto* nv12 = b.GetNV12();
    if (!add(nv12->StrideY(), b.height()) || !add(nv12->StrideUV(), nv12->ChromaHeight()))
      return limit + 1;
  } else {
    const auto* p = Planar(b);
    const auto bytes = (b.type() == T::kI010 || b.type() == T::kI210 || b.type() == T::kI410) ? 2 : 1;
    if (!p || !add(p->StrideY(), b.height(), bytes) ||
        !add(p->StrideU(), p->ChromaHeight(), bytes) ||
        !add(p->StrideV(), p->ChromaHeight(), bytes)) return limit + 1;
    if (b.type() == T::kI420A && b.GetI420A()->DataA() &&
        !add(b.GetI420A()->StrideA(), b.height())) return limit + 1;
  }
  return total;
}

}  // namespace pulsebeam::webrtc_sys
