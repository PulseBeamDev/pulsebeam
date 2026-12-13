#pragma once

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <memory>
#include <optional>
#include <vector>
#include <utility>

#include "api/audio_codecs/audio_codec_pair_id.h"
#include "api/audio_codecs/audio_decoder_factory.h"
#include "api/audio_codecs/audio_encoder_factory.h"

#include "api/scoped_refptr.h"
#include "rust/cxx.h"

namespace webrtc {
class AudioDecoder;
class AudioDecoderFactory;
class AudioEncoderFactory;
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
struct FfiSdpAudioFormat;
struct FfiAudioCodecInfo;
struct FfiAudioCodecSpec;
struct FfiAudioDecoderCreation;
struct FfiAudioEncoderQuery;
struct FfiAudioEncoderCreation;
struct FfiAudioEncoderInfo;
struct FfiAudioEncoderRange;
struct FfiAudioEncoderStatistics;
struct FfiAudioEncoderOutput;
struct FfiBitrateAllocationUpdate;
struct FfiParsedAudioFrames;
struct FfiDecodedAudio;
struct FfiAudioPacketInfo;
struct FfiAudioPlc;
class NativeEnvironment;
struct FfiEncodedVideoMetadata;
struct FfiCodecSupport;
struct FfiVideoFactorySupport;
class NativeSdpVideoFormat;
class NativeRtpResolution;
struct FfiCodecTestResult;
struct FfiDecoderStatistics;
struct CodecDecoderObservations;
struct RustVideoDecoderFactory;
struct RustVideoEncoderFactory;
struct RustVideoFactoryEnvironment;

class NativeVideoFrame final {
public:
  struct State;
  explicit NativeVideoFrame(std::unique_ptr<State> state) noexcept;
  ~NativeVideoFrame();
  const State &state() const noexcept;

private:
  std::unique_ptr<State> state_;
};

class NativeEncodedVideoFrame final {
public:
  struct State;
  explicit NativeEncodedVideoFrame(std::unique_ptr<State> state) noexcept;
  ~NativeEncodedVideoFrame();
  const State &state() const noexcept;

private:
  std::unique_ptr<State> state_;
};

class NativeEncodedImageCallback final {
public:
  struct State;
  explicit NativeEncodedImageCallback(std::shared_ptr<State> state) noexcept;
  ~NativeEncodedImageCallback();
  const std::shared_ptr<State> &state() const noexcept;

private:
  std::shared_ptr<State> state_;
};

class NativeDecodedImageCallback final {
public:
  struct State;
  explicit NativeDecodedImageCallback(std::shared_ptr<State> state) noexcept;
  ~NativeDecodedImageCallback();
  const std::shared_ptr<State> &state() const noexcept;

private:
  std::shared_ptr<State> state_;
};

class NativeRawVideoFrame;
struct FfiDecodedCallbackResult;
FfiDecodedCallbackResult decoded_callback_frame(const NativeDecodedImageCallback&, NativeRawVideoFrame&, std::uint8_t overload, std::int64_t time_ms, bool has_time, std::int32_t optional_time_ms, bool has_qp, std::uint8_t qp) noexcept;
bool encoded_callback_retired(const NativeEncodedImageCallback&) noexcept;
bool encoded_callback_same(const NativeEncodedImageCallback&, const NativeEncodedImageCallback&) noexcept;
bool decoded_callback_retired(const NativeDecodedImageCallback&) noexcept;
bool decoded_callback_same(const NativeDecodedImageCallback&, const NativeDecodedImageCallback&) noexcept;

class NativeVideoDecoderSettings;
class NativeVideoDecoderInfo;
class NativeVideoEncoderInfo;
class NativeSdpVideoFormat;
struct RustVideoFactoryEnvironment;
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
class NativeOwnedVideoEncoderSelector;
std::unique_ptr<NativeOwnedVideoEncoderSelector> video_encoder_factory_selector(const NativeVideoEncoderFactory&, bool&) noexcept;
class NativeVideoDecoderFactory;
class NativePeerConnectionFactory;
std::unique_ptr<NativeVideoEncoderProduct> video_encoder_create_actor_product(const NativePeerConnectionFactory&, const NativeVideoEncoderFactory&, const NativeEnvironment&, rust::Box<RustVideoFactoryEnvironment>, const NativeSdpVideoFormat&) noexcept;
std::unique_ptr<NativeVideoDecoderProduct> video_decoder_create_actor_product(const NativePeerConnectionFactory&, const NativeVideoDecoderFactory&, const NativeEnvironment&, rust::Box<RustVideoFactoryEnvironment>, const NativeSdpVideoFormat&, std::int32_t&) noexcept;
std::unique_ptr<NativeVideoEncoderProduct> video_encoder_create_product(
    const NativeVideoEncoderFactory &, const NativeEnvironment &,
    rust::Box<RustVideoFactoryEnvironment>, const NativeSdpVideoFormat &) noexcept;
class NativeVideoCodec;
class NativeEncodedImageSink;
class NativeEncodedImage;
class NativeCodecSpecificInfo;
struct FfiEncodedCallbackResult;
std::int32_t video_encoder_product_register_callback(NativeVideoEncoderProduct&, const NativeEncodedImageSink*) noexcept;
FfiEncodedCallbackResult encoded_callback_frame(const NativeEncodedImageCallback&, const NativeEncodedImage&, const NativeCodecSpecificInfo*) noexcept;
bool encoded_callback_dropped(const NativeEncodedImageCallback&, std::uint32_t, std::int32_t, bool) noexcept;
class NativeVideoRateControl;
class NativeRawVideoFrame;
struct FfiOwnedEncoderSettings;
std::int32_t video_encoder_product_initialize(NativeVideoEncoderProduct&, const NativeVideoCodec&, FfiOwnedEncoderSettings, bool) noexcept;
std::int32_t video_encoder_product_encode(NativeVideoEncoderProduct&, const NativeRawVideoFrame&, bool, rust::Slice<const std::int32_t>) noexcept;
void video_encoder_product_rates(NativeVideoEncoderProduct&, const NativeVideoRateControl&) noexcept;
std::unique_ptr<NativeVideoEncoderInfo> video_encoder_product_info(const NativeVideoEncoderProduct &) noexcept;
rust::Vec<std::uint8_t> video_encoder_product_name(const NativeVideoEncoderProduct &, bool& valid) noexcept;
struct FfiVideoEncoderLossNotification;
void video_encoder_product_packet_loss(NativeVideoEncoderProduct&, float) noexcept;
void video_encoder_product_rtt(NativeVideoEncoderProduct&, std::int64_t) noexcept;
void video_encoder_product_loss_notification(NativeVideoEncoderProduct&, FfiVideoEncoderLossNotification) noexcept;
std::int32_t video_encoder_product_release(NativeVideoEncoderProduct &) noexcept;
class NativeVideoDecoderFactory;
class NativeDecodedImageSink;
class NativeEncodedImage;
std::int32_t video_decoder_product_register_callback(NativeVideoDecoderProduct&, const NativeDecodedImageSink*) noexcept;
std::int32_t video_decoder_product_decode(NativeVideoDecoderProduct&, const NativeEncodedImage&, bool missing_overload, bool missing, std::int64_t render_time_ms, bool& valid) noexcept;
std::unique_ptr<NativeVideoDecoderProduct> video_decoder_create_product(
    const NativeVideoDecoderFactory &, const NativeEnvironment &,
    rust::Box<RustVideoFactoryEnvironment>, const NativeSdpVideoFormat &,
    std::int32_t &status) noexcept;
std::unique_ptr<NativeVideoDecoderInfo> video_decoder_product_info(
    const NativeVideoDecoderProduct &) noexcept;
rust::Vec<std::uint8_t> video_decoder_product_implementation_name(
    const NativeVideoDecoderProduct &, bool &valid) noexcept;
bool video_decoder_product_configure(NativeVideoDecoderProduct &, const NativeVideoDecoderSettings &) noexcept;
std::int32_t video_decoder_product_release(NativeVideoDecoderProduct &) noexcept;

class NativeVideoEncoderFactory final {
public:
  explicit NativeVideoEncoderFactory(
      std::unique_ptr<webrtc::VideoEncoderFactory> factory,
      bool rust_factory = false, bool builtin_factory = false) noexcept;
  ~NativeVideoEncoderFactory();
  webrtc::VideoEncoderFactory &factory() const noexcept;
  bool rust_factory() const noexcept { return rust_factory_; }
  bool builtin_factory() const noexcept { return builtin_factory_; }
  std::unique_ptr<webrtc::VideoEncoderFactory> CreateAdapter(
      std::shared_ptr<rust::Box<RustVideoFactoryEnvironment>>, bool installed = true) const;

private:
  std::unique_ptr<webrtc::VideoEncoderFactory> factory_;
  bool rust_factory_;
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
      std::unique_ptr<webrtc::VideoDecoderFactory> factory,
      std::shared_ptr<CodecDecoderObservations> observations = nullptr,
      bool rust_factory = false) noexcept;
  ~NativeVideoDecoderFactory();
  webrtc::VideoDecoderFactory &factory() const noexcept;
  bool rust_factory() const noexcept { return rust_factory_; }
  std::unique_ptr<webrtc::VideoDecoderFactory> CreateAdapter(
      std::shared_ptr<rust::Box<RustVideoFactoryEnvironment>>, bool installed = true) const;
  const std::shared_ptr<CodecDecoderObservations> &
  observations() const noexcept;

private:
  std::unique_ptr<webrtc::VideoDecoderFactory> factory_;
  std::shared_ptr<CodecDecoderObservations> observations_;
  bool rust_factory_;
};

