#pragma once
#include <cstdint>
#include <memory>
#include <optional>
#include <utility>
#include "api/rtp_parameters.h"
#include "api/rtp_transceiver_interface.h"
#include "rust/cxx.h"
namespace pulsebeam::webrtc_sys {
rust::String rtp_media_type_string(std::int32_t type, bool& valid) noexcept;
struct FfiRtpEncodingFields;
class NativeRtpSender;

class NativeRtpEncoding final {
 public:
  explicit NativeRtpEncoding(webrtc::RtpEncodingParameters value) : value_(std::move(value)) {}
  const webrtc::RtpEncodingParameters& value() const noexcept { return value_; }
  webrtc::RtpEncodingParameters& value() noexcept { return value_; }
 private:
  webrtc::RtpEncodingParameters value_;
};
std::unique_ptr<NativeRtpEncoding> rtp_encoding_default() noexcept;
std::unique_ptr<NativeRtpEncoding> rtp_encoding_clone(const NativeRtpEncoding& source) noexcept;
void rtp_encoding_assign(NativeRtpEncoding& target, const NativeRtpEncoding& source) noexcept;
bool rtp_encoding_equal(const NativeRtpEncoding& lhs, const NativeRtpEncoding& rhs) noexcept;
FfiRtpEncodingFields rtp_encoding_fields(const NativeRtpEncoding& value) noexcept;
void rtp_encoding_set_ssrc(NativeRtpEncoding& value, bool present, std::uint32_t input) noexcept;
void rtp_encoding_set_max_bitrate_bps(NativeRtpEncoding& value, bool present, int input) noexcept;
void rtp_encoding_set_max_framerate(NativeRtpEncoding& value, bool present, double input) noexcept;
void rtp_encoding_set_num_temporal_layers(NativeRtpEncoding& value, bool present, int input) noexcept;
void rtp_encoding_set_scale_resolution_down_by(NativeRtpEncoding& value, bool present, double input) noexcept;
void rtp_encoding_set_active(NativeRtpEncoding& value, bool input) noexcept;
void rtp_encoding_set_rid(NativeRtpEncoding& value, rust::Slice<const std::uint8_t> rid) noexcept;
void rtp_encoding_set_scalability_mode(NativeRtpEncoding& value, bool present, rust::Slice<const std::uint8_t> mode) noexcept;

class NativeRtpTransceiverInit final {
 public:
  explicit NativeRtpTransceiverInit(const webrtc::RtpTransceiverInit& value) : value_(value) {}
  const webrtc::RtpTransceiverInit& value() const noexcept { return value_; }
  webrtc::RtpTransceiverInit& value() noexcept { return value_; }
 private:
  webrtc::RtpTransceiverInit value_;
};
std::unique_ptr<NativeRtpTransceiverInit> rtp_transceiver_init_default() noexcept;
std::unique_ptr<NativeRtpTransceiverInit> rtp_transceiver_init_clone(const NativeRtpTransceiverInit& source) noexcept;
void rtp_transceiver_init_assign(NativeRtpTransceiverInit& target, const NativeRtpTransceiverInit& source) noexcept;
std::int32_t rtp_transceiver_init_direction(const NativeRtpTransceiverInit& value) noexcept;
void rtp_transceiver_init_set_direction(NativeRtpTransceiverInit& value, std::int32_t direction) noexcept;
std::size_t rtp_transceiver_init_encodings_len(const NativeRtpTransceiverInit& value) noexcept;
std::unique_ptr<NativeRtpEncoding> rtp_transceiver_init_encoding_get(const NativeRtpTransceiverInit& value, std::size_t index) noexcept;
void rtp_transceiver_init_encodings_clear(NativeRtpTransceiverInit& value) noexcept;
void rtp_transceiver_init_encoding_add(NativeRtpTransceiverInit& value, const NativeRtpEncoding& encoding) noexcept;

class NativePeerConnectionFactory;
class NativeRtpCodecCapability final {
 public:
  explicit NativeRtpCodecCapability(webrtc::RtpCodecCapability value) : value_(std::move(value)) {}
  const webrtc::RtpCodecCapability& value() const noexcept { return value_; }
 private:
  webrtc::RtpCodecCapability value_;
};
struct FfiRtpCodecCapabilityFields;
FfiRtpCodecCapabilityFields rtp_codec_capability_fields(webrtc::RtpCodecCapability codec) noexcept;
rust::Vec<FfiRtpCodecCapabilityFields> factory_rtp_capabilities_value(
    const NativePeerConnectionFactory& factory, std::int32_t kind, bool sender) noexcept;
rust::Vec<std::uint8_t> rtp_direction_string(std::int32_t direction) noexcept;
rust::Vec<std::uint8_t> rtp_scalability_modes_all() noexcept;
rust::Vec<std::uint8_t> rtp_scalability_mode_string(bool present, std::uint8_t mode, bool& valid) noexcept;
class NativeRtpParameters final {
 public:
  explicit NativeRtpParameters(webrtc::RtpParameters value) : value_(std::move(value)) {}
  const webrtc::RtpParameters& value() const noexcept { return value_; }
  webrtc::RtpParameters& value() noexcept { return value_; }
 private:
  webrtc::RtpParameters value_;
};
std::unique_ptr<NativeRtpParameters> rtp_sender_parameters_value(const NativeRtpSender& sender) noexcept;
struct FfiRtcpParametersFields;
FfiRtcpParametersFields rtp_parameters_rtcp(const NativeRtpParameters& value) noexcept;
std::size_t rtp_parameters_encodings_len(const NativeRtpParameters& value) noexcept;
std::unique_ptr<NativeRtpEncoding> rtp_parameters_encodings_get(const NativeRtpParameters& value, std::size_t index) noexcept;
void rtp_parameters_encodings_clear(NativeRtpParameters& value) noexcept;
void rtp_parameters_encodings_add(NativeRtpParameters& value, const NativeRtpEncoding& element) noexcept;
}
