#include "pulsebeam-webrtc-sys/native/video_codec_callbacks.h"
#include "pulsebeam-webrtc-sys/native/raw_video_frame.h"
#include "pulsebeam-webrtc-sys/src/lib.rs.h"
#include <mutex>
#include <condition_variable>
namespace pulsebeam::webrtc_sys {
struct NativeDecodedImageSink::State final : webrtc::DecodedImageCallback {
  explicit State(rust::Box<RustDecodedImageSink> provider) : provider(std::move(provider)) {}
  std::int32_t Invoke(webrtc::VideoFrame& frame, std::uint8_t overload, std::int64_t time,
      std::optional<std::int32_t> optional_time, std::optional<std::uint8_t> qp) {
    std::int32_t status = 0;
    auto returned = decoded_sink_provider_invoke(*provider, std::make_unique<NativeRawVideoFrame>(frame), overload,
        time, optional_time.has_value(), optional_time.value_or(0), qp.has_value(), qp.value_or(0), status);
    if (returned) frame = returned->value();
    return status;
  }
  std::int32_t Decoded(webrtc::VideoFrame& frame) override { return Invoke(frame, 0, 0, std::nullopt, std::nullopt); }
  std::int32_t Decoded(webrtc::VideoFrame& frame, std::int64_t time) override { return Invoke(frame, 1, time, std::nullopt, std::nullopt); }
  void Decoded(webrtc::VideoFrame& frame, std::optional<std::int32_t> time, std::optional<std::uint8_t> qp) override { Invoke(frame, 2, 0, time, qp); }
  rust::Box<RustDecodedImageSink> provider;
};
webrtc::DecodedImageCallback* NativeDecodedImageSink::callback() const noexcept { return state_.get(); }
std::unique_ptr<NativeDecodedImageSink> decoded_sink_new(rust::Box<RustDecodedImageSink> provider) noexcept { return std::make_unique<NativeDecodedImageSink>(std::make_shared<NativeDecodedImageSink::State>(std::move(provider))); }
std::unique_ptr<NativeDecodedImageSink> decoded_sink_clone(const NativeDecodedImageSink& source) noexcept { return std::make_unique<NativeDecodedImageSink>(source.state()); }
bool decoded_sink_same(const NativeDecodedImageSink& a, const NativeDecodedImageSink& b) noexcept { return a.state() == b.state(); }
std::int32_t decoded_sink_frame(const NativeDecodedImageSink& sink, NativeRawVideoFrame& frame, std::uint8_t overload,
    std::int64_t time, bool has_time, std::int32_t optional_time, bool has_qp, std::uint8_t qp) noexcept {
  auto* target = sink.callback();
  if (overload == 0) return target->Decoded(frame.value());
  if (overload == 1) return target->Decoded(frame.value(), time);
  target->Decoded(frame.value(), has_time ? std::optional<std::int32_t>(optional_time) : std::nullopt, has_qp ? std::optional<std::uint8_t>(qp) : std::nullopt);
  return 0;  // Void overload, not an SDK status.
}
}  // namespace pulsebeam::webrtc_sys