class NativeAudioEncoderFactory final {
public:
  struct State;
  explicit NativeAudioEncoderFactory(std::unique_ptr<State> state) noexcept;
  ~NativeAudioEncoderFactory();
  const State &state() const noexcept;
  webrtc::scoped_refptr<webrtc::AudioEncoderFactory> factory() const noexcept;
  webrtc::scoped_refptr<webrtc::FrameTransformerInterface>
  opus_transformer() const noexcept;

private:
  std::unique_ptr<State> state_;
};

class NativeAudioEncoder final {
public:
  struct State;
  explicit NativeAudioEncoder(std::unique_ptr<State> state) noexcept;
  ~NativeAudioEncoder();
  State &state() const noexcept;

private:
  std::unique_ptr<State> state_;
};

class NativeAudioEncoderFailureObserver final {
public:
  struct State;
  explicit NativeAudioEncoderFailureObserver(std::shared_ptr<State> state) : state_(std::move(state)) {}
  const std::shared_ptr<State> &state() const noexcept { return state_; }
private:
  std::shared_ptr<State> state_;
};
std::uint32_t audio_encoder_sdk_failure(const NativeAudioEncoderFailureObserver &) noexcept;
std::unique_ptr<NativeAudioEncoderFailureObserver> audio_encoder_sdk_failure_clone(const NativeAudioEncoderFailureObserver &) noexcept;
class NativeInstalledAudioEncoderFactory final {
public:
  struct State;
  explicit NativeInstalledAudioEncoderFactory(std::unique_ptr<State> state) noexcept;
  ~NativeInstalledAudioEncoderFactory();
  webrtc::scoped_refptr<webrtc::AudioEncoderFactory> factory() const noexcept;
  const std::unique_ptr<State>& state() const noexcept { return state_; }
private:
  std::unique_ptr<State> state_;
};
std::unique_ptr<NativeInstalledAudioEncoderFactory> audio_installed_encoder_factory(
    const NativeAudioEncoderFactory*, const NativeEnvironment&,
    std::shared_ptr<rust::Box<RustVideoFactoryEnvironment>>, bool production_system_clock) noexcept;
