#pragma once
#include <cstdint>
#include <memory>
#include <optional>
#include <utility>
#include "api/priority.h"
#include "api/rtp_parameters.h"
#include <vector>
#include "api/rtp_transceiver_interface.h"
#include "api/video/resolution.h"
#include "rust/cxx.h"
namespace pulsebeam::webrtc_sys {
struct FfiRtpResolutionPair;
class NativeRtpResolution final {
 public:
  explicit NativeRtpResolution(webrtc::Resolution value) : value_(value) {}
  const webrtc::Resolution& value() const noexcept { return value_; }
  webrtc::Resolution& value() noexcept { return value_; }
 private:
  webrtc::Resolution value_;
};
std::unique_ptr<NativeRtpResolution> rtp_resolution_new(std::int32_t width, std::int32_t height) noexcept;
std::unique_ptr<NativeRtpResolution> rtp_resolution_clone(const NativeRtpResolution& source) noexcept;
void rtp_resolution_assign(NativeRtpResolution& target, const NativeRtpResolution& source) noexcept;
bool rtp_resolution_equal(const NativeRtpResolution& lhs, const NativeRtpResolution& rhs) noexcept;
std::int32_t rtp_resolution_width(const NativeRtpResolution& value) noexcept;
std::int32_t rtp_resolution_height(const NativeRtpResolution& value) noexcept;
void rtp_resolution_set_width(NativeRtpResolution& value, std::int32_t width) noexcept;
void rtp_resolution_set_height(NativeRtpResolution& value, std::int32_t height) noexcept;
std::int32_t rtp_resolution_pixel_count(const NativeRtpResolution& value, bool& valid) noexcept;
FfiRtpResolutionPair rtp_resolution_to_pair(const NativeRtpResolution& value) noexcept;

rust::String rtp_media_type_string(std::int32_t type, bool& valid) noexcept;
struct FfiRtpEncodingFields;
class NativeRtpSender;
class NativeRtpReceiver;

class NativeRtpEncoding final {
 public:
  explicit NativeRtpEncoding(webrtc::RtpEncodingParameters value) : value_(std::move(value)) {}
  const webrtc::RtpEncodingParameters& value() const noexcept { return value_; }
  webrtc::RtpEncodingParameters& value() noexcept { return value_; }
 private:
  webrtc::RtpEncodingParameters value_;
};
class NativeRtpEncodingList final {
 public:
  explicit NativeRtpEncodingList(std::vector<webrtc::RtpEncodingParameters> value) : value_(std::move(value)) {}
  const std::vector<webrtc::RtpEncodingParameters>& value() const noexcept { return value_; }
 private:
  std::vector<webrtc::RtpEncodingParameters> value_;
};
std::unique_ptr<NativeRtpEncoding> rtp_encoding_default() noexcept;
std::unique_ptr<NativeRtpEncoding> rtp_encoding_clone(const NativeRtpEncoding& source) noexcept;
void rtp_encoding_assign(NativeRtpEncoding& target, const NativeRtpEncoding& source) noexcept;
bool rtp_encoding_equal(const NativeRtpEncoding& lhs, const NativeRtpEncoding& rhs) noexcept;
FfiRtpEncodingFields rtp_encoding_fields(const NativeRtpEncoding& value) noexcept;
void rtp_encoding_set_ssrc(NativeRtpEncoding& value, bool present, std::uint32_t input) noexcept;
void rtp_encoding_set_bitrate_priority(NativeRtpEncoding& value, double input) noexcept;
void rtp_encoding_set_network_priority(NativeRtpEncoding& value, std::int32_t input) noexcept;
void rtp_encoding_set_max_bitrate_bps(NativeRtpEncoding& value, bool present, int input) noexcept;
void rtp_encoding_set_min_bitrate_bps(NativeRtpEncoding& value, bool present, int input) noexcept;
void rtp_encoding_set_max_framerate(NativeRtpEncoding& value, bool present, double input) noexcept;
void rtp_encoding_set_num_temporal_layers(NativeRtpEncoding& value, bool present, int input) noexcept;
void rtp_encoding_set_scale_resolution_down_by(NativeRtpEncoding& value, bool present, double input) noexcept;
void rtp_encoding_set_active(NativeRtpEncoding& value, bool input) noexcept;
void rtp_encoding_set_request_key_frame(NativeRtpEncoding& value, bool input) noexcept;
void rtp_encoding_set_adaptive_ptime(NativeRtpEncoding& value, bool input) noexcept;
void rtp_encoding_set_csrcs(NativeRtpEncoding& value, bool present, rust::Slice<const std::uint32_t> csrcs) noexcept;
void rtp_encoding_set_rid(NativeRtpEncoding& value, rust::Slice<const std::uint8_t> rid) noexcept;
void rtp_encoding_set_scalability_mode(NativeRtpEncoding& value, bool present, rust::Slice<const std::uint8_t> mode) noexcept;
std::unique_ptr<NativeRtpResolution> rtp_encoding_scale_to(const NativeRtpEncoding& value) noexcept;
void rtp_encoding_set_scale_to(NativeRtpEncoding& value, const NativeRtpResolution& resolution) noexcept;
void rtp_encoding_clear_scale_to(NativeRtpEncoding& value) noexcept;
std::size_t rtp_encoding_list_len(const NativeRtpEncodingList& values) noexcept;
std::unique_ptr<NativeRtpEncoding> rtp_encoding_list_get(const NativeRtpEncodingList& values, std::size_t index) noexcept;
std::unique_ptr<NativeRtpEncodingList> rtp_sender_initial_encodings(const NativeRtpSender& sender) noexcept;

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
  webrtc::RtpCodecCapability& value() noexcept { return value_; }
 private:
  webrtc::RtpCodecCapability value_;
};
class NativeRtpCapabilities final {
 public:
  explicit NativeRtpCapabilities(webrtc::RtpCapabilities value) : value_(std::move(value)) {}
  const webrtc::RtpCapabilities& value() const noexcept { return value_; }
  webrtc::RtpCapabilities& value() noexcept { return value_; }
 private:
  webrtc::RtpCapabilities value_;
};
std::unique_ptr<NativeRtpCapabilities> rtp_capabilities_default() noexcept;
std::unique_ptr<NativeRtpCapabilities> rtp_capabilities_clone(const NativeRtpCapabilities& value) noexcept;
void rtp_capabilities_assign(NativeRtpCapabilities& target, const NativeRtpCapabilities& source) noexcept;
bool rtp_capabilities_equal(const NativeRtpCapabilities& lhs, const NativeRtpCapabilities& rhs) noexcept;
struct FfiRtpCodecCapabilityFields;
FfiRtpCodecCapabilityFields rtp_codec_capability_fields(const NativeRtpCodecCapability& value) noexcept;
std::unique_ptr<NativeRtpCapabilities> factory_rtp_capabilities_value(const NativePeerConnectionFactory& factory, std::int32_t kind, bool sender) noexcept;
rust::Vec<std::uint8_t> rtp_direction_string(std::int32_t direction) noexcept;
rust::Vec<std::uint8_t> rtp_scalability_modes_all() noexcept;
rust::Vec<std::uint8_t> rtp_scalability_mode_string(bool present, std::uint8_t mode, bool& valid) noexcept;
std::size_t rtp_capabilities_codecs_len(const NativeRtpCapabilities& value) noexcept;
std::unique_ptr<NativeRtpCodecCapability> rtp_capabilities_codecs_get(const NativeRtpCapabilities& value, std::size_t index) noexcept;
void rtp_capabilities_codecs_clear(NativeRtpCapabilities& value) noexcept;
void rtp_capabilities_codecs_add(NativeRtpCapabilities& value, const NativeRtpCodecCapability& element) noexcept;
class NativeRtpParameters final {
 public:
  explicit NativeRtpParameters(webrtc::RtpParameters value) : value_(std::move(value)) {}
  const webrtc::RtpParameters& value() const noexcept { return value_; }
  webrtc::RtpParameters& value() noexcept { return value_; }
 private:
  webrtc::RtpParameters value_;
};
std::unique_ptr<NativeRtpParameters> rtp_sender_parameters_value(const NativeRtpSender& sender) noexcept;
bool rtp_receiver_set_jitter_buffer_minimum_delay(const NativeRtpReceiver& receiver, bool present, double seconds) noexcept;
struct FfiRtcpParametersFields;
FfiRtcpParametersFields rtp_parameters_rtcp(const NativeRtpParameters& value) noexcept;
std::size_t rtp_parameters_encodings_len(const NativeRtpParameters& value) noexcept;
std::unique_ptr<NativeRtpEncoding> rtp_parameters_encodings_get(const NativeRtpParameters& value, std::size_t index) noexcept;
void rtp_parameters_encodings_clear(NativeRtpParameters& value) noexcept;
void rtp_parameters_encodings_add(NativeRtpParameters& value, const NativeRtpEncoding& element) noexcept;
}
