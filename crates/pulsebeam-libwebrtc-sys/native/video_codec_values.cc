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
namespace {
bool ReadAllocation(const FfiVideoBitrateAllocation& source, webrtc::VideoBitrateAllocation& target) {
  webrtc::VideoBitrateAllocation candidate;
  for (std::size_t s = 0; s < webrtc::kMaxSpatialLayers; ++s)
    for (std::size_t t = 0; t < webrtc::kMaxTemporalStreams; ++t)
      if (source.has_layer_bitrate[s][t] && !candidate.SetBitrate(s, t, source.layer_bitrates_bps[s][t])) return false;
  candidate.set_bw_limited(source.bandwidth_limited);
  target = candidate;
  return true;
}
FfiVideoBitrateAllocation AllocationFields(const webrtc::VideoBitrateAllocation& source) {
  FfiVideoBitrateAllocation result{};
  for (std::size_t s = 0; s < webrtc::kMaxSpatialLayers; ++s)
    for (std::size_t t = 0; t < webrtc::kMaxTemporalStreams; ++t) {
      result.has_layer_bitrate[s][t] = source.HasBitrate(s, t);
      result.layer_bitrates_bps[s][t] = source.GetBitrate(s, t);
    }
  result.bandwidth_limited = source.is_bw_limited();
  return result;
}
bool ReadBandwidth(std::int64_t bits, std::int8_t kind, webrtc::DataRate& target) {
  if (kind == 1) target = webrtc::DataRate::PlusInfinity();
  else if (kind == -1) target = webrtc::DataRate::MinusInfinity();
  else if (kind == 0 && bits != std::numeric_limits<std::int64_t>::min() && bits != std::numeric_limits<std::int64_t>::max()) {
#if RTC_DCHECK_IS_ON
    if (bits < 0) return false;
#endif
    target = webrtc::DataRate::BitsPerSec(bits);
  }
  else return false;
  return true;
}
}
std::unique_ptr<NativeVideoCodec> video_codec_new() noexcept { return std::make_unique<NativeVideoCodec>(); }
std::unique_ptr<NativeVideoCodec> video_codec_clone(const NativeVideoCodec& source) noexcept { return std::make_unique<NativeVideoCodec>(source.value()); }
namespace {
static_assert(webrtc::kMaxSpatialLayers == 5);
static_assert(webrtc::kMaxTemporalStreams == 4);

FfiVideoBitrateCodecLayer CodecLayer(const webrtc::SimulcastStream& source) {
  FfiVideoBitrateCodecLayer value{};
  value.width = source.width;
  value.height = source.height;
  value.max_framerate = source.maxFramerate;
  value.temporal_layers = source.numberOfTemporalLayers;
  value.max_bitrate_kbps = source.maxBitrate;
  value.target_bitrate_kbps = source.targetBitrate;
  value.min_bitrate_kbps = source.minBitrate;
  value.qp_max = source.qpMax;
  value.active = source.active;
  if (source.format) value.format = std::make_unique<NativeSdpVideoFormat>(*source.format);
  return value;
}

}  // namespace
FfiVideoBitrateCodec video_codec_fields(const NativeVideoCodec& codec) noexcept {
  const auto& source = codec.value();
  FfiVideoBitrateCodec value{};
  value.codec_type = static_cast<std::int32_t>(source.codecType);
  value.width = source.width;
  value.height = source.height;
  value.start_bitrate_kbps = source.startBitrate;
  value.max_bitrate_kbps = source.maxBitrate;
  value.min_bitrate_kbps = source.minBitrate;
  value.max_framerate = source.maxFramerate;
  value.active = source.active;
  value.qp_max = source.qpMax;
  value.number_of_simulcast_streams = source.numberOfSimulcastStreams;
  for (const auto& stream : source.simulcastStream)
    value.simulcast_streams.push_back(CodecLayer(stream));
  for (const auto& stream : source.spatialLayers)
    value.spatial_layers.push_back(CodecLayer(stream));
  value.mode = static_cast<std::int32_t>(source.mode);
  value.expect_encode_from_texture = source.expect_encode_from_texture;
  value.timing_delay_ms = source.timing_frame_thresholds.delay_ms;
  value.timing_outlier_ratio_percent =
      source.timing_frame_thresholds.outlier_ratio_percent;
  value.legacy_conference_mode = source.legacy_conference_mode;
  if (const auto mode = source.GetScalabilityMode())
    value.scalability_mode =
        std::string(webrtc::ScalabilityModeToString(*mode));
  value.complexity =
      static_cast<std::int32_t>(source.GetVideoEncoderComplexity());
  value.frame_drop_enabled = source.GetFrameDropEnabled();
  switch (source.codecType) {
    case webrtc::kVideoCodecVP8: {
      const auto& codec = source.VP8();
      value.temporal_layers = codec.numberOfTemporalLayers;
      value.denoising = codec.denoisingOn;
      value.automatic_resize = codec.automaticResizeOn;
      value.key_frame_interval = codec.keyFrameInterval;
      break;
    }
    case webrtc::kVideoCodecVP9: {
      const auto& codec = source.VP9();
      value.temporal_layers = codec.numberOfTemporalLayers;
      value.denoising = codec.denoisingOn;
      value.key_frame_interval = codec.keyFrameInterval;
      value.adaptive_qp = codec.adaptiveQpMode;
      value.automatic_resize = codec.automaticResizeOn;
      value.specific_spatial_layers = codec.numberOfSpatialLayers;
      value.flexible_mode = codec.flexibleMode;
      value.inter_layer_prediction =
          static_cast<std::int32_t>(codec.interLayerPred);
      break;
    }
    case webrtc::kVideoCodecH264: {
      const auto& codec = source.H264();
      value.key_frame_interval = codec.keyFrameInterval;
      value.temporal_layers = codec.numberOfTemporalLayers;
      break;
    }
    case webrtc::kVideoCodecAV1:
      value.automatic_resize = source.AV1().automatic_resize_on;
      break;
    default:
      break;
  }
  return value;
}
bool video_codec_set_fields(NativeVideoCodec& target, FfiVideoBitrateCodec fields) noexcept {
  // Validate storage discriminants before invoking union accessors. Inert array
  // entries and signed layer dimensions retain their complete native domain.
  if (fields.codec_type < 0 || fields.codec_type > 7 || fields.simulcast_streams.size() != webrtc::kMaxSimulcastStreams || fields.spatial_layers.size() != webrtc::kMaxSpatialLayers) return false;
  webrtc::VideoCodec candidate;
  candidate.codecType = static_cast<webrtc::VideoCodecType>(fields.codec_type);
  candidate.width = fields.width; candidate.height = fields.height;
  candidate.startBitrate = fields.start_bitrate_kbps; candidate.minBitrate = fields.min_bitrate_kbps; candidate.maxBitrate = fields.max_bitrate_kbps;
  candidate.maxFramerate = fields.max_framerate; candidate.active = fields.active; candidate.qpMax = fields.qp_max;
  candidate.numberOfSimulcastStreams = fields.number_of_simulcast_streams;
  auto layer = [](const FfiVideoBitrateCodecLayer& input, webrtc::SimulcastStream& output) {
    output.width = input.width; output.height = input.height; output.maxFramerate = input.max_framerate;
    output.numberOfTemporalLayers = input.temporal_layers; output.maxBitrate = input.max_bitrate_kbps;
    output.targetBitrate = input.target_bitrate_kbps; output.minBitrate = input.min_bitrate_kbps; output.qpMax = input.qp_max; output.active = input.active;
    output.format = input.format ? std::optional<webrtc::SdpVideoFormat>(input.format->value()) : std::nullopt;
  };
  for (std::size_t i = 0; i < webrtc::kMaxSimulcastStreams; ++i) layer(fields.simulcast_streams[i], candidate.simulcastStream[i]);
  for (std::size_t i = 0; i < webrtc::kMaxSpatialLayers; ++i) layer(fields.spatial_layers[i], candidate.spatialLayers[i]);
  candidate.mode = static_cast<webrtc::VideoCodecMode>(fields.mode);
  candidate.expect_encode_from_texture = fields.expect_encode_from_texture;
  candidate.timing_frame_thresholds = {fields.timing_delay_ms, fields.timing_outlier_ratio_percent};
  candidate.legacy_conference_mode = fields.legacy_conference_mode;
  if (!fields.scalability_mode.empty()) {
    const auto mode = webrtc::ScalabilityModeFromString(std::string(fields.scalability_mode));
    if (!mode) return false;
    candidate.SetScalabilityMode(*mode);
  }
  candidate.SetVideoEncoderComplexity(static_cast<webrtc::VideoCodecComplexity>(fields.complexity));
  candidate.SetFrameDropEnabled(fields.frame_drop_enabled);
  switch (candidate.codecType) {
    case webrtc::kVideoCodecVP8: *candidate.VP8() = {fields.temporal_layers, fields.denoising, fields.automatic_resize, fields.key_frame_interval}; break;
    case webrtc::kVideoCodecVP9: *candidate.VP9() = {fields.temporal_layers, fields.denoising, fields.key_frame_interval, fields.adaptive_qp, fields.automatic_resize, fields.specific_spatial_layers, fields.flexible_mode, static_cast<webrtc::InterLayerPredMode>(fields.inter_layer_prediction)}; break;
    case webrtc::kVideoCodecH264: *candidate.H264() = {fields.key_frame_interval, fields.temporal_layers}; break;
    case webrtc::kVideoCodecAV1: *candidate.AV1() = {fields.automatic_resize}; break;
    default: break;
  }
  target.value() = candidate;
  return true;
}
std::unique_ptr<NativeVideoBitrateAllocation> video_allocation_new() noexcept { return std::make_unique<NativeVideoBitrateAllocation>(); }
std::unique_ptr<NativeVideoBitrateAllocation> video_allocation_clone(const NativeVideoBitrateAllocation& source) noexcept { return std::make_unique<NativeVideoBitrateAllocation>(source.value()); }
FfiVideoBitrateAllocation video_allocation_fields(const NativeVideoBitrateAllocation& source) noexcept { return AllocationFields(source.value()); }
bool video_allocation_set_fields(NativeVideoBitrateAllocation& target, FfiVideoBitrateAllocation fields) noexcept { return ReadAllocation(fields, target.value()); }
bool video_allocation_set(NativeVideoBitrateAllocation& target, std::size_t spatial, std::size_t temporal, std::uint32_t bits) noexcept {
  return spatial < webrtc::kMaxSpatialLayers && temporal < webrtc::kMaxTemporalStreams && target.value().SetBitrate(spatial, temporal, bits);
}
std::uint32_t video_allocation_sum(const NativeVideoBitrateAllocation& source, std::size_t spatial, std::size_t temporal, std::uint8_t operation) noexcept {
  if (operation == 0) return source.value().get_sum_bps();
  if (operation == 1) return source.value().get_sum_kbps();
  if (spatial >= webrtc::kMaxSpatialLayers) return 0;
  if (operation == 2) return source.value().GetSpatialLayerSum(spatial);
  if (operation == 3 && temporal < webrtc::kMaxTemporalStreams) return source.value().GetTemporalLayerSum(spatial, temporal);
  return 0;
}
rust::Vec<std::uint32_t> video_allocation_temporal(const NativeVideoBitrateAllocation& source, std::size_t spatial) noexcept {
  rust::Vec<std::uint32_t> result;
  if (spatial < webrtc::kMaxSpatialLayers) for (auto bits : source.value().GetTemporalLayerAllocation(spatial)) result.push_back(bits);
  return result;
}
std::unique_ptr<NativeVideoBitrateAllocation> video_allocation_simulcast(const NativeVideoBitrateAllocation& source, std::size_t spatial) noexcept {
  if (spatial >= webrtc::kMaxSpatialLayers) return nullptr;
  const auto layers = source.value().GetSimulcastAllocations();
  return layers[spatial] ? std::make_unique<NativeVideoBitrateAllocation>(*layers[spatial]) : nullptr;
}
bool video_allocation_equal(const NativeVideoBitrateAllocation& a, const NativeVideoBitrateAllocation& b) noexcept { return a.value() == b.value(); }
rust::String video_allocation_string(const NativeVideoBitrateAllocation& source) noexcept { return source.value().ToString(); }
std::unique_ptr<NativeVideoRateControl> video_rate_control_new() noexcept { return std::make_unique<NativeVideoRateControl>(); }
std::unique_ptr<NativeVideoRateControl> video_rate_control_clone(const NativeVideoRateControl& source) noexcept { return std::make_unique<NativeVideoRateControl>(source.value()); }
FfiOwnedVideoRateControl video_rate_control_fields(const NativeVideoRateControl& source) noexcept {
  const auto& v = source.value();
  return {AllocationFields(v.target_bitrate), AllocationFields(v.bitrate), v.framerate_fps,
      v.bandwidth_allocation.IsFinite() ? v.bandwidth_allocation.bps() : 0,
      static_cast<std::int8_t>(v.bandwidth_allocation.IsFinite() ? 0 : v.bandwidth_allocation.IsPlusInfinity() ? 1 : -1)};
}
bool video_rate_control_set_fields(NativeVideoRateControl& target, FfiOwnedVideoRateControl fields) noexcept {
  webrtc::VideoEncoder::RateControlParameters candidate;
  if (!ReadAllocation(fields.target, candidate.target_bitrate) || !ReadAllocation(fields.effective, candidate.bitrate) ||
      !ReadBandwidth(fields.bandwidth_bps, fields.bandwidth_kind, candidate.bandwidth_allocation)) return false;
  candidate.framerate_fps = fields.framerate_fps;
  target.value() = candidate;
  return true;
}
bool video_rate_control_equal(const NativeVideoRateControl& a, const NativeVideoRateControl& b) noexcept { return a.value() == b.value(); }
std::unique_ptr<NativeVideoRateControl> video_rate_control_construct(FfiVideoBitrateAllocation fields, double fps, bool has_bandwidth, std::int64_t bits, std::int8_t kind) noexcept {
  webrtc::VideoBitrateAllocation allocation;
  webrtc::DataRate bandwidth = webrtc::DataRate::Zero();
  if (!ReadAllocation(fields, allocation) || (has_bandwidth && !ReadBandwidth(bits, kind, bandwidth))) return nullptr;
  return has_bandwidth ? std::make_unique<NativeVideoRateControl>(webrtc::VideoEncoder::RateControlParameters(allocation, fps, bandwidth))
                       : std::make_unique<NativeVideoRateControl>(webrtc::VideoEncoder::RateControlParameters(allocation, fps));
}
static_assert(webrtc::kMaxSpatialLayers == 5);
std::unique_ptr<NativeVideoDecoderSettings> video_decoder_settings_new() noexcept {
  return std::make_unique<NativeVideoDecoderSettings>();
}
std::unique_ptr<NativeVideoDecoderSettings> video_decoder_settings_clone(const NativeVideoDecoderSettings &source) noexcept {
  return std::make_unique<NativeVideoDecoderSettings>(source.value());
}
void video_decoder_settings_assign(NativeVideoDecoderSettings &target, const NativeVideoDecoderSettings &source) noexcept { target.value() = source.value(); }
FfiOwnedVideoDecoderSettings video_decoder_settings_fields(const NativeVideoDecoderSettings &source) noexcept {
  const auto &value = source.value();
  const auto resolution = value.max_render_resolution();
  return {value.buffer_pool_size().has_value(), value.buffer_pool_size().value_or(0),
      resolution.Width(), resolution.Height(), value.number_of_cores(), static_cast<std::int32_t>(value.codec_type())};
}
std::int32_t video_decoder_settings_set_fields(NativeVideoDecoderSettings &target, FfiOwnedVideoDecoderSettings fields) noexcept {
  // This pin's non-fixed enum has enumerators 0..5, hence its C++ value range
  // is 0..7. Keep unnamed 6/7 metadata; never cast outside that range.
  static_assert(webrtc::kVideoCodecGeneric == 0 && webrtc::kVideoCodecH265 == 5);
  if (fields.codec_type < 0 || fields.codec_type > 7) return 2;
#if RTC_DCHECK_IS_ON
  if (fields.cores <= 0) return 1;
#endif
  auto value = target.value();
  value.set_buffer_pool_size(fields.has_buffer_pool_size ? std::optional<int>(fields.buffer_pool_size) : std::nullopt);
  value.set_max_render_resolution(webrtc::RenderResolution(fields.width, fields.height));
  value.set_number_of_cores(fields.cores);
  value.set_codec_type(static_cast<webrtc::VideoCodecType>(fields.codec_type));
  target.value() = value;
  return 0;
}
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