std::unique_ptr<NativeAudioEncoderFailureObserver> audio_installed_encoder_failure_observer(
    const NativeInstalledAudioEncoderFactory&) noexcept;

class NativeAudioDecoderFactory final {
public:
  struct State;
  explicit NativeAudioDecoderFactory(std::unique_ptr<State> state) noexcept;
  ~NativeAudioDecoderFactory();
  const State &state() const noexcept;
  webrtc::scoped_refptr<webrtc::AudioDecoderFactory> factory() const noexcept;

private:
  std::unique_ptr<State> state_;
};


// Current owning decoder/frame resources, not the obsolete raw Decode/Plc API.
class NativeAudioDecoder final {
public:
  struct State;
  explicit NativeAudioDecoder(std::shared_ptr<State> state) noexcept;
  ~NativeAudioDecoder();
  const std::shared_ptr<State> &state() const noexcept;

private:
  std::shared_ptr<State> state_;
};
class NativeDecodableAudioFrame final {
public:
  struct State;
  explicit NativeDecodableAudioFrame(std::unique_ptr<State> state) noexcept;
  ~NativeDecodableAudioFrame();
  const State &state() const noexcept;

private:
  std::unique_ptr<State> state_;
};
FfiAudioDecoderCreation
audio_decoder_create(const NativeAudioDecoderFactory &factory,
                     const NativeEnvironment &environment,
                     const FfiSdpAudioFormat &format) noexcept;
