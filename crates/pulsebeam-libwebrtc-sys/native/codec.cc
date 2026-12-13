#include "pulsebeam-webrtc-sys/native/codec.h"
#include "api/video/render_resolution.h"
#include "pulsebeam-webrtc-sys/native/rtp_values.h"
#include "pulsebeam-webrtc-sys/native/raw_video_frame.h"
#include "pulsebeam-webrtc-sys/native/video.h"

#include <algorithm>
#include <array>
#include <limits>
#include <map>
#include <mutex>
#include <optional>
#include <span>
#include <string>
#include <utility>
#include <unordered_map>
#include <vector>

#include "absl/strings/match.h"
#include "api/audio/audio_frame.h"
#include "api/audio_codecs/audio_decoder.h"
#include "api/audio_codecs/audio_decoder_factory.h"
#include "api/audio_codecs/audio_encoder_factory.h"
#include "api/audio_codecs/builtin_audio_decoder_factory.h"
#include "api/audio_codecs/builtin_audio_encoder_factory.h"
#include "api/environment/environment_factory.h"
#include "api/rtp_headers.h"
#include "api/make_ref_counted.h"
#include "api/frame_transformer_interface.h"
#include "pulsebeam-webrtc-sys/native/frame_callback_slot.h"
#include "api/task_queue/task_queue_base.h"
#include "api/scoped_refptr.h"
#include "api/units/data_rate.h"
#include "api/video/encoded_image.h"
#include "api/video/i420_buffer.h"
#include "api/video/video_frame.h"
#include "api/video/video_frame_type.h"
#include "api/video_codecs/builtin_video_encoder_factory.h"
#include "api/video_codecs/builtin_video_decoder_factory.h"
#include "api/video_codecs/scalability_mode.h"
#include "api/video_codecs/scalability_mode_helper.h"
#include "api/video_codecs/sdp_video_format.h"
#include "api/video_codecs/video_codec.h"
#include "api/video_codecs/video_decoder.h"
#include "api/video_codecs/video_decoder_factory.h"
#include "api/video_codecs/video_encoder.h"
#include "api/video_codecs/video_encoder_factory.h"
#include "modules/video_coding/include/video_codec_interface.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "media/engine/simulcast_encoder_adapter.h"
#include "pulsebeam-webrtc-sys/src/lib.rs.h"
#include "pulsebeam-webrtc-sys/native/opus_carrier.h"
#include "pulsebeam-webrtc-sys/native/execution.h"

namespace pulsebeam::webrtc_sys {

struct NativeEncodedVideoFrame::State {
  std::uint32_t width = 0, height = 0, rtp_timestamp = 0;
  bool key_frame = false;
  std::int32_t qp = -1;
  std::vector<std::uint8_t> data;
};
class NativeEncodedImageCallback final {
 public:
  webrtc::EncodedImageCallback *target = nullptr;
  std::size_t configured_streams = 0;
  webrtc::VideoCodecType codec_type = webrtc::kVideoCodecGeneric;
  webrtc::H264PacketizationMode h264_packetization_mode =
      webrtc::H264PacketizationMode::NonInterleaved;
};
namespace {

webrtc::SdpVideoFormat ToNative(const FfiCodecFormat &format) {
  std::map<std::string, std::string> parameters;
  for (const auto &parameter : format.parameters) {
    parameters.emplace(std::string(parameter.key),
                       std::string(parameter.value));
  }
  absl::InlinedVector<webrtc::ScalabilityMode, webrtc::kScalabilityModeCount> modes;
  for (const auto& name : format.scalability_modes) {
    const auto mode = webrtc::ScalabilityModeStringToEnum(std::string(name));
    // Rust's public mode wrapper is constructed only through the native parser
    // or from native enum serialization; invalid names cannot enter this path.
    RTC_CHECK(mode.has_value());
    modes.push_back(*mode);
  }
  return webrtc::SdpVideoFormat(std::string(format.name), parameters, modes);
}

// SDP does not echo the capability mode list. H264 profile aliases and
// level asymmetry are SDK identity rules; other formats require exact parameters.
bool Matches(const webrtc::SdpVideoFormat& offer, const webrtc::SdpVideoFormat& request) {
  if (request.packetization || request.tx_mode) return false;
  if (offer.name == "H264") return offer.IsSameCodec(request);
  return absl::EqualsIgnoreCase(offer.name, request.name) && offer.parameters == request.parameters;
}
rust::Vec<std::uint8_t> ToRust(const std::vector<std::uint8_t> &data) {
  // Copy in Rust so a frame does not make per-byte vector ABI calls.
  return copy_native_bytes(
      rust::Slice<const std::uint8_t>(data.data(), data.size()));
}

static_assert(webrtc::kMaxSpatialLayers == 5 && webrtc::kMaxTemporalStreams == 4);
FfiVideoBitrateAllocation AllocationFields(const webrtc::VideoBitrateAllocation& source) {
  FfiVideoBitrateAllocation result{};
  for (std::size_t s = 0; s < webrtc::kMaxSpatialLayers; ++s)
    for (std::size_t t = 0; t < webrtc::kMaxTemporalStreams; ++t) {
      result.has_layer_bitrate[s][t] = source.HasBitrate(s, t);
      result.layer_bitrates_bps[s][t] = source.GetBitrate(s, t);
    }
  result.sum_bps = source.get_sum_bps();
  result.bandwidth_limited = source.is_bw_limited();
  return result;
}

using VideoCreationRetention = std::shared_ptr<rust::Box<Environment>>;
class RustEncoder final : public webrtc::VideoEncoder {
  class Call final {
   public:
    explicit Call(const RustEncoder& owner, bool allow_released = false) : owner_(owner) {
      std::lock_guard lock(owner_.mutex_);
      if (owner_.call_active_ || (!allow_released && owner_.released_)) return;
      owner_.call_active_ = true; entered_ = true;
    }
    ~Call() { if (entered_) { std::lock_guard lock(owner_.mutex_); owner_.call_active_ = false; } }
    explicit operator bool() const { return entered_; }
    Call(const Call&) = delete; Call& operator=(const Call&) = delete;
   private:
    const RustEncoder& owner_;
    bool entered_ = false;
  };
public:
  RustEncoder(rust::Box<RustVideoEncoder> encoder,
              const webrtc::SdpVideoFormat &format) noexcept
      : encoder_(std::move(encoder)) {
    if (absl::EqualsIgnoreCase(format.name, "H264")) callback_.codec_type = webrtc::kVideoCodecH264;
    else if (absl::EqualsIgnoreCase(format.name, "VP8")) callback_.codec_type = webrtc::kVideoCodecVP8;
    else if (absl::EqualsIgnoreCase(format.name, "AV1")) callback_.codec_type = webrtc::kVideoCodecAV1;
    const auto packetization_mode =
        format.parameters.find("packetization-mode");
    if (packetization_mode != format.parameters.end() &&
        packetization_mode->second == "0") {
      callback_.h264_packetization_mode =
          webrtc::H264PacketizationMode::SingleNalUnit;
    }
  }
  ~RustEncoder() override { if (!released_) Release(); }
  int32_t InitEncode(const webrtc::VideoCodec* codec, std::int32_t cores, std::size_t payload) override {
    return InitEncode(codec, Settings(Capabilities(false), cores, payload));
  }
  int InitEncode(const webrtc::VideoCodec *codec, const Settings &) override {
    Call call(*this, true); if (!call) return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
    if (!codec || codec->numberOfSimulcastStreams > webrtc::kMaxSimulcastStreams)
      return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
    FfiInputEncoderSettings settings{};
    if (const auto mode = codec->GetScalabilityMode())
      settings.scalability_mode = std::string(webrtc::ScalabilityModeToString(*mode));
    settings.h264 = codec->codecType == webrtc::kVideoCodecH264;
    if (settings.h264) settings.h264_temporal_layers = codec->H264().numberOfTemporalLayers;
    for (std::size_t i = 0; i < codec->numberOfSimulcastStreams; ++i) {
      const auto& stream = codec->simulcastStream[i];
      settings.simulcast_streams.push_back(FfiSimulcastStream{
          stream.width, stream.height, stream.active, stream.numberOfTemporalLayers});
    }
    released_ = false;
    callback_.configured_streams = std::max<unsigned>(codec->numberOfSimulcastStreams, 1);
    return encoder_init_value(*encoder_, std::move(settings));
  }

