#pragma once

#include <algorithm>
#include <memory>
#include <optional>
#include <span>
#include <utility>

#include "api/video_codecs/video_decoder.h"
#include "api/video_codecs/video_decoder_factory.h"
#include "api/video_codecs/video_encoder.h"
#include "api/video_codecs/video_encoder_factory.h"

namespace pulsebeam::webrtc_sys {

class ControlledEncoder final : public webrtc::VideoEncoder {
 public:
  explicit ControlledEncoder(std::unique_ptr<webrtc::VideoEncoder> encoder)
      : encoder_(std::move(encoder)) {}

  void SetFecControllerOverride(webrtc::FecControllerOverride* controller) override {
    encoder_->SetFecControllerOverride(controller);
  }
  int32_t InitEncode(const webrtc::VideoCodec* codec, int32_t, size_t payload) override {
    return encoder_->InitEncode(codec, 1, payload);
  }
  int InitEncode(const webrtc::VideoCodec* codec, const Settings& settings) override {
    auto bounded = settings;
    bounded.number_of_cores = 1;
    bounded.encoder_thread_limit = std::min(bounded.encoder_thread_limit.value_or(1), 1);
    return encoder_->InitEncode(codec, bounded);
  }
  int32_t RegisterEncodeCompleteCallback(webrtc::EncodedImageCallback* callback) override {
    return encoder_->RegisterEncodeCompleteCallback(callback);
  }
  int32_t Release() override { return encoder_->Release(); }
  int32_t Encode(const webrtc::VideoFrame& frame,
                 const std::vector<webrtc::VideoFrameType>* types) override {
    return encoder_->Encode(frame, types);
  }
  void SetRates(const RateControlParameters& parameters) override {
    encoder_->SetRates(parameters);
  }
  void SetComplexity(std::span<const webrtc::VideoCodecComplexity> complexity,
                     ComplexityControlMode mode) override {
    encoder_->SetComplexity(complexity, mode);
  }
  void OnPacketLossRateUpdate(float loss) override {
    encoder_->OnPacketLossRateUpdate(loss);
  }
  void OnRttUpdate(int64_t rtt_ms) override { encoder_->OnRttUpdate(rtt_ms); }
  void OnLossNotification(const LossNotification& notification) override {
    encoder_->OnLossNotification(notification);
  }
  EncoderInfo GetEncoderInfo() const override { return encoder_->GetEncoderInfo(); }

 private:
  std::unique_ptr<webrtc::VideoEncoder> encoder_;
};

class ControlledDecoder final : public webrtc::VideoDecoder {
 public:
  explicit ControlledDecoder(std::unique_ptr<webrtc::VideoDecoder> decoder)
      : decoder_(std::move(decoder)) {}

  bool Configure(const Settings& settings) override {
    auto bounded = settings;
    bounded.set_number_of_cores(1);
    return decoder_->Configure(bounded);
  }
  int32_t Decode(const webrtc::EncodedImage& image, int64_t render_ms) override {
    return decoder_->Decode(image, render_ms);
  }
  int32_t Decode(const webrtc::EncodedImage& image, bool missing,
                 int64_t render_ms) override {
    return decoder_->Decode(image, missing, render_ms);
  }
  int32_t RegisterDecodeCompleteCallback(webrtc::DecodedImageCallback* callback) override {
    return decoder_->RegisterDecodeCompleteCallback(callback);
  }
  int32_t Release() override { return decoder_->Release(); }
  DecoderInfo GetDecoderInfo() const override { return decoder_->GetDecoderInfo(); }
  const char* ImplementationName() const override {
    return decoder_->ImplementationName();
  }

 private:
  std::unique_ptr<webrtc::VideoDecoder> decoder_;
};

class ControlledEncoderFactory final : public webrtc::VideoEncoderFactory {
 public:
  explicit ControlledEncoderFactory(std::unique_ptr<webrtc::VideoEncoderFactory> factory)
      : factory_(std::move(factory)) {}

  std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override {
    return factory_->GetSupportedFormats();
  }
  std::vector<webrtc::SdpVideoFormat> GetImplementations() const override {
    return factory_->GetImplementations();
  }
  CodecSupport QueryCodecSupport(
      const webrtc::SdpVideoFormat& format,
      std::optional<std::string> scalability) const override {
    return factory_->QueryCodecSupport(format, std::move(scalability));
  }
  CodecSupport QueryCodecSupport(
      const webrtc::SdpVideoFormat& format,
      std::optional<std::string> scalability,
      std::optional<webrtc::Resolution> resolution) const override {
    return factory_->QueryCodecSupport(format, std::move(scalability), resolution);
  }
  std::unique_ptr<webrtc::VideoEncoder> Create(
      const webrtc::Environment& environment,
      const webrtc::SdpVideoFormat& format) override {
    auto encoder = factory_->Create(environment, format);
    if (!encoder) return nullptr;
    return std::make_unique<ControlledEncoder>(std::move(encoder));
  }
  std::unique_ptr<EncoderSelectorInterface> GetEncoderSelector() const override {
    return factory_->GetEncoderSelector();
  }

 private:
  std::unique_ptr<webrtc::VideoEncoderFactory> factory_;
};

class SessionDecoderFactory final : public webrtc::VideoDecoderFactory {
 public:
  SessionDecoderFactory(std::unique_ptr<webrtc::VideoDecoderFactory> factory,
                        bool controlled, bool h264_level_4)
      : factory_(std::move(factory)), controlled_(controlled), h264_level_4_(h264_level_4) {}

  std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override {
    auto formats = factory_->GetSupportedFormats();
    if (!h264_level_4_) return formats;
    // Codec preferences cannot raise the level advertised by a factory.
    // Replace only the opted-in mode 1 CB format, never add a second PT.
    for (auto& format : formats) {
      if (format.name != "H264") continue;
      const auto mode = format.parameters.find("packetization-mode");
      auto profile = format.parameters.find("profile-level-id");
      if (mode == format.parameters.end() || mode->second != "1" ||
          profile == format.parameters.end() || profile->second != "42e01f")
        continue;
      profile->second = "42e028";
      if (!factory_->QueryCodecSupport(format, false).is_supported)
        profile->second = "42e01f";
    }
    return formats;
  }
  CodecSupport QueryCodecSupport(const webrtc::SdpVideoFormat& format,
                                  bool reference_scaling) const override {
    return factory_->QueryCodecSupport(format, reference_scaling);
  }
  CodecSupport QueryCodecSupport(
      const webrtc::SdpVideoFormat& format, bool reference_scaling,
      std::optional<webrtc::Resolution> resolution) const override {
    return factory_->QueryCodecSupport(format, reference_scaling, resolution);
  }
  std::unique_ptr<webrtc::VideoDecoder> Create(
      const webrtc::Environment& environment,
      const webrtc::SdpVideoFormat& format) override {
    auto decoder = factory_->Create(environment, format);
    if (!decoder || !controlled_) return decoder;
    return std::make_unique<ControlledDecoder>(std::move(decoder));
  }

 private:
  std::unique_ptr<webrtc::VideoDecoderFactory> factory_;
  const bool controlled_;
  const bool h264_level_4_;
};

}  // namespace pulsebeam::webrtc_sys