std::int32_t
audio_decoder_sample_rate(const NativeAudioDecoder &decoder) noexcept;
std::size_t audio_decoder_channels(const NativeAudioDecoder &decoder) noexcept;
void audio_decoder_reset(const NativeAudioDecoder &decoder) noexcept;
std::int32_t
audio_decoder_error_code(const NativeAudioDecoder &decoder) noexcept;
FfiAudioPacketInfo
audio_decoder_packet_info(const NativeAudioDecoder &decoder,
                          rust::Slice<const std::uint8_t> encoded) noexcept;
FfiParsedAudioFrames
audio_decoder_parse(const NativeAudioDecoder &decoder,
                    rust::Slice<const std::uint8_t> encoded,
                    std::uint32_t timestamp) noexcept;
FfiAudioPlc
audio_decoder_generate_plc(const NativeAudioDecoder &decoder,
                           std::size_t requested_samples,
                           rust::Slice<const std::int16_t> prefix) noexcept;
std::size_t
audio_frame_duration(const NativeDecodableAudioFrame &frame) noexcept;
bool audio_frame_is_dtx(const NativeDecodableAudioFrame &frame) noexcept;
FfiDecodedAudio
audio_frame_decode(const NativeDecodableAudioFrame &frame) noexcept;

std::unique_ptr<NativeVideoEncoderFactory>
new_video_encoder_factory(rust::Box<RustVideoEncoderFactory> factory) noexcept;
std::unique_ptr<NativeVideoDecoderFactory>
new_video_decoder_factory(rust::Box<RustVideoDecoderFactory> factory) noexcept;
std::unique_ptr<NativeAudioEncoderFactory>
new_builtin_audio_encoder_factory() noexcept;
std::unique_ptr<NativeAudioEncoderFactory>
new_opus_carrier_audio_encoder_factory() noexcept;
std::uint64_t audio_encoder_opus_handoff_failures(
    const NativeAudioEncoderFactory &factory) noexcept;