  int32_t RegisterEncodeCompleteCallback(
      webrtc::EncodedImageCallback *callback) override;

  int32_t Release() override;

  int32_t Encode(const webrtc::VideoFrame &frame,
      const std::vector<webrtc::VideoFrameType> *frame_types) override {
    Call call(*this); if (!call || !callback_.target) return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
    const auto token = frame.presentation_timestamp();
    if (!token || !token->IsFinite() || frame.width() <= 0 || frame.height() <= 0)
      return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
    FfiInputFrame input{};
    input.width = frame.width();
    input.height = frame.height();
    input.rtp_timestamp = frame.rtp_timestamp();
    input.presentation_token = token->us();
    if (frame_types) {
      if (frame_types->size() > input.keyframes.size()) return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
      for (std::size_t i = 0; i < frame_types->size(); ++i) {
        const auto type = (*frame_types)[i];
        if (type == webrtc::VideoFrameType::kVideoFrameKey) input.keyframes[i] = true;
        else if (type != webrtc::VideoFrameType::kVideoFrameDelta) return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
      }
    }
    return encoder_encode_value(*encoder_, input, callback_);
  }
  void SetRates(const RateControlParameters &parameters) override {
    Call call(*this);
    if (!call || !parameters.bandwidth_allocation.IsFinite()) return;
    encoder_set_rates_value(*encoder_, FfiInputRates{
        AllocationFields(parameters.target_bitrate), AllocationFields(parameters.bitrate),
        parameters.framerate_fps, parameters.bandwidth_allocation.bps()});
  }

  EncoderInfo GetEncoderInfo() const override {
    Call call(*this, true);
    if (!call) return EncoderInfo{};
    const auto input = encoder_get_info_value(*encoder_);
    if (input.streams == 0 || input.streams > webrtc::kMaxSpatialLayers) {
      return EncoderInfo{};
    }
    EncoderInfo info;
    info.implementation_name = "direct encoded video input";
    info.is_hardware_accelerated = false;
    info.supports_native_handle = false;
    info.supports_simulcast = input.supports_simulcast;
    // A bitrate-driven drop here could discard an already encoded reference.
    info.has_trusted_rate_controller = true;
    if (!input.fractions.empty()) {
      for (std::size_t i = 0; i < input.streams; ++i) {
        info.fps_allocation[i].clear();
        for (auto fraction : input.fractions) info.fps_allocation[i].push_back(fraction);
      }
    }
    return info;
  }

private:
  mutable std::mutex mutex_;
  mutable bool call_active_ = false;
  rust::Box<RustVideoEncoder> encoder_;
  // Call serializes registration and release with the synchronous Encode borrow.
  NativeEncodedImageCallback callback_;
  bool released_ = false;
};

class RustPlainEncoderFactory final : public webrtc::VideoEncoderFactory {
public:
  RustPlainEncoderFactory(rust::Box<RustVideoEncoderFactory> factory,
                          webrtc::SdpVideoFormat format, bool temporal)
      : factory_(std::move(factory)), format_(std::move(format)), temporal_(temporal) {}
  std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override {
    return {format_};
  }
  CodecSupport QueryCodecSupport(const webrtc::SdpVideoFormat& format, std::optional<std::string> mode) const override {
    return QueryCodecSupport(format, std::move(mode), std::nullopt);
  }
  CodecSupport QueryCodecSupport(
      const webrtc::SdpVideoFormat &format,
      std::optional<std::string> mode,
      std::optional<webrtc::Resolution>) const override {
    return {Matches(format_, format) &&
            (!mode || *mode == "L1T1" || (temporal_ && *mode == "L1T3")), false};
  }
  std::unique_ptr<webrtc::VideoEncoder>
  Create(const webrtc::Environment &, const webrtc::SdpVideoFormat &format) override {
    if (!Matches(format_, format)) return nullptr;
    return std::make_unique<RustEncoder>(encoder_factory_create(*factory_), format);
  }

private:
  rust::Box<RustVideoEncoderFactory> factory_;
  const webrtc::SdpVideoFormat format_;
  const bool temporal_;
};

// The session and standalone products retain the selected factory until
// after the SDK adapter and its deferred encoder creations are destroyed.
class RustEncoderFactory final : public webrtc::VideoEncoderFactory {
 public:
  RustEncoderFactory(rust::Box<RustVideoEncoderFactory> factory,
                     webrtc::SdpVideoFormat format, bool temporal)
      : plain_(std::move(factory), std::move(format), temporal) {}
  std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override {
    return plain_.GetSupportedFormats();
  }
  CodecSupport QueryCodecSupport(const webrtc::SdpVideoFormat& format, std::optional<std::string> mode) const override {
    return plain_.QueryCodecSupport(format, std::move(mode));
  }
  CodecSupport QueryCodecSupport(
      const webrtc::SdpVideoFormat &format,
      std::optional<std::string> scalability_mode,
      std::optional<webrtc::Resolution> resolution) const override {
    return plain_.QueryCodecSupport(format, scalability_mode, resolution);
  }
  std::unique_ptr<webrtc::VideoEncoder> Create(
      const webrtc::Environment &env,
      const webrtc::SdpVideoFormat &format) override {
    return std::make_unique<webrtc::SimulcastEncoderAdapter>(env, &plain_, nullptr, format);
  }

