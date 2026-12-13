#include "pulsebeam-webrtc-sys/native/video_codec_values.h"
#include "absl/strings/match.h"
#include "pulsebeam-webrtc-sys/src/lib.rs.h"
#include "modules/video_coding/svc/scalability_mode_util.h"
#include "rtc_base/logging.h"
#include "rtc_base/checks.h"
#include <limits>
#include <algorithm>

#include "api/video/video_codec_constants.h"
#include "api/video_codecs/scalability_mode.h"

namespace pulsebeam::webrtc_sys {
namespace {
template <typename Bytes> std::string Text(const Bytes &bytes) {
  return std::string(reinterpret_cast<const char *>(bytes.data()),
                     bytes.size());
}
rust::Vec<std::uint8_t> Bytes(const std::string &text) {
  rust::Vec<std::uint8_t> bytes;
  bytes.reserve(text.size());
  for (unsigned char b : text)
    bytes.push_back(b);
  return bytes;
}
template <typename Pairs>
webrtc::CodecParameterMap Parameters(const Pairs &pairs) {
  webrtc::CodecParameterMap result;
  for (const auto &pair : pairs)
    result.emplace(Text(pair.key), Text(pair.value));
  return result;
}
template <typename Input>
absl::InlinedVector<webrtc::ScalabilityMode, webrtc::kScalabilityModeCount>
Modes(const Input &input) {
  absl::InlinedVector<webrtc::ScalabilityMode, webrtc::kScalabilityModeCount>
      result;
  for (auto mode : input)
    result.push_back(static_cast<webrtc::ScalabilityMode>(mode));
  return result;
}
} // namespace
bool SdpVideoFormatStringSafe(const webrtc::SdpVideoFormat &value) noexcept {
  for (auto mode : value.scalability_modes)
    if (static_cast<std::uint8_t>(mode) >= webrtc::kScalabilityModeCount)
      return false;
  return true;
}
std::unique_ptr<NativeSdpVideoFormat>
sdp_video_format_new(rust::Slice<const std::uint8_t> name) noexcept {
  return std::make_unique<NativeSdpVideoFormat>(
      webrtc::SdpVideoFormat(Text(name)));
}
std::unique_ptr<NativeSdpVideoFormat> sdp_video_format_with_parameters(
    rust::Slice<const std::uint8_t> name,
    rust::Slice<const FfiRtpCodecParameter> parameters,
    rust::Slice<const std::uint8_t> modes, bool with_modes) noexcept {
  const auto map = Parameters(parameters);
  return std::make_unique<NativeSdpVideoFormat>(
      with_modes ? webrtc::SdpVideoFormat(Text(name), map, Modes(modes))
                 : webrtc::SdpVideoFormat(Text(name), map));
}
std::unique_ptr<NativeSdpVideoFormat>
sdp_video_format_with_modes(const NativeSdpVideoFormat &source,
                            rust::Slice<const std::uint8_t> modes) noexcept {
  return std::make_unique<NativeSdpVideoFormat>(
      webrtc::SdpVideoFormat(source.value(), Modes(modes)));
}
std::unique_ptr<NativeSdpVideoFormat>
sdp_video_format_clone(const NativeSdpVideoFormat &value) noexcept {
  return std::make_unique<NativeSdpVideoFormat>(value.value());
}
std::unique_ptr<NativeSdpVideoFormat>
sdp_video_format_move(std::unique_ptr<NativeSdpVideoFormat> source) noexcept {
  return std::make_unique<NativeSdpVideoFormat>(std::move(source->value()));
}
void sdp_video_format_assign(NativeSdpVideoFormat &target,
                             const NativeSdpVideoFormat &source) noexcept {
  target.value() = source.value();
}
void sdp_video_format_move_assign(
    NativeSdpVideoFormat &target,
    std::unique_ptr<NativeSdpVideoFormat> source) noexcept {
  target.value() = std::move(source->value());
}
FfiSdpVideoFormatFields
sdp_video_format_fields(const NativeSdpVideoFormat &input) noexcept {
  const auto &value = input.value();
  FfiSdpVideoFormatFields result;
  result.name = Bytes(value.name);
  for (const auto &pair : value.parameters)
    result.parameters.push_back(
        FfiRtpCodecParameter{Bytes(pair.first), Bytes(pair.second)});
  for (auto mode : value.scalability_modes)
    result.scalability_modes.push_back(static_cast<std::uint8_t>(mode));
  result.has_packetization = value.packetization.has_value();
  if (value.packetization)
    result.packetization = Bytes(*value.packetization);
  result.has_tx_mode = value.tx_mode.has_value();
  if (value.tx_mode)
    result.tx_mode = Bytes(*value.tx_mode);
  return result;
}
void sdp_video_format_set_fields(NativeSdpVideoFormat &target,
                                 FfiSdpVideoFormatFields fields) noexcept {
  webrtc::SdpVideoFormat value(Text(fields.name), Parameters(fields.parameters),
                               Modes(fields.scalability_modes));
  if (fields.has_packetization)
    value.packetization = Text(fields.packetization);
  if (fields.has_tx_mode)
    value.tx_mode = Text(fields.tx_mode);
  target.value() = std::move(value);
}
bool sdp_video_format_equal(const NativeSdpVideoFormat &l,
                            const NativeSdpVideoFormat &r) noexcept {
  return l.value() == r.value();
}
bool sdp_video_format_same_codec(const NativeSdpVideoFormat &l,
                                 const NativeSdpVideoFormat &r) noexcept {
  return l.value().IsSameCodec(r.value());
}
rust::Vec<std::uint8_t>
sdp_video_format_string(const NativeSdpVideoFormat &value,
                        bool &valid) noexcept {
  valid = SdpVideoFormatStringSafe(value.value());
  return valid ? Bytes(value.value().ToString()) : rust::Vec<std::uint8_t>();
}
std::unique_ptr<NativeSdpVideoFormat>
sdp_video_format_named(std::uint8_t kind) noexcept {
  switch (kind) {
  case 0:
    return std::make_unique<NativeSdpVideoFormat>(
        webrtc::SdpVideoFormat::VP8());
  case 1:
    return std::make_unique<NativeSdpVideoFormat>(
        webrtc::SdpVideoFormat::H264());
  case 2:
    return std::make_unique<NativeSdpVideoFormat>(
        webrtc::SdpVideoFormat::H265());
  case 3:
    return std::make_unique<NativeSdpVideoFormat>(
        webrtc::SdpVideoFormat::VP9Profile0());
  case 4:
    return std::make_unique<NativeSdpVideoFormat>(
        webrtc::SdpVideoFormat::VP9Profile1());
  case 5:
    return std::make_unique<NativeSdpVideoFormat>(
        webrtc::SdpVideoFormat::VP9Profile2());
  case 6:
    return std::make_unique<NativeSdpVideoFormat>(
        webrtc::SdpVideoFormat::VP9Profile3());
  case 7:
    return std::make_unique<NativeSdpVideoFormat>(
        webrtc::SdpVideoFormat::AV1Profile0());
  case 8:
    return std::make_unique<NativeSdpVideoFormat>(
        webrtc::SdpVideoFormat::AV1Profile1());
  default:
    return nullptr;
  }
}
bool sdp_video_format_list_valid(const NativeSdpVideoFormatList& list) noexcept { return list.valid; }
void sdp_video_format_list_set_valid(NativeSdpVideoFormatList& list, bool valid) noexcept { list.valid = valid; }
std::unique_ptr<NativeSdpVideoFormatList> sdp_video_format_list_new() noexcept {
  return std::make_unique<NativeSdpVideoFormatList>();
}
std::size_t
sdp_video_format_list_len(const NativeSdpVideoFormatList &list) noexcept {
  return list.values.size();
}
std::unique_ptr<NativeSdpVideoFormat>
sdp_video_format_list_get(const NativeSdpVideoFormatList &list,
                          std::size_t index) noexcept {
  return index < list.values.size()
             ? std::make_unique<NativeSdpVideoFormat>(list.values[index])
             : nullptr;
}
void sdp_video_format_list_add(NativeSdpVideoFormatList &list,
                               const NativeSdpVideoFormat &value) noexcept {
  list.values.push_back(value.value());
}
bool sdp_video_format_in_list(const NativeSdpVideoFormat &value,
                              const NativeSdpVideoFormatList &list) noexcept {
  return value.value().IsCodecInList(list.values);
}
std::int32_t
SdpVideoFormatFuzzyMatchStatus(const std::vector<webrtc::SdpVideoFormat> &list,
                               const webrtc::SdpVideoFormat &request) noexcept {
  // Preflight only the reached arithmetic and logging sinks. Do not substitute
  // the candidate/result: the actual SDK helper below performs the match.
  const webrtc::SdpVideoFormat *selected = nullptr;
  std::size_t best = 0;
  for (const auto &format : list) {
    if (!absl::EqualsIgnoreCase(format.name, request.name))
      continue;
    std::size_t matches = 0;
    for (const auto &pair : format.parameters) {
      const auto found = request.parameters.find(pair.first);
      if (found != request.parameters.end() && found->second == pair.second) {
        if (matches ==
            static_cast<std::size_t>(std::numeric_limits<int>::max())) {
          return 2;
        }
        ++matches;
      }
    }
    if (!selected || matches > best) {
      selected = &format;
      best = matches;
    }
  }
#if RTC_LOG_ENABLED()
  if (!selected || *selected != request) {
    // Logging severity is process-global and can change concurrently. When
    // logging is compiled in, these native branches can consume ToString;
    // sampling IsNoop before dispatch would not retain that safety evidence.
    if (!SdpVideoFormatStringSafe(request) ||
        (selected && !SdpVideoFormatStringSafe(*selected))) {
      return 1;
    }
  }
#endif
  return 0;
}
std::unique_ptr<NativeSdpVideoFormat>
sdp_video_format_fuzzy_match(const NativeSdpVideoFormatList &list,
                             const NativeSdpVideoFormat &request,
                             std::int32_t &status) noexcept {
  status = SdpVideoFormatFuzzyMatchStatus(list.values, request.value());
  if (status != 0)
    return nullptr;
  auto result = webrtc::FuzzyMatchSdpVideoFormat(list.values, request.value());
  return result ? std::make_unique<NativeSdpVideoFormat>(std::move(*result))
                : nullptr;
}
std::unique_ptr<NativeRenderResolution> render_resolution_default() noexcept {
  return std::make_unique<NativeRenderResolution>();
}
std::unique_ptr<NativeRenderResolution>
render_resolution_new(std::int32_t width, std::int32_t height) noexcept {
  return std::make_unique<NativeRenderResolution>(
      webrtc::RenderResolution(width, height));
}
std::unique_ptr<NativeRenderResolution>
render_resolution_clone(const NativeRenderResolution &value) noexcept {
  return std::make_unique<NativeRenderResolution>(value.value());
}
void render_resolution_assign(NativeRenderResolution &target,
                              const NativeRenderResolution &source) noexcept {
  target.value() = source.value();
}
std::int32_t
render_resolution_width(const NativeRenderResolution &value) noexcept {
  return value.value().Width();
}
std::int32_t
render_resolution_height(const NativeRenderResolution &value) noexcept {
  return value.value().Height();
}
bool render_resolution_valid(const NativeRenderResolution &value) noexcept {
  return value.value().Valid();
}
bool render_resolution_equal(const NativeRenderResolution &l,
                             const NativeRenderResolution &r) noexcept {
  return l.value() == r.value();
}
} // namespace pulsebeam::webrtc_sys