std::unique_ptr<NativeAudioDecoderFactory>
new_builtin_audio_decoder_factory() noexcept;
std::unique_ptr<NativeVideoEncoderFactory>
new_builtin_video_encoder_factory() noexcept;
std::unique_ptr<NativeVideoDecoderFactory>
new_builtin_video_decoder_factory() noexcept;
std::unique_ptr<NativeVideoDecoderFactory>
new_builtin_vp8_decoder_factory() noexcept;
std::unique_ptr<NativeAudioDecoderFactory>
new_builtin_opus_decoder_factory() noexcept;
FfiDecoderStatistics
video_decoder_statistics(const NativeVideoDecoderFactory &factory) noexcept;
FfiDecoderStatistics
audio_decoder_statistics(const NativeAudioDecoderFactory &factory) noexcept;
rust::Vec<FfiAudioCodecSpec>
audio_encoder_formats(const NativeAudioEncoderFactory &factory) noexcept;
FfiAudioEncoderQuery
audio_encoder_query(const NativeAudioEncoderFactory &factory,
                    const FfiSdpAudioFormat &format) noexcept;
FfiAudioEncoderCreation audio_encoder_create(
    const NativeAudioEncoderFactory &factory,
    const NativeEnvironment &environment, const FfiSdpAudioFormat &format,
    std::int32_t payload_type) noexcept;
FfiAudioEncoderInfo
audio_encoder_info(const NativeAudioEncoder &encoder) noexcept;
FfiAudioEncoderRange
audio_encoder_frame_length_range(const NativeAudioEncoder &encoder) noexcept;
FfiAudioEncoderRange
audio_encoder_bitrate_range(const NativeAudioEncoder &encoder) noexcept;
FfiAudioEncoderStatistics
audio_encoder_statistics(const NativeAudioEncoder &encoder) noexcept;
FfiAudioEncoderOutput
audio_encoder_encode(const NativeAudioEncoder &encoder, std::uint32_t timestamp,
                     rust::Slice<const std::int16_t> audio) noexcept;
void audio_encoder_reset(const NativeAudioEncoder &encoder) noexcept;
bool audio_encoder_set_fec(const NativeAudioEncoder &encoder,
                           bool enable) noexcept;
bool audio_encoder_set_dtx(const NativeAudioEncoder &encoder,
                           bool enable) noexcept;
bool audio_encoder_set_application(const NativeAudioEncoder &encoder,
                                   bool speech) noexcept;
void audio_encoder_set_max_playback_rate(const NativeAudioEncoder &encoder,
                                         std::int32_t frequency) noexcept;
bool audio_encoder_set_target_bitrate(const NativeAudioEncoder &encoder,
                                      std::int32_t bitrate) noexcept;
bool audio_encoder_on_target_bitrate(const NativeAudioEncoder &encoder,
                                     std::int32_t bitrate) noexcept;
bool audio_encoder_on_allocation(
    const NativeAudioEncoder &encoder,
    const FfiBitrateAllocationUpdate &update) noexcept;
bool audio_encoder_on_overhead(const NativeAudioEncoder &encoder,
                               std::size_t overhead) noexcept;
std::uint8_t audio_encoder_on_packet_loss(const NativeAudioEncoder &encoder,
                                          float fraction) noexcept;
bool audio_encoder_on_rtt(const NativeAudioEncoder &encoder,
                          std::int32_t rtt) noexcept;
bool audio_encoder_set_receiver_frame_length_range(
    const NativeAudioEncoder &encoder, std::int32_t minimum,
    std::int32_t maximum) noexcept;
rust::Vec<FfiAudioCodecSpec>
audio_decoder_formats(const NativeAudioDecoderFactory &factory) noexcept;
std::int8_t audio_decoder_supported(const NativeAudioDecoderFactory &factory,
                                    const FfiSdpAudioFormat &format) noexcept;
