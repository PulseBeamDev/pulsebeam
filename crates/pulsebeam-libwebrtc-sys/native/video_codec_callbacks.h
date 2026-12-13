#pragma once
#include <cstdint>
#include <memory>
#include "api/video_codecs/video_decoder.h"
#include "rust/cxx.h"
namespace pulsebeam::webrtc_sys {
struct RustDecodedImageSink;
class NativeRawVideoFrame;
class NativeDecodedImageSink final {
 public:
  struct State;
  explicit NativeDecodedImageSink(std::shared_ptr<State> state) : state_(std::move(state)) {}
  const std::shared_ptr<State>& state() const { return state_; }
  webrtc::DecodedImageCallback* callback() const noexcept;
 private:
  std::shared_ptr<State> state_;
};
std::unique_ptr<NativeDecodedImageSink> decoded_sink_new(rust::Box<RustDecodedImageSink>) noexcept;
std::unique_ptr<NativeDecodedImageSink> decoded_sink_clone(const NativeDecodedImageSink&) noexcept;
bool decoded_sink_same(const NativeDecodedImageSink&, const NativeDecodedImageSink&) noexcept;
std::int32_t decoded_sink_frame(const NativeDecodedImageSink&, NativeRawVideoFrame&, std::uint8_t, std::int64_t, bool, std::int32_t, bool, std::uint8_t) noexcept;
}  // namespace pulsebeam::webrtc_sys