 private:
  RustPlainEncoderFactory plain_;
};

} // namespace

NativeEncodedVideoFrame::NativeEncodedVideoFrame(
    std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeEncodedVideoFrame::~NativeEncodedVideoFrame() = default;
const NativeEncodedVideoFrame::State &
NativeEncodedVideoFrame::state() const noexcept {
  return *state_;
}
int32_t RustEncoder::RegisterEncodeCompleteCallback(
    webrtc::EncodedImageCallback *callback) {
  Call call(*this, true); if (!call) return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
  callback_.target = callback;
  return WEBRTC_VIDEO_CODEC_OK;
}
int32_t RustEncoder::Release() {
  Call call(*this, true); if (!call) return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
  callback_.target = nullptr;
  released_ = true;
  return encoder_release(*encoder_);
}
namespace {
// A lifecycle/context delegate, not an encoder implementation. Native codec
// decisions, error values, metadata and output remain the SDK encoder's own.
class ScopedBuiltinVp8Encoder final : public webrtc::VideoEncoder {
 public:
  ScopedBuiltinVp8Encoder(std::unique_ptr<webrtc::VideoEncoder> encoder,
      std::shared_ptr<NativeBuiltinVp8Execution> execution)
      : execution_(std::move(execution)), encoder_(std::move(encoder)) {}
  ~ScopedBuiltinVp8Encoder() override {
    NativeBuiltinVp8Scope scope(execution_);
    encoder_.reset();
  }
  void SetFecControllerOverride(webrtc::FecControllerOverride* value) override {
    NativeBuiltinVp8Scope scope(execution_);
    encoder_->SetFecControllerOverride(value);
  }
  int32_t InitEncode(const webrtc::VideoCodec* codec, int32_t cores, size_t payload) override {
    execution_->SetCores(cores);
    NativeBuiltinVp8Scope scope(execution_);
    return encoder_->InitEncode(codec, cores, payload);
  }
  int InitEncode(const webrtc::VideoCodec* codec, const Settings& settings) override {
    execution_->SetCores(settings.number_of_cores);
    NativeBuiltinVp8Scope scope(execution_);
    return encoder_->InitEncode(codec, settings);
  }
  int32_t RegisterEncodeCompleteCallback(webrtc::EncodedImageCallback* callback) override {
    NativeBuiltinVp8Scope scope(execution_);
    callback_.target = callback;
    return encoder_->RegisterEncodeCompleteCallback(callback ? &callback_ : nullptr);
  }
  int32_t Release() override {
    NativeBuiltinVp8Scope scope(execution_);
    return encoder_->Release();
  }
  int32_t Encode(const webrtc::VideoFrame& frame,
      const std::vector<webrtc::VideoFrameType>* types) override {
    NativeBuiltinVp8Scope scope(execution_);
    return encoder_->Encode(frame, types);
  }
  void SetRates(const RateControlParameters& parameters) override {
    NativeBuiltinVp8Scope scope(execution_);
    encoder_->SetRates(parameters);
  }
  void SetComplexity(std::span<const webrtc::VideoCodecComplexity> complexity,
      ComplexityControlMode mode) override {
    NativeBuiltinVp8Scope scope(execution_);
    encoder_->SetComplexity(complexity, mode);
  }
  void OnPacketLossRateUpdate(float value) override {
    NativeBuiltinVp8Scope scope(execution_);
    encoder_->OnPacketLossRateUpdate(value);
  }
  void OnRttUpdate(int64_t value) override {
    NativeBuiltinVp8Scope scope(execution_);
    encoder_->OnRttUpdate(value);
  }
  void OnLossNotification(const LossNotification& value) override {
    NativeBuiltinVp8Scope scope(execution_);
    encoder_->OnLossNotification(value);
  }
  EncoderInfo GetEncoderInfo() const override {
    NativeBuiltinVp8Scope scope(execution_);
    return encoder_->GetEncoderInfo();
  }
 private:
  class Callback final : public webrtc::EncodedImageCallback {
   public:
    Result OnEncodedImage(const webrtc::EncodedImage& image,
        const webrtc::CodecSpecificInfo* info) override {
      // Do not lend encoder provenance to application/SDK observer code or
      // unrelated nested products, including native decoders.
      NativeBuiltinVp8Scope scope(nullptr);
      return target->OnEncodedImage(image, info);
    }
    void OnFrameDropped(uint32_t timestamp, int spatial, bool end) override {
      NativeBuiltinVp8Scope scope(nullptr);
      target->OnFrameDropped(timestamp, spatial, end);
    }
    webrtc::EncodedImageCallback* target = nullptr;
  };
  std::shared_ptr<NativeBuiltinVp8Execution> execution_;
  Callback callback_;
  std::unique_ptr<webrtc::VideoEncoder> encoder_;
};
}  // namespace
std::unique_ptr<webrtc::VideoEncoder> retain_builtin_encoder_execution(
    const NativeVideoEncoderFactory& factory, const NativeEnvironment& selected,
    const webrtc::Environment& actual, const webrtc::SdpVideoFormat& format,
    std::unique_ptr<webrtc::VideoEncoder> encoder) noexcept {
  if (!encoder || !factory.builtin_factory() || !absl::EqualsIgnoreCase(format.name, "VP8")) return encoder;
  bool valid;
  auto execution = builtin_vp8_execution(selected, actual, valid);
  if (!valid) return nullptr;  // Never substitute native OS services on mismatch.
  if (!execution) return encoder;  // An unbound/native-only environment.
  return std::make_unique<ScopedBuiltinVp8Encoder>(std::move(encoder), std::move(execution));
}

struct NativeVideoEncoderProduct::State final : webrtc::EncodedImageCallback {
  VideoCreationRetention retention;
  std::unique_ptr<NativeEnvironment> environment_owner;
  webrtc::Environment environment;
  rust::Box<RustEncodedImageSink> observer;
  std::unique_ptr<webrtc::VideoEncoder> encoder;
  bool registered = false;
  State(VideoCreationRetention retained, std::unique_ptr<NativeEnvironment> owner,
        rust::Box<RustEncodedImageSink> sink)
      : retention(std::move(retained)), environment_owner(std::move(owner)),
        environment(environment_owner->environment()), observer(std::move(sink)) {}
  ~State() override { if (registered) Release(); }

  int32_t Release() {
    registered = false;
    const auto status = encoder->RegisterEncodeCompleteCallback(nullptr);
    const auto released = encoder->Release();
    return status != WEBRTC_VIDEO_CODEC_OK ? status : released;
  }

  Result OnEncodedImage(const webrtc::EncodedImage& image,
                        const webrtc::CodecSpecificInfo* info) override {
    const auto data = image.GetEncodedData();
    if (!data || !image.data() || image.size() > data->size())
      return Result(Result::ERROR_SEND_FAILED);
    FfiEncodedPicture picture{image._encodedWidth, image._encodedHeight,
                              image.RtpTimestamp(), image.IsKey(), UINT8_MAX, false};
    if (info && info->codecType == webrtc::kVideoCodecH264) {
      picture.h264_temporal_index = info->codecSpecific.H264.temporal_idx;
      picture.h264_base_layer_sync = info->codecSpecific.H264.base_layer_sync;
    }
    const auto accepted = encoded_sink_provider_frame(*observer, {image.data(), image.size()}, picture);
    return Result(accepted ? Result::OK : Result::ERROR_SEND_FAILED);
  }
  void OnFrameDropped(std::uint32_t, int, bool) override {}
};
NativeVideoEncoderProduct::NativeVideoEncoderProduct(std::unique_ptr<State> state) noexcept : state_(std::move(state)) {}
NativeVideoEncoderProduct::~NativeVideoEncoderProduct() = default;
const NativeVideoEncoderProduct::State& NativeVideoEncoderProduct::state() const noexcept { return *state_; }
NativeVideoEncoderProduct::State& NativeVideoEncoderProduct::state() noexcept { return *state_; }
std::unique_ptr<NativeVideoEncoderProduct> video_encoder_create_product(
    const NativeVideoEncoderFactory& factory, const NativeEnvironment& environment,
    rust::Box<Environment> retained, const FfiCodecFormat& input,
    StockVideoEncoding config, rust::Box<RustEncodedImageSink> sink) noexcept {
  const auto format = ToNative(input);
  if (config.width < 16 || config.width > 1280 || config.width % 2 ||
      config.height < 16 || config.height > 720 || config.height % 2 ||
      !config.bitrate_kbps || config.bitrate_kbps > config.max_bitrate_kbps ||
      config.max_bitrate_kbps > 1000 || !config.temporal_layers ||
      config.temporal_layers > 3) return nullptr;
  webrtc::VideoCodec codec;
  if (format.name == "H264") {
    codec.codecType = webrtc::kVideoCodecH264;
    *codec.H264() = {120, config.temporal_layers};
  } else if (format.name == "AV1" && config.temporal_layers == 1) {
    codec.codecType = webrtc::kVideoCodecAV1;
    codec.qpMax = 56;
    codec.SetScalabilityMode(webrtc::ScalabilityMode::kL1T1);
    *codec.AV1() = {false};
  } else {
    return nullptr;
  }
  codec.width = config.width;
  codec.height = config.height;
  codec.startBitrate = config.bitrate_kbps;
  codec.minBitrate = std::min(config.bitrate_kbps, 100u);
  codec.maxBitrate = config.max_bitrate_kbps;
  codec.maxFramerate = 30;
  auto retention = std::make_shared<rust::Box<Environment>>(std::move(retained));
  auto state = std::make_unique<NativeVideoEncoderProduct::State>(
      std::move(retention), clone_environment(environment), std::move(sink));
  // The builtin Create checks codec membership and constructs its adapter.
  // Unlike Query/Init, it does not invoke FuzzyMatch's format diagnostics.
  state->encoder = retain_builtin_encoder_execution(factory, *state->environment_owner,
      state->environment, format, factory.factory().Create(state->environment, format));
  if (!state->encoder || state->encoder->RegisterEncodeCompleteCallback(state.get()) != WEBRTC_VIDEO_CODEC_OK)
    return nullptr;
  state->registered = true;
  webrtc::VideoEncoder::Settings settings(webrtc::VideoEncoder::Capabilities(false), 1, 1200);
  if (state->encoder->InitEncode(&codec, settings) != WEBRTC_VIDEO_CODEC_OK)
    return nullptr;
  webrtc::VideoBitrateAllocation allocation;
  for (unsigned layer = 0; layer < config.temporal_layers; ++layer) {
    if (!allocation.SetBitrate(0, layer, config.bitrate_kbps * 1000 / config.temporal_layers))
      return nullptr;
  }
  state->encoder->SetRates(webrtc::VideoEncoder::RateControlParameters(allocation, codec.maxFramerate));
  return std::make_unique<NativeVideoEncoderProduct>(std::move(state));
}
std::int32_t video_encoder_product_encode(NativeVideoEncoderProduct& product, const NativeVideoFrame& frame, bool keyframe) noexcept {
  const std::vector<webrtc::VideoFrameType> types{keyframe ? webrtc::VideoFrameType::kVideoFrameKey : webrtc::VideoFrameType::kVideoFrameDelta};
  return product.state().encoder->Encode(frame.value, &types);
}
std::int32_t video_encoder_product_release(NativeVideoEncoderProduct& product) noexcept {
  return product.state().Release();
}

struct NativeVideoDecoderProduct::State final : webrtc::DecodedImageCallback {
  VideoCreationRetention retention;
  std::unique_ptr<NativeEnvironment> environment_owner;
  webrtc::Environment environment;
  std::unique_ptr<NativeVideoFrame> picture;
  std::unique_ptr<webrtc::VideoDecoder> decoder;
  bool registered = false;

  std::int32_t Decoded(webrtc::VideoFrame& frame) override {
    picture = std::make_unique<NativeVideoFrame>(frame);
    return WEBRTC_VIDEO_CODEC_OK;
  }
  std::int32_t Release() {
    registered = false;
    const auto status = decoder->RegisterDecodeCompleteCallback(nullptr);
    const auto released = decoder->Release();
    return status == WEBRTC_VIDEO_CODEC_OK ? released : status;
  }
  ~State() override { if (registered) Release(); }
  State(VideoCreationRetention retained, std::unique_ptr<NativeEnvironment> owner)
      : retention(std::move(retained)), environment_owner(std::move(owner)),
        environment(environment_owner->environment()) {}
};
NativeVideoDecoderProduct::NativeVideoDecoderProduct(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeVideoDecoderProduct::~NativeVideoDecoderProduct() = default;
const NativeVideoDecoderProduct::State &NativeVideoDecoderProduct::state() const noexcept { return *state_; }
NativeVideoDecoderProduct::State &NativeVideoDecoderProduct::state() noexcept { return *state_; }
std::unique_ptr<NativeVideoDecoderProduct> video_decoder_create_product(
    const NativeVideoDecoderFactory &factory, const NativeEnvironment &environment,
    rust::Box<Environment> retained, const FfiCodecFormat &input) noexcept {
  const auto format = ToNative(input);
  const auto type = webrtc::PayloadStringToCodecType(format.name);
  if (type != webrtc::kVideoCodecH264 && type != webrtc::kVideoCodecAV1 &&
      type != webrtc::kVideoCodecVP8 && type != webrtc::kVideoCodecVP9) return nullptr;
  auto retention = std::make_shared<rust::Box<Environment>>(std::move(retained));
  auto state = std::make_unique<NativeVideoDecoderProduct::State>(retention, clone_environment(environment));
  state->decoder = factory.factory().Create(state->environment, format);
  webrtc::VideoDecoder::Settings settings;
  settings.set_codec_type(type);
  settings.set_number_of_cores(1);
  settings.set_max_render_resolution(webrtc::RenderResolution(1280, 720));
  if (!state->decoder || !state->decoder->Configure(settings) ||
      state->decoder->RegisterDecodeCompleteCallback(state.get()) != WEBRTC_VIDEO_CODEC_OK)
    return nullptr;
  state->registered = true;
  return std::make_unique<NativeVideoDecoderProduct>(std::move(state));
}
std::unique_ptr<NativeVideoFrame> video_decoder_product_decode(
    NativeVideoDecoderProduct& product, rust::Slice<const std::uint8_t> data,
    std::uint32_t timestamp, bool keyframe, std::int32_t& status) noexcept {
  if (data.empty() || data.size() > static_cast<std::size_t>(std::numeric_limits<int>::max())) return nullptr;
  webrtc::EncodedImage image;
  image.SetEncodedData(webrtc::EncodedImageBuffer::Create(data.data(), data.size()));
  image.SetRtpTimestamp(timestamp);
  image.SetFrameType(keyframe ? webrtc::VideoFrameType::kVideoFrameKey
                              : webrtc::VideoFrameType::kVideoFrameDelta);
  // The stock software decoders deliver on this sequence during Decode.
  auto& state = product.state();
  status = state.decoder->Decode(image, 0);
  return std::move(state.picture);
}
std::int32_t video_decoder_product_release(NativeVideoDecoderProduct& product) noexcept {
  return product.state().Release();
}

NativeVideoEncoderFactory::NativeVideoEncoderFactory(
    std::unique_ptr<webrtc::VideoEncoderFactory> factory, bool builtin_factory) noexcept
    : factory_(std::move(factory)), builtin_factory_(builtin_factory) {}
NativeVideoEncoderFactory::~NativeVideoEncoderFactory() = default;
webrtc::VideoEncoderFactory &
NativeVideoEncoderFactory::factory() const noexcept {
  return *factory_;
}
NativeVideoDecoderFactory::NativeVideoDecoderFactory(
    std::unique_ptr<webrtc::VideoDecoderFactory> factory) noexcept
    : factory_(std::move(factory)) {}
NativeVideoDecoderFactory::~NativeVideoDecoderFactory() = default;
webrtc::VideoDecoderFactory &
NativeVideoDecoderFactory::factory() const noexcept {
  return *factory_;
}

std::unique_ptr<NativeVideoEncoderFactory>
new_video_encoder_factory(rust::Box<RustVideoEncoderFactory> factory,
                          const FfiCodecFormat& format, bool temporal) noexcept {
  return std::make_unique<NativeVideoEncoderFactory>(
      std::make_unique<RustEncoderFactory>(std::move(factory), ToNative(format), temporal), false);
}
namespace {
// One completed emission, including legacy emissions without a declared level.
// No payload/timestamp/SSRC join: Encode -> initial Transform is synchronous on
// ChannelSend's dedicated queue in the pinned PeerConnection audio pipeline.
struct OpusEmission {
  bool has_level = false;
  std::uint8_t level = 0;
  bool voice = true;
};
struct OpusEmissionSlot {
  std::mutex mutex;
  std::optional<OpusEmission> pending;
};
// Only installed through the provided PC sender setter, after AddTransceiver.
// PC voice streams are constructed with null transformers; registration and
// reset then run on the encoder queue. Arbitrary direct Call/AudioSendStream
// construction with a non-null transformer does NOT satisfy this invariant.
class OpusMetadataTransformer : public webrtc::FrameTransformerInterface {
 public:
  void Begin(webrtc::TaskQueueBase* queue,
             const std::shared_ptr<OpusEmissionSlot>& slot) {
    { std::lock_guard lock(slot->mutex); slot->pending.reset(); }
    if (!queue) return;
    std::lock_guard lock(mutex_);
    emissions_[queue] = slot;
  }
  void Clear(webrtc::TaskQueueBase* queue,
             const std::shared_ptr<OpusEmissionSlot>& slot) {
    { std::lock_guard lock(slot->mutex); slot->pending.reset(); }
    std::lock_guard lock(mutex_);
    const auto it = emissions_.find(queue);
    // An old encoder can be destroyed after its queue address is reused.
    // Never erase a replacement generation's registration.
    if (it != emissions_.end() && it->second.lock() == slot)
      emissions_.erase(it);
  }
  void Publish(const std::shared_ptr<OpusEmissionSlot>& slot,
               OpusEmission emission) {
    std::lock_guard lock(slot->mutex);
    slot->pending = emission;
  }
  void RegisterTransformedFrameCallback(
      webrtc::scoped_refptr<webrtc::TransformedFrameCallback> callback) override {
    auto* queue = webrtc::TaskQueueBase::Current();
    if (!queue || !callback) return;
    auto replacement = std::make_shared<StockFrameCallbackSlot>(std::move(callback));
    std::shared_ptr<StockFrameCallbackSlot> retired;
    {
      std::lock_guard lock(mutex_);
      retired = std::exchange(callbacks_[queue], std::move(replacement));
    }
    if (retired) retired->Retire();
  }
  void UnregisterTransformedFrameCallback() override {
    std::shared_ptr<StockFrameCallbackSlot> retired;
    {
      std::lock_guard lock(mutex_);
      const auto it = callbacks_.find(webrtc::TaskQueueBase::Current());
      if (it != callbacks_.end()) {
        retired = std::move(it->second);
        callbacks_.erase(it);
      }
    }
    if (retired) retired->Retire();
  }
  void Transform(
      std::unique_ptr<webrtc::TransformableFrameInterface> frame) override {
    const auto* queue = webrtc::TaskQueueBase::Current();
    std::shared_ptr<OpusEmissionSlot> slot;
    std::shared_ptr<StockFrameCallbackSlot> callback;
    {
      std::lock_guard lock(mutex_);
      if (auto it = emissions_.find(queue); it != emissions_.end())
        slot = it->second.lock();
      if (auto it = callbacks_.find(queue); it != callbacks_.end())
        callback = it->second;
    }
    std::optional<OpusEmission> emission;
    if (slot) {
      std::lock_guard lock(slot->mutex);
      emission = std::exchange(slot->pending, std::nullopt);
    }
    if (!emission || !callback || !frame ||
        frame->GetDirection() != webrtc::TransformableFrameInterface::Direction::kSender) {
      return;
    }
    if (emission->has_level) {
      auto* audio = static_cast<webrtc::TransformableAudioFrameInterface*>(frame.get());
      const bool voice = audio->Type() ==
          webrtc::TransformableAudioFrameInterface::FrameType::kAudioFrameSpeech;
      if (!audio->CanSetAudioLevel() || voice != emission->voice) {
        return;
      }
      audio->SetAudioLevel(emission->level);
    }
    // The slot admits only a live generation and pins unregister until the
    // native call returns without holding a lock across task posting.
    callback->OnTransformedFrame(std::move(frame));
  }
 private:
  std::mutex mutex_;
  std::unordered_map<const webrtc::TaskQueueBase*, std::weak_ptr<OpusEmissionSlot>>
      emissions_;
  std::unordered_map<const webrtc::TaskQueueBase*,
                     std::shared_ptr<StockFrameCallbackSlot>>
      callbacks_;
};
// This factory is exclusively for Opus-frame tracks. Ordinary PCM must use
// a separate peer factory: a PCM sentinel cannot be made collision-free.
class OpusCarrierEncoder final : public webrtc::AudioEncoder {
 public:
  OpusCarrierEncoder(webrtc::AudioEncoderFactory::Options options,
                     webrtc::scoped_refptr<OpusMetadataTransformer> transformer)
      : options_(std::move(options)), transformer_(std::move(transformer)) {}
  ~OpusCarrierEncoder() override { transformer_->Clear(queue_, emission_slot_); }

  int SampleRateHz() const override { return 48000; }
  // AudioEncoder::NumChannels describes INPUT, not the encoded Opus payload.
  // Match the private source layout so ACM never remixes the opaque bytes.
  size_t NumChannels() const override { return opus_carrier::kChannels; }
  size_t Num10MsFramesInNextPacket() const override {
    return next_slots_;
  }
  size_t Max10MsFramesInAPacket() const override { return 6; }
  int GetTargetBitrate() const override {
    return 32000;
  }
  void Reset() override {
    transformer_->Clear(queue_, emission_slot_);
    ReleasePacket();
    remaining_ = 0;
    bytes_.clear();
    first_timestamp_.reset();
  }
  std::optional<std::pair<webrtc::TimeDelta, webrtc::TimeDelta>>
  GetFrameLengthRange() const override {
    return std::pair(webrtc::TimeDelta::Millis(10),
                     webrtc::TimeDelta::Millis(60));
  }

 private:
  EncodedInfo EncodeImpl(std::uint32_t timestamp,
                         std::span<const std::int16_t> audio,
                         webrtc::Buffer* encoded) override {
    using namespace opus_carrier;
    auto* queue = webrtc::TaskQueueBase::Current();
    if (queue_ != queue) transformer_->Clear(queue_, emission_slot_);
    queue_ = queue;
    transformer_->Begin(queue_, emission_slot_);
    EncodedInfo info;
    auto block = std::span(reinterpret_cast<const std::uint8_t*>(audio.data()),
                           audio.size_bytes());
    const auto block_bytes = kBytesPerChannelBlock * kChannels;
    if (block.size() != block_bytes || !HasMagic(block)) {
      Reset();
      return info;
    }
    const auto length = Load16(block.data() + 8);
    const auto duration = Load16(block.data() + 10);
    const auto packet_timestamp = Load32(block.data() + 12);
    const auto checksum = Load32(block.data() + 16);
    const auto source = Load32(block.data() + 20);
    const auto packet = Load32(block.data() + 24);
    const auto recipient = Load32(block.data() + 28);
    const auto slot = block[32];
    const OpusEmission emission{block[35] != 0, block[33], block[34] != 0};
    if (block[35] > 1 || (emission.has_level && (block[33] > 127 || block[34] > 1))) {
      Reset();
      return info;
    }
    if (duration < 480 || duration > 2880 || duration % 480 != 0 ||
        !length || length > kMaxPayloadBytes ||
        length > (duration / 480) * (block_bytes - kHeaderBytes) ||
        slot >= duration / 480 || !source || !packet || !recipient) {
      Reset();
      return info;
    }
    // This native input copy has been consumed, even if reset or replacement
    // means it no longer belongs to a complete packet assembly. Never release
    // still-queued copies from another recipient or later slots on Reset.
    Acknowledge(source, packet, recipient, slot);
    if (slot == 0) {
      expected_bytes_ = length;
      next_slots_ = duration / 480;
      remaining_ = next_slots_;
      packet_timestamp_ = packet_timestamp;
      checksum_ = checksum;
      source_id_ = source;
      packet_id_ = packet;
      recipient_id_ = recipient;
      emission_ = emission;
      if (!first_timestamp_) {
        first_timestamp_ = packet_timestamp_;
        first_encoder_timestamp_ = timestamp;
      }
      bytes_.clear();
      bytes_.reserve(expected_bytes_);
    } else if (!remaining_ || source != source_id_ || packet != packet_id_ ||
               recipient != recipient_id_ || length != expected_bytes_ ||
               duration / 480 != next_slots_ ||
               slot != next_slots_ - remaining_ ||
               packet_timestamp != packet_timestamp_ || checksum != checksum_ ||
               emission.has_level != emission_.has_level ||
               (emission.has_level && (emission.level != emission_.level ||
                                       emission.voice != emission_.voice))) {
      Reset();
      return info;
    }
    block = block.subspan(kHeaderBytes);
    const auto needed = expected_bytes_ - bytes_.size();
    bytes_.insert(bytes_.end(), block.begin(),
                  block.begin() + std::min(needed, block.size()));
    if (--remaining_ != 0) return info;
    if (bytes_.size() != expected_bytes_ || Checksum(bytes_) != checksum_) {
      bytes_.clear();
      ReleasePacket();
      return info;
    }
    encoded->AppendData(bytes_.data(), bytes_.size());
    info.encoded_bytes = bytes_.size();
    info.encoded_timestamp = first_encoder_timestamp_ +
                             (packet_timestamp_ - *first_timestamp_);
    info.payload_type = options_.payload_type;
    info.encoder_type = CodecType::kOpus;
    if (emission_.has_level) info.speech = emission_.voice;
    transformer_->Publish(emission_slot_, emission_);
    bytes_.clear();
    ReleasePacket();
    return info;
  }

  void ReleasePacket() {
    source_id_ = 0;
    packet_id_ = 0;
    recipient_id_ = 0;
  }

  const webrtc::AudioEncoderFactory::Options options_;
  webrtc::scoped_refptr<OpusMetadataTransformer> transformer_;
  std::shared_ptr<OpusEmissionSlot> emission_slot_ = std::make_shared<OpusEmissionSlot>();
  webrtc::TaskQueueBase* queue_ = nullptr;
  OpusEmission emission_;
  std::vector<std::uint8_t> bytes_;
  std::optional<std::uint32_t> first_timestamp_;
  std::uint32_t first_encoder_timestamp_ = 0;
  std::uint32_t packet_timestamp_ = 0;
  std::uint32_t checksum_ = 0;
  std::uint32_t source_id_ = 0;
  std::uint32_t packet_id_ = 0;
  std::uint32_t recipient_id_ = 0;
  size_t expected_bytes_ = 0;
  size_t next_slots_ = 2;
  size_t remaining_ = 0;
};

class OpusCarrierFactory : public webrtc::AudioEncoderFactory {
 public:
  explicit OpusCarrierFactory(webrtc::scoped_refptr<OpusMetadataTransformer> transformer)
      : builtin_(webrtc::CreateBuiltinAudioEncoderFactory()),
        transformer_(std::move(transformer)) {}
  std::vector<webrtc::AudioCodecSpec> GetSupportedEncoders() override {
    std::vector<webrtc::AudioCodecSpec> opus;
    for (auto spec : builtin_->GetSupportedEncoders()) {
      if (IsOpus(spec.format)) {
        spec.format.parameters["stereo"] = "0";
        spec.info.num_channels = opus_carrier::kChannels;
        // Opus has one RFC 7587 RTP identity (opus/48000/2). The pinned
        // payload mapper ignores stereo fmtp when matching audio codecs, so
        // advertising stereo=0 and stereo=1 separately creates duplicate PTs.
        // Advertise the canonical format once. Private input dimensions do
        // not select or rewrite the genuine Opus payload's channel count.
        opus.push_back(std::move(spec));
      }
    }
    return opus;
  }
  std::optional<webrtc::AudioCodecInfo> QueryAudioEncoder(
      const webrtc::SdpAudioFormat& format) override {
    if (!IsOpus(format)) return std::nullopt;
    auto info = builtin_->QueryAudioEncoder(format);
    if (info) info->num_channels = opus_carrier::kChannels;
    return info;
  }
  std::unique_ptr<webrtc::AudioEncoder> Create(
      const webrtc::Environment&, const webrtc::SdpAudioFormat& format,
      Options options) override {
    if (!QueryAudioEncoder(format)) return nullptr;
    return std::make_unique<OpusCarrierEncoder>(
        std::move(options), transformer_);
  }
 private:
  static bool IsOpus(const webrtc::SdpAudioFormat& format) {
    return webrtc::SdpAudioFormat("opus", 48000, 2).Matches(format);
  }
 private:
  webrtc::scoped_refptr<webrtc::AudioEncoderFactory> builtin_;
  webrtc::scoped_refptr<OpusMetadataTransformer> transformer_;
};
} // namespace

webrtc::scoped_refptr<webrtc::AudioEncoderFactory> opus_carrier_factory(
    webrtc::scoped_refptr<webrtc::FrameTransformerInterface>& transformer) noexcept {
  auto metadata = webrtc::make_ref_counted<OpusMetadataTransformer>();
  transformer = metadata;
  return webrtc::make_ref_counted<OpusCarrierFactory>(std::move(metadata));
}

std::unique_ptr<NativeVideoEncoderFactory>
new_builtin_video_encoder_factory() noexcept {
  auto factory = webrtc::CreateBuiltinVideoEncoderFactory();
  return factory ? std::make_unique<NativeVideoEncoderFactory>(std::move(factory), true) : nullptr;
}

std::unique_ptr<NativeVideoDecoderFactory>
new_builtin_video_decoder_factory() noexcept {
  auto factory = webrtc::CreateBuiltinVideoDecoderFactory();
  return factory ? std::make_unique<NativeVideoDecoderFactory>(std::move(factory)) : nullptr;
}

rust::Vec<StockOpusPacket> encode_stock_opus(rust::Slice<const std::int16_t> pcm, bool stereo) noexcept {
  const std::size_t channels = stereo ? 2 : 1;
  const auto block = channels * 480;
  if (pcm.size() == 0 || pcm.size() % (2 * block) != 0) return {};
  auto env = webrtc::CreateEnvironment();
  auto factory = webrtc::CreateBuiltinAudioEncoderFactory();
  webrtc::AudioEncoderFactory::Options options;
  options.payload_type = 111;
  auto encoder = factory->Create(env, webrtc::SdpAudioFormat("opus", 48000, 2,
      {{"stereo", stereo ? "1" : "0"}}), options);
  if (!encoder || encoder->NumChannels() != channels || encoder->SampleRateHz() != 48000 ||
      encoder->Num10MsFramesInNextPacket() != 2) return {};
  if (stereo) {
    encoder->OnReceivedTargetAudioBitrate(128000);
    if (!encoder->SetDtx(false)) return {};
  }
  rust::Vec<StockOpusPacket> packets;
  std::span<const std::int16_t> samples(pcm.data(), pcm.size());
  for (std::size_t offset = 0; offset < samples.size(); offset += block) {
    webrtc::Buffer bytes;
    auto info = encoder->Encode(static_cast<std::uint32_t>(offset / channels), samples.subspan(offset, block), &bytes);
    if (info.encoded_bytes != bytes.size() || !info.redundant.empty()) return {};
    if (bytes.empty()) continue;
    StockOpusPacket packet{};
    packet.timestamp = info.encoded_timestamp;
    packet.payload.reserve(bytes.size());
    for (auto byte : bytes) packet.payload.push_back(byte);
    packets.push_back(std::move(packet));
  }
  return packets;
}

rust::Vec<std::int16_t> decode_stock_opus(rust::Slice<const std::uint8_t> payload, std::uint32_t timestamp) noexcept {
  if (payload.size() == 0 || payload.size() > INT32_MAX) return {};
  auto env = webrtc::CreateEnvironment();
  auto factory = webrtc::CreateBuiltinAudioDecoderFactory();
  auto decoder = factory->Create(env, webrtc::SdpAudioFormat("opus", 48000, 2, {{"stereo", "0"}}));
  if (!decoder || decoder->SampleRateHz() != 48000 || decoder->Channels() != 1) return {};
  auto frames = decoder->ParsePayload(webrtc::Buffer(payload.data(), payload.size()), timestamp);
  if (frames.size() != 1 || !frames.front().frame || frames.front().timestamp != timestamp) return {};
  std::array<std::int16_t, 5760> pcm;  // Maximum Opus duration at 48 kHz.
  if (frames.front().frame->Duration() > pcm.size()) return {};
  auto result = frames.front().frame->Decode(pcm);
  if (!result || result->num_decoded_samples > pcm.size()) return {};
  rust::Vec<std::int16_t> samples;
  samples.reserve(result->num_decoded_samples);
  for (auto sample : std::span(pcm).first(result->num_decoded_samples)) samples.push_back(sample);
  return samples;
}

bool video_scalability_mode_valid(rust::Str name) noexcept {
  return webrtc::ScalabilityModeStringToEnum(std::string(name)).has_value();
}

bool same_video_codec(const FfiCodecFormat& offer, const FfiCodecFormat& requested) noexcept {
  return Matches(ToNative(offer), ToNative(requested));
}
std::uint32_t
native_encoded_frame_width(const NativeEncodedVideoFrame &frame) noexcept {
  return frame.state().width;
}
std::uint32_t
native_encoded_frame_height(const NativeEncodedVideoFrame &frame) noexcept {
  return frame.state().height;
}
std::uint32_t native_encoded_frame_rtp_timestamp(
    const NativeEncodedVideoFrame &frame) noexcept {
  return frame.state().rtp_timestamp;
}
bool native_encoded_frame_key(const NativeEncodedVideoFrame &frame) noexcept {
  return frame.state().key_frame;
}
std::int32_t
native_encoded_frame_qp(const NativeEncodedVideoFrame &frame) noexcept {
  return frame.state().qp;
}
rust::Vec<std::uint8_t>
native_encoded_frame_data(const NativeEncodedVideoFrame &frame) noexcept {
  return ToRust(frame.state().data);
}

bool encoded_callback_emit(const NativeEncodedImageCallback &callback,
                           rust::Slice<const std::uint8_t> data,
                           std::uint32_t width, std::uint32_t height,
                           std::uint32_t rtp_timestamp, bool key_frame,
                           std::int32_t qp,
                           const FfiEncodedVideoMetadata &metadata) noexcept {
  if (!callback.target || metadata.simulcast_index < -1 ||
      static_cast<std::size_t>(std::max(0, metadata.simulcast_index)) >= callback.configured_streams)
    return false;
  webrtc::EncodedImage image;
  image.SetEncodedData(
      webrtc::EncodedImageBuffer::Create(data.data(), data.size()));
  image._encodedWidth = width;
  image._encodedHeight = height;
  image.SetRtpTimestamp(rtp_timestamp);
  image.SetFrameType(key_frame ? webrtc::VideoFrameType::kVideoFrameKey
                               : webrtc::VideoFrameType::kVideoFrameDelta);
  image.qp_ = qp;
  if (metadata.simulcast_index >= static_cast<int>(webrtc::kMaxSimulcastStreams) ||
      metadata.temporal_index < -1 ||
      metadata.temporal_index >= static_cast<int>(webrtc::kMaxTemporalStreams))
    return false;
  if (metadata.simulcast_index >= 0)
    image.SetSimulcastIndex(metadata.simulcast_index);
  if (metadata.temporal_index >= 0)
    image.SetTemporalIndex(metadata.temporal_index);
  const auto codec = callback.codec_type;
  if (!((metadata.codec == 1 && codec == webrtc::kVideoCodecVP8) ||
        (metadata.codec == 3 && codec == webrtc::kVideoCodecH264) ||
        (metadata.codec == 4 && codec == webrtc::kVideoCodecAV1)))
    return false;
  webrtc::CodecSpecificInfo info;
  info.codecType = codec;
  info.end_of_picture = true;
  const auto temporal = metadata.temporal_index < 0
      ? webrtc::kNoTemporalIdx : metadata.temporal_index;
  if (codec == webrtc::kVideoCodecH264) {
    auto &h264 = info.codecSpecific.H264;
    h264.packetization_mode = callback.h264_packetization_mode;
    h264.temporal_idx = temporal;
    h264.base_layer_sync = metadata.layer_sync;
    h264.idr_frame = key_frame;
  } else if (codec == webrtc::kVideoCodecVP8) {
    auto &vp8 = info.codecSpecific.VP8;
    vp8.nonReference = metadata.non_reference;
    vp8.temporalIdx = temporal;
    vp8.layerSync = metadata.layer_sync;
    vp8.keyIdx = metadata.key_index;
  }
  const auto result = callback.target->OnEncodedImage(image, &info);
  return result.error == webrtc::EncodedImageCallback::Result::OK;
}
bool encoded_callback_dropped(const NativeEncodedImageCallback& callback, std::uint32_t timestamp, std::int32_t spatial_id, bool end) noexcept {
  if (!callback.target) return false;
  callback.target->OnFrameDropped(timestamp, spatial_id, end);
  return true;
}
} // namespace pulsebeam::webrtc_sys
