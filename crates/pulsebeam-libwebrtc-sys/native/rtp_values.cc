#include "pulsebeam-webrtc-sys/native/rtp_values.h"
#include "pulsebeam-webrtc-sys/src/lib.rs.h"
#include <limits>
#include "absl/strings/str_format.h"
namespace pulsebeam::webrtc_sys {
static_assert(std::numeric_limits<int>::digits == 31);
std::unique_ptr<NativeRtpResolution> rtp_resolution_new(std::int32_t width, std::int32_t height) noexcept {
  return std::make_unique<NativeRtpResolution>(webrtc::Resolution{width, height});
}
std::unique_ptr<NativeRtpResolution> rtp_resolution_clone(const NativeRtpResolution& source) noexcept { return std::make_unique<NativeRtpResolution>(source.value()); }
void rtp_resolution_assign(NativeRtpResolution& target, const NativeRtpResolution& source) noexcept { target.value() = source.value(); }
bool rtp_resolution_equal(const NativeRtpResolution& lhs, const NativeRtpResolution& rhs) noexcept { return lhs.value() == rhs.value(); }
std::int32_t rtp_resolution_width(const NativeRtpResolution& value) noexcept { return value.value().width; }
std::int32_t rtp_resolution_height(const NativeRtpResolution& value) noexcept { return value.value().height; }
void rtp_resolution_set_width(NativeRtpResolution& value, std::int32_t width) noexcept { value.value().width = width; }
void rtp_resolution_set_height(NativeRtpResolution& value, std::int32_t height) noexcept { value.value().height = height; }
std::int32_t rtp_resolution_pixel_count(const NativeRtpResolution& value, bool& valid) noexcept {
  // Widen only for a consumption-point overflow check. Negative/zero metadata
  // remain constructible and all representable SDK products are accepted.
  const auto product = static_cast<std::int64_t>(value.value().width) * static_cast<std::int64_t>(value.value().height);
  valid = product >= std::numeric_limits<int>::min() && product <= std::numeric_limits<int>::max();
  if (!valid) return 0;
  return value.value().PixelCount();
}
FfiRtpResolutionPair rtp_resolution_to_pair(const NativeRtpResolution& value) noexcept {
  const auto pair = value.value().ToPair();
  FfiRtpResolutionPair output;
  output.first = pair.first;
  output.second = pair.second;
  return output;
}

namespace {
absl::string_view RtpView(rust::Slice<const std::uint8_t> bytes) noexcept { return {reinterpret_cast<const char*>(bytes.data()), bytes.size()}; }
rust::Vec<std::uint8_t> RtpBytes(absl::string_view bytes) noexcept {
  rust::Vec<std::uint8_t> output; output.reserve(bytes.size());
  for (unsigned char byte : bytes) output.push_back(byte);
  return output;
}
bool MimeKind(webrtc::MediaType kind) noexcept { return kind == webrtc::MediaType::AUDIO || kind == webrtc::MediaType::VIDEO || kind == webrtc::MediaType::DATA; }
}

rust::String rtp_media_type_string(std::int32_t type, bool& valid) noexcept {
  const auto value = static_cast<webrtc::MediaType>(type); valid = MimeKind(value);
  if (!valid) return rust::String();
  return rust::String(absl::StrFormat("%v", value));
}
std::unique_ptr<NativeRtpEncoding> rtp_encoding_default() noexcept { return std::make_unique<NativeRtpEncoding>(webrtc::RtpEncodingParameters()); }
std::unique_ptr<NativeRtpEncoding> rtp_encoding_clone(const NativeRtpEncoding& source) noexcept { return std::make_unique<NativeRtpEncoding>(source.value()); }
void rtp_encoding_assign(NativeRtpEncoding& target, const NativeRtpEncoding& source) noexcept { target.value() = source.value(); }
bool rtp_encoding_equal(const NativeRtpEncoding& lhs, const NativeRtpEncoding& rhs) noexcept { return lhs.value() == rhs.value(); }
FfiRtpEncodingFields rtp_encoding_fields(const NativeRtpEncoding& value) noexcept {
  FfiRtpEncodingFields out; const auto& sdk = value.value();
  out.has_ssrc = sdk.ssrc.has_value(); out.ssrc = sdk.ssrc.value_or(0);
  out.bitrate_priority = sdk.bitrate_priority;
  out.network_priority = static_cast<std::int32_t>(sdk.network_priority);
  out.has_max_bitrate_bps = sdk.max_bitrate_bps.has_value(); out.max_bitrate_bps = sdk.max_bitrate_bps.value_or(0);
  out.has_min_bitrate_bps = sdk.min_bitrate_bps.has_value(); out.min_bitrate_bps = sdk.min_bitrate_bps.value_or(0);
  out.has_max_framerate = sdk.max_framerate.has_value(); out.max_framerate = sdk.max_framerate.value_or(0);
  out.has_num_temporal_layers = sdk.num_temporal_layers.has_value(); out.num_temporal_layers = sdk.num_temporal_layers.value_or(0);
  out.has_scale_resolution_down_by = sdk.scale_resolution_down_by.has_value(); out.scale_resolution_down_by = sdk.scale_resolution_down_by.value_or(0);
  out.active = sdk.active;
  out.request_key_frame = sdk.request_key_frame;
  out.adaptive_ptime = sdk.adaptive_ptime;
  out.has_csrcs = sdk.csrcs.has_value();
  if (sdk.csrcs) { out.csrcs.reserve(sdk.csrcs->size()); for (auto csrc : *sdk.csrcs) out.csrcs.push_back(csrc); }
  out.has_scalability_mode = sdk.scalability_mode.has_value();
  if (sdk.scalability_mode) out.scalability_mode = RtpBytes(*sdk.scalability_mode);
  out.rid = RtpBytes(sdk.rid);
  return out;
}
void rtp_encoding_set_ssrc(NativeRtpEncoding& value, bool present, std::uint32_t input) noexcept { value.value().ssrc = present ? std::optional<std::uint32_t>(input) : std::nullopt; }
void rtp_encoding_set_bitrate_priority(NativeRtpEncoding& value, double input) noexcept { value.value().bitrate_priority = input; }
void rtp_encoding_set_network_priority(NativeRtpEncoding& value, std::int32_t input) noexcept { value.value().network_priority = static_cast<webrtc::Priority>(input); }
void rtp_encoding_set_max_bitrate_bps(NativeRtpEncoding& value, bool present, int input) noexcept { value.value().max_bitrate_bps = present ? std::optional<int>(input) : std::nullopt; }
void rtp_encoding_set_min_bitrate_bps(NativeRtpEncoding& value, bool present, int input) noexcept { value.value().min_bitrate_bps = present ? std::optional<int>(input) : std::nullopt; }
void rtp_encoding_set_max_framerate(NativeRtpEncoding& value, bool present, double input) noexcept { value.value().max_framerate = present ? std::optional<double>(input) : std::nullopt; }
void rtp_encoding_set_num_temporal_layers(NativeRtpEncoding& value, bool present, int input) noexcept { value.value().num_temporal_layers = present ? std::optional<int>(input) : std::nullopt; }
void rtp_encoding_set_scale_resolution_down_by(NativeRtpEncoding& value, bool present, double input) noexcept { value.value().scale_resolution_down_by = present ? std::optional<double>(input) : std::nullopt; }
void rtp_encoding_set_active(NativeRtpEncoding& value, bool input) noexcept { value.value().active = input; }
void rtp_encoding_set_request_key_frame(NativeRtpEncoding& value, bool input) noexcept { value.value().request_key_frame = input; }
void rtp_encoding_set_adaptive_ptime(NativeRtpEncoding& value, bool input) noexcept { value.value().adaptive_ptime = input; }

void rtp_encoding_set_csrcs(NativeRtpEncoding& value, bool present, rust::Slice<const std::uint32_t> csrcs) noexcept {
  if (!present) { value.value().csrcs.reset(); return; }
  value.value().csrcs = std::vector<std::uint32_t>(csrcs.begin(), csrcs.end());
}
void rtp_encoding_set_rid(NativeRtpEncoding& value, rust::Slice<const std::uint8_t> rid) noexcept { const auto view = RtpView(rid); value.value().rid.assign(view.data(), view.size()); }
void rtp_encoding_set_scalability_mode(NativeRtpEncoding& value, bool present, rust::Slice<const std::uint8_t> mode) noexcept {
  if (!present) { value.value().scalability_mode.reset(); return; }
  const auto view = RtpView(mode); value.value().scalability_mode = std::string(view.data(), view.size());
}
std::unique_ptr<NativeRtpResolution> rtp_encoding_scale_to(const NativeRtpEncoding& value) noexcept { if (!value.value().scale_resolution_down_to) return nullptr; return std::make_unique<NativeRtpResolution>(*value.value().scale_resolution_down_to); }
void rtp_encoding_set_scale_to(NativeRtpEncoding& value, const NativeRtpResolution& resolution) noexcept { value.value().scale_resolution_down_to = resolution.value(); }
void rtp_encoding_clear_scale_to(NativeRtpEncoding& value) noexcept { value.value().scale_resolution_down_to.reset(); }
std::size_t rtp_encoding_list_len(const NativeRtpEncodingList& values) noexcept { return values.value().size(); }
std::unique_ptr<NativeRtpEncoding> rtp_encoding_list_get(const NativeRtpEncodingList& values, std::size_t index) noexcept { if (index >= values.value().size()) return nullptr; return std::make_unique<NativeRtpEncoding>(values.value()[index]); }

std::unique_ptr<NativeRtpTransceiverInit> rtp_transceiver_init_default() noexcept { return std::make_unique<NativeRtpTransceiverInit>(webrtc::RtpTransceiverInit()); }
std::unique_ptr<NativeRtpTransceiverInit> rtp_transceiver_init_clone(const NativeRtpTransceiverInit& source) noexcept { return std::make_unique<NativeRtpTransceiverInit>(source.value()); }
void rtp_transceiver_init_assign(NativeRtpTransceiverInit& target, const NativeRtpTransceiverInit& source) noexcept { target.value() = source.value(); }
std::int32_t rtp_transceiver_init_direction(const NativeRtpTransceiverInit& value) noexcept { return static_cast<std::int32_t>(value.value().direction); }
void rtp_transceiver_init_set_direction(NativeRtpTransceiverInit& value, std::int32_t direction) noexcept { value.value().direction = static_cast<webrtc::RtpTransceiverDirection>(direction); }
std::size_t rtp_transceiver_init_encodings_len(const NativeRtpTransceiverInit& value) noexcept { return value.value().send_encodings.size(); }
std::unique_ptr<NativeRtpEncoding> rtp_transceiver_init_encoding_get(const NativeRtpTransceiverInit& value, std::size_t index) noexcept { if (index >= value.value().send_encodings.size()) return nullptr; return std::make_unique<NativeRtpEncoding>(value.value().send_encodings[index]); }
void rtp_transceiver_init_encodings_clear(NativeRtpTransceiverInit& value) noexcept { value.value().send_encodings.clear(); }
void rtp_transceiver_init_encoding_add(NativeRtpTransceiverInit& value, const NativeRtpEncoding& encoding) noexcept { value.value().send_encodings.push_back(encoding.value()); }

std::unique_ptr<NativeRtpCapabilities> rtp_capabilities_default() noexcept { return std::make_unique<NativeRtpCapabilities>(webrtc::RtpCapabilities()); }
std::unique_ptr<NativeRtpCapabilities> rtp_capabilities_clone(const NativeRtpCapabilities& value) noexcept { return std::make_unique<NativeRtpCapabilities>(value.value()); }
void rtp_capabilities_assign(NativeRtpCapabilities& target, const NativeRtpCapabilities& source) noexcept { target.value() = source.value(); }
bool rtp_capabilities_equal(const NativeRtpCapabilities& lhs, const NativeRtpCapabilities& rhs) noexcept { return lhs.value() == rhs.value(); }
FfiRtpCodecCapabilityFields rtp_codec_capability_fields(const NativeRtpCodecCapability& value) noexcept {
  const auto& codec = value.value();
  FfiRtpCodecCapabilityFields fields;
  fields.name = RtpBytes(codec.name);
  fields.kind = static_cast<std::int32_t>(codec.kind);
  fields.has_payload_type = codec.preferred_payload_type.has_value();
  fields.payload_type = codec.preferred_payload_type.value_or(0);
  fields.parameters.reserve(codec.parameters.size());
  for (const auto& [key, item] : codec.parameters) {
    fields.parameters.push_back(FfiRtpCodecParameter{RtpBytes(key), RtpBytes(item)});
  }
  return fields;
}
rust::Vec<std::uint8_t> rtp_direction_string(std::int32_t direction) noexcept { return RtpBytes(absl::StrFormat("%v", static_cast<webrtc::RtpTransceiverDirection>(direction))); }
rust::Vec<std::uint8_t> rtp_scalability_modes_all() noexcept { rust::Vec<std::uint8_t> out; for (auto mode : webrtc::kAllScalabilityModes) out.push_back(static_cast<std::uint8_t>(mode)); return out; }
rust::Vec<std::uint8_t> rtp_scalability_mode_string(bool present, std::uint8_t mode, bool& valid) noexcept {
  valid = !present || mode < webrtc::kScalabilityModeCount;
  if (!valid) return {};
  return RtpBytes(webrtc::ScalabilityModeToString(present ? std::optional<webrtc::ScalabilityMode>(static_cast<webrtc::ScalabilityMode>(mode)) : std::nullopt));
}
std::size_t rtp_capabilities_codecs_len(const NativeRtpCapabilities& value) noexcept { return value.value().codecs.size(); }
std::unique_ptr<NativeRtpCodecCapability> rtp_capabilities_codecs_get(const NativeRtpCapabilities& value, std::size_t index) noexcept { if (index >= value.value().codecs.size()) return nullptr; return std::make_unique<NativeRtpCodecCapability>(value.value().codecs[index]); }
void rtp_capabilities_codecs_clear(NativeRtpCapabilities& value) noexcept { value.value().codecs.clear(); }
void rtp_capabilities_codecs_add(NativeRtpCapabilities& value, const NativeRtpCodecCapability& element) noexcept { value.value().codecs.push_back(element.value()); }

FfiRtcpParametersFields rtp_parameters_rtcp(const NativeRtpParameters& value) noexcept {
  const auto& rtcp = value.value().rtcp;
  return {RtpBytes(rtcp.cname), rtcp.reduced_size, rtcp.mux};
}
std::size_t rtp_parameters_encodings_len(const NativeRtpParameters& value) noexcept { return value.value().encodings.size(); }
std::unique_ptr<NativeRtpEncoding> rtp_parameters_encodings_get(const NativeRtpParameters& value, std::size_t index) noexcept { if (index >= value.value().encodings.size()) return nullptr; return std::make_unique<NativeRtpEncoding>(value.value().encodings[index]); }
void rtp_parameters_encodings_clear(NativeRtpParameters& value) noexcept { value.value().encodings.clear(); }
void rtp_parameters_encodings_add(NativeRtpParameters& value, const NativeRtpEncoding& element) noexcept { value.value().encodings.push_back(element.value()); }
}
