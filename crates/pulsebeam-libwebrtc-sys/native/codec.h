#pragma once

#include <cstddef>
#include <cstdint>
#include <functional>
#include <memory>
#include <optional>
#include <vector>
#include <utility>

#include "api/audio_codecs/audio_encoder_factory.h"

#include "api/scoped_refptr.h"
#include "rust/cxx.h"

namespace webrtc {
class FrameTransformerInterface;
class VideoFrame;
class Environment;
struct SdpVideoFormat;
class VideoEncoder;
class VideoDecoderFactory;
class VideoEncoderFactory;
} // namespace webrtc

namespace pulsebeam::webrtc_sys {

struct FfiCodecFormat;
struct StockOpusPacket;
class NativeEnvironment;
struct FfiEncodedVideoMetadata;
struct RustVideoEncoderFactory;
struct Environment;

class NativeEncodedVideoFrame final {
public:
  struct State;
  explicit NativeEncodedVideoFrame(std::unique_ptr<State> state) noexcept;
  ~NativeEncodedVideoFrame();
  const State &state() const noexcept;

private:
  std::unique_ptr<State> state_;
};

class NativeEncodedImageCallback;

class NativeVideoFrame;

class NativeVideoDecoderProduct final {
public:
  struct State;
  explicit NativeVideoDecoderProduct(std::unique_ptr<State> state) noexcept;
  ~NativeVideoDecoderProduct();
  const State &state() const noexcept;
  State &state() noexcept;
private:
  std::unique_ptr<State> state_;
};
class NativeVideoEncoderProduct final {
public:
  struct State;
  explicit NativeVideoEncoderProduct(std::unique_ptr<State> state) noexcept;
  ~NativeVideoEncoderProduct();
  const State &state() const noexcept;
  State &state() noexcept;
private:
  std::unique_ptr<State> state_;
};
class NativeVideoEncoderFactory;
class NativeVideoDecoderFactory;
struct RustEncodedImageSink;
struct StockVideoEncoding;
std::unique_ptr<NativeVideoEncoderProduct> video_encoder_create_product(
    const NativeVideoEncoderFactory &, const NativeEnvironment &,
    rust::Box<Environment>, const FfiCodecFormat &, StockVideoEncoding,
    rust::Box<RustEncodedImageSink>) noexcept;
bool encoded_callback_dropped(const NativeEncodedImageCallback&, std::uint32_t, std::int32_t, bool) noexcept;
std::int32_t video_encoder_product_encode(NativeVideoEncoderProduct&, const NativeVideoFrame&, bool) noexcept;
std::int32_t video_encoder_product_release(NativeVideoEncoderProduct &) noexcept;
class NativeVideoDecoderFactory;
std::unique_ptr<NativeVideoFrame> video_decoder_product_decode(
    NativeVideoDecoderProduct&, rust::Slice<const std::uint8_t>,
    std::uint32_t timestamp, bool keyframe, std::int32_t& status) noexcept;
std::unique_ptr<NativeVideoDecoderProduct> video_decoder_create_product(
    const NativeVideoDecoderFactory &, const NativeEnvironment &,
    rust::Box<Environment>, const FfiCodecFormat &) noexcept;
std::int32_t video_decoder_product_release(NativeVideoDecoderProduct &) noexcept;

class NativeVideoEncoderFactory final {
public:
  explicit NativeVideoEncoderFactory(
      std::unique_ptr<webrtc::VideoEncoderFactory> factory,
      bool builtin_factory) noexcept;
  ~NativeVideoEncoderFactory();
  webrtc::VideoEncoderFactory &factory() const noexcept;
  bool builtin_factory() const noexcept { return builtin_factory_; }

private:
  std::unique_ptr<webrtc::VideoEncoderFactory> factory_;
  bool builtin_factory_;
};
// Preserve the actual SDK encoder and all virtual behavior. Only the closed
// builtin producer tag plus exact bound Environment can acquire runtime scope.
std::unique_ptr<webrtc::VideoEncoder> retain_builtin_encoder_execution(
    const NativeVideoEncoderFactory&, const NativeEnvironment&,
    const webrtc::Environment&, const webrtc::SdpVideoFormat&,
    std::unique_ptr<webrtc::VideoEncoder>) noexcept;

class NativeVideoDecoderFactory final {
public:
  explicit NativeVideoDecoderFactory(
      std::unique_ptr<webrtc::VideoDecoderFactory> factory) noexcept;
  ~NativeVideoDecoderFactory();
  webrtc::VideoDecoderFactory &factory() const noexcept;

private:
  std::unique_ptr<webrtc::VideoDecoderFactory> factory_;
};

webrtc::scoped_refptr<webrtc::AudioEncoderFactory> opus_carrier_factory(
    webrtc::scoped_refptr<webrtc::FrameTransformerInterface>& transformer) noexcept;

rust::Vec<StockOpusPacket> encode_stock_opus(rust::Slice<const std::int16_t> pcm, bool stereo) noexcept;
rust::Vec<std::int16_t> decode_stock_opus(rust::Slice<const std::uint8_t> payload, std::uint32_t timestamp) noexcept;

std::unique_ptr<NativeVideoEncoderFactory>
new_video_encoder_factory(rust::Box<RustVideoEncoderFactory> factory,
                          const FfiCodecFormat&, bool temporal) noexcept;
std::unique_ptr<NativeVideoEncoderFactory>
new_builtin_video_encoder_factory() noexcept;
std::unique_ptr<NativeVideoDecoderFactory>
new_builtin_video_decoder_factory() noexcept;
bool same_video_codec(const FfiCodecFormat&, const FfiCodecFormat&) noexcept;
bool video_scalability_mode_valid(rust::Str name) noexcept;
std::uint32_t
native_encoded_frame_width(const NativeEncodedVideoFrame &frame) noexcept;
std::uint32_t
native_encoded_frame_height(const NativeEncodedVideoFrame &frame) noexcept;
std::uint32_t native_encoded_frame_rtp_timestamp(
    const NativeEncodedVideoFrame &frame) noexcept;
bool native_encoded_frame_key(const NativeEncodedVideoFrame &frame) noexcept;
std::int32_t
native_encoded_frame_qp(const NativeEncodedVideoFrame &frame) noexcept;
rust::Vec<std::uint8_t>
native_encoded_frame_data(const NativeEncodedVideoFrame &frame) noexcept;

bool encoded_callback_emit(const NativeEncodedImageCallback &callback,
                           rust::Slice<const std::uint8_t> data,
                           std::uint32_t width, std::uint32_t height,
                           std::uint32_t rtp_timestamp, bool key_frame,
                           std::int32_t qp,
                           const FfiEncodedVideoMetadata &metadata) noexcept;

} // namespace pulsebeam::webrtc_sys