rust::Vec<std::uint8_t>
audio_format_description(const FfiSdpAudioFormat &format) noexcept;
rust::Vec<std::uint8_t>
audio_codec_info_description(const FfiAudioCodecInfo &info) noexcept;
bool audio_codec_info_has_fixed_bitrate(const FfiAudioCodecInfo &info, bool &valid) noexcept;
FfiAudioCodecInfo audio_codec_info_create(std::int32_t sample_rate_hz, std::size_t num_channels,
    std::int32_t default_bitrate_bps, std::int32_t min_bitrate_bps,
    std::int32_t max_bitrate_bps, bool use_range, bool &valid) noexcept;
rust::Vec<std::uint8_t>
audio_codec_spec_description(const FfiAudioCodecSpec &spec) noexcept;
std::uint64_t native_codec_thread_token() noexcept;

FfiVideoFactorySupport video_encoder_query_value(
    const NativeVideoEncoderFactory &, const NativeSdpVideoFormat &, bool,
    rust::Slice<const std::uint8_t>, const NativeRtpResolution *, bool) noexcept;
FfiVideoFactorySupport
video_decoder_query_value(const NativeVideoDecoderFactory &,
                          const NativeSdpVideoFormat &, bool,
                          const NativeRtpResolution *, bool) noexcept;
class NativeSdpVideoFormatList;
std::unique_ptr<NativeSdpVideoFormatList>
video_encoder_formats_value(const NativeVideoEncoderFactory &) noexcept;
std::unique_ptr<NativeSdpVideoFormatList>
video_encoder_implementations_value(const NativeVideoEncoderFactory &) noexcept;
std::unique_ptr<NativeSdpVideoFormatList>
video_decoder_formats_value(const NativeVideoDecoderFactory &) noexcept;
bool video_scalability_mode_valid(rust::Str name) noexcept;
rust::Vec<FfiCodecFormat>
video_encoder_formats(const NativeVideoEncoderFactory &factory) noexcept;
FfiCodecSupport video_encoder_query(const NativeVideoEncoderFactory &factory,
                                    const FfiCodecFormat &format,
                                    bool has_scalability_mode,
                                    rust::Str scalability_mode,
                                    bool has_resolution, std::uint32_t width,
                                    std::uint32_t height) noexcept;
rust::Vec<FfiCodecFormat>
video_decoder_formats(const NativeVideoDecoderFactory &factory) noexcept;
FfiCodecSupport video_decoder_query(const NativeVideoDecoderFactory &factory,
                                    const FfiCodecFormat &format,
                                    bool reference_scaling, bool has_resolution,
                                    std::uint32_t width,
                                    std::uint32_t height) noexcept;

std::uint32_t native_video_frame_width(const NativeVideoFrame &frame) noexcept;
std::uint32_t native_video_frame_height(const NativeVideoFrame &frame) noexcept;
std::int64_t
native_video_frame_timestamp_us(const NativeVideoFrame &frame) noexcept;
std::uint32_t
native_video_frame_rtp_timestamp(const NativeVideoFrame &frame) noexcept;
std::uint16_t
native_video_frame_rotation(const NativeVideoFrame &frame) noexcept;
rust::Vec<std::uint8_t>
native_video_frame_i420(const NativeVideoFrame &frame) noexcept;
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
bool decoded_callback_emit(const NativeDecodedImageCallback &callback,
                           rust::Slice<const std::uint8_t> data,
                           std::uint32_t width, std::uint32_t height,
                           std::int64_t timestamp_us,
                           std::uint32_t rtp_timestamp,
                           std::uint16_t rotation) noexcept;

FfiCodecTestResult
test_codec_roundtrip(const NativeVideoEncoderFactory &encoder,
                     const NativeVideoDecoderFactory &decoder,
                     std::uint32_t frames) noexcept;
bool test_encoder_factory_cross_thread(
    const NativeVideoEncoderFactory &factory) noexcept;
std::unique_ptr<NativeVideoFrame>
wrap_video_frame(const webrtc::VideoFrame &frame) noexcept;

} // namespace pulsebeam::webrtc_sys
