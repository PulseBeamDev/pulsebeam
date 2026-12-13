#include "pulsebeam-webrtc-sys/native/event_log.h"
#include <span>
#include <utility>

#include "api/rtc_event_log_output.h"
#include "modules/rtp_rtcp/source/rtp_header_extensions.h"
#include "modules/rtp_rtcp/source/rtp_dependency_descriptor_extension.h"
#include "logging/rtc_event_log/events/rtc_event_alr_state.h"
#include "logging/rtc_event_log/events/rtc_event_route_change.h"
#include "logging/rtc_event_log/events/rtc_event_audio_receive_stream_config.h"
#include "logging/rtc_event_log/events/rtc_event_audio_send_stream_config.h"
#include "logging/rtc_event_log/events/rtc_event_bwe_update_delay_based.h"
#include "logging/rtc_event_log/events/rtc_event_bwe_update_loss_based.h"
#include "logging/rtc_event_log/events/rtc_event_bwe_update_scream.h"
#include "logging/rtc_event_log/events/rtc_event_dtls_transport_state.h"
#include "logging/rtc_event_log/events/rtc_event_dtls_writable_state.h"
#include "logging/rtc_event_log/events/rtc_event_ice_candidate_pair_config.h"
#include "logging/rtc_event_log/events/rtc_event_ice_candidate_pair.h"
#include "logging/rtc_event_log/events/rtc_event_probe_cluster_created.h"
#include "logging/rtc_event_log/events/rtc_event_probe_result_failure.h"
#include "logging/rtc_event_log/events/rtc_event_probe_result_success.h"
#include "logging/rtc_event_log/events/rtc_event_rtcp_packet_incoming.h"
#include "logging/rtc_event_log/events/rtc_event_rtcp_packet_outgoing.h"
#include "logging/rtc_event_log/events/rtc_event_rtp_packet_incoming.h"
#include "logging/rtc_event_log/events/rtc_event_rtp_packet_outgoing.h"
#include "logging/rtc_event_log/events/rtc_event_video_send_stream_config.h"
#include "pulsebeam-webrtc-sys/native/execution.h"
#include "pulsebeam-webrtc-sys/src/lib.rs.h"

namespace pulsebeam::webrtc_sys {
namespace {
class RustRtcEventLogAdapter final : public webrtc::RtcEventLog {
 public:
  explicit RustRtcEventLogAdapter(rust::Box<RustRtcEventLog> logger)
      : logger_(std::move(logger)) {}
  bool StartLogging(std::unique_ptr<webrtc::RtcEventLogOutput>, std::int64_t) override {
    return false;
  }
  void StopLogging() override {}
  void StopLogging(std::function<void()> callback) override {
    if (callback) callback();
  }
  void Log(std::unique_ptr<webrtc::RtcEvent> event) override {
    if (event) rust_event_log_log(*logger_, *event);
  }
 private:
  rust::Box<RustRtcEventLog> logger_;
};
class RustRtcEventLogFactoryAdapter final : public webrtc::RtcEventLogFactoryInterface {
 public:
  explicit RustRtcEventLogFactoryAdapter(std::shared_ptr<rust::Box<RustRtcEventLogFactory>> factory)
      : factory_(std::move(factory)) {}
  std::unique_ptr<webrtc::RtcEventLog> Create(const webrtc::Environment& environment) const override {
    auto logger = rust_event_log_create(**factory_, rtc_event_log_factory_environment(environment));
    return rtc_event_log_adapter(std::move(logger));
  }
 private:
  std::shared_ptr<rust::Box<RustRtcEventLogFactory>> factory_;
};

rust::Vec<std::uint8_t> EventBytes(std::span<const std::uint8_t> bytes) {
  rust::Vec<std::uint8_t> result;
  result.reserve(bytes.size());
  for (const auto byte : bytes) result.push_back(byte);
  return result;
}
FfiRtcEventStreamConfig EventStream(const webrtc::rtclog::StreamConfig& config) {
  FfiRtcEventStreamConfig result{};
  result.local_ssrc = config.local_ssrc;
  result.remote_ssrc = config.remote_ssrc;
  result.rtx_ssrc = config.rtx_ssrc;
  result.rsid = config.rsid;
  result.remb = config.remb;
  result.rtcp_mode = static_cast<std::int32_t>(config.rtcp_mode);
  for (const auto& extension : config.rtp_extensions) {
    result.extensions.push_back(FfiRtpHeaderExtension{
        extension.uri, extension.id.value(), extension.encrypt, 0});
  }
  for (const auto& codec : config.codecs) {
    result.codecs.push_back(FfiRtcEventStreamCodec{
        codec.payload_name, codec.payload_type, codec.rtx_payload_type});
  }
  return result;
}
template<typename Packet>
void EventRtp(const Packet& packet, FfiRtcEventPayload& result) {
  result.bytes = EventBytes(packet.RawHeader());
  result.packet_length = packet.packet_length();
  result.header_length = packet.header_length();
  result.payload_length = packet.payload_length();
  result.padding_length = packet.padding_length();
  result.ssrc = packet.Ssrc();
  result.rtp_timestamp = packet.Timestamp();
  result.sequence_number = packet.SequenceNumber();
  result.payload_type = packet.PayloadType();
  result.marker = packet.Marker();
  result.has_rtx_sequence_number = packet.rtx_original_sequence_number().has_value();
  result.rtx_sequence_number = packet.rtx_original_sequence_number().value_or(0);
  webrtc::AudioLevel level{};
  if (packet.template GetExtension<webrtc::AudioLevelExtension>(&level)) {
    result.has_audio_level = true;
    result.audio_level = level.level();
    result.voice_activity = level.voice_activity();
  }
  webrtc::DependencyDescriptorMandatory descriptor{};
  if (packet.template GetExtension<webrtc::RtpDependencyDescriptorExtension>(&descriptor)) {
    result.has_descriptor = true;
    result.first_packet = descriptor.first_packet_in_frame();
    result.last_packet = descriptor.last_packet_in_frame();
    result.frame_number = descriptor.frame_number();
    result.template_id = descriptor.template_id();
  }
}
}  // namespace
FfiRtcEventPayload rtc_event_payload(const NativeRtcEvent& base) noexcept {
  FfiRtcEventPayload result{};
  using Type = webrtc::RtcEvent::Type;
  switch (base.GetType()) {
    case Type::AlrStateEvent:
      result.flag = static_cast<const webrtc::RtcEventAlrState&>(base).in_alr(); break;
    case Type::RouteChangeEvent: {
      const auto& value = static_cast<const webrtc::RtcEventRouteChange&>(base);
      result.flag = value.connected(); result.overhead = value.overhead(); break;
    }
    case Type::AudioReceiveStreamConfig:
      result.stream = EventStream(static_cast<const webrtc::RtcEventAudioReceiveStreamConfig&>(base).config()); break;
    case Type::AudioSendStreamConfig:
      result.stream = EventStream(static_cast<const webrtc::RtcEventAudioSendStreamConfig&>(base).config()); break;
    case Type::VideoSendStreamConfig:
      result.stream = EventStream(static_cast<const webrtc::RtcEventVideoSendStreamConfig&>(base).config()); break;
    case Type::BweUpdateDelayBased: {
      const auto& value = static_cast<const webrtc::RtcEventBweUpdateDelayBased&>(base);
      result.bitrate_bps = value.bitrate_bps();
      result.detector_state = static_cast<std::int32_t>(value.detector_state()); break;
    }
    case Type::BweUpdateLossBased: {
      const auto& value = static_cast<const webrtc::RtcEventBweUpdateLossBased&>(base);
      result.bitrate_bps = value.bitrate_bps();
      result.fraction_loss = value.fraction_loss(); result.total_packets = value.total_packets(); break;
    }
    case Type::BweUpdateScream: {
      const auto& value = static_cast<const webrtc::RtcEventBweUpdateScream&>(base);
      result.ref_window_bytes = value.ref_window_bytes();
      result.data_in_flight_bytes = value.data_in_flight_bytes();
      result.target_rate_kbps = value.target_rate_kbps();
      result.smoothed_rtt_ms = value.smoothed_rtt_ms();
      result.avg_queue_delay_ms = value.avg_queue_delay_ms();
      result.l4s_marked_permille = value.l4s_marked_permille(); break;
    }
    case Type::DtlsTransportState:
      result.dtls_state = static_cast<std::int32_t>(static_cast<const webrtc::RtcEventDtlsTransportState&>(base).dtls_transport_state()); break;
    case Type::DtlsWritableState:
      result.flag = static_cast<const webrtc::RtcEventDtlsWritableState&>(base).writable(); break;
    case Type::IceCandidatePairConfig: {
      const auto& value = static_cast<const webrtc::RtcEventIceCandidatePairConfig&>(base);
      const auto& description = value.candidate_pair_desc();
      result.ice_type = static_cast<std::int32_t>(value.type());
      result.candidate_pair_id = value.candidate_pair_id();
      result.local_candidate_type = static_cast<std::int32_t>(description.local_candidate_type);
      result.local_relay_protocol = static_cast<std::int32_t>(description.local_relay_protocol);
      result.local_network_type = static_cast<std::int32_t>(description.local_network_type);
      result.local_address_family = static_cast<std::int32_t>(description.local_address_family);
      result.remote_candidate_type = static_cast<std::int32_t>(description.remote_candidate_type);
      result.remote_address_family = static_cast<std::int32_t>(description.remote_address_family);
      result.candidate_pair_protocol = static_cast<std::int32_t>(description.candidate_pair_protocol); break;
    }
    case Type::IceCandidatePairEvent: {
      const auto& value = static_cast<const webrtc::RtcEventIceCandidatePair&>(base);
      result.ice_type = static_cast<std::int32_t>(value.type());
      result.candidate_pair_id = value.candidate_pair_id();
      result.transaction_id = value.transaction_id(); break;
    }
    case Type::ProbeClusterCreated: {
      const auto& value = static_cast<const webrtc::RtcEventProbeClusterCreated&>(base);
      result.probe_id = value.id(); result.bitrate_bps = value.bitrate_bps();
      result.min_probes = value.min_probes(); result.min_bytes = value.min_bytes(); break;
    }
    case Type::ProbeResultFailure: {
      const auto& value = static_cast<const webrtc::RtcEventProbeResultFailure&>(base);
      result.probe_id = value.id(); result.failure_reason = static_cast<std::int32_t>(value.failure_reason()); break;
    }
    case Type::ProbeResultSuccess: {
      const auto& value = static_cast<const webrtc::RtcEventProbeResultSuccess&>(base);
      result.probe_id = value.id(); result.bitrate_bps = value.bitrate_bps(); break;
    }
    case Type::RtcpPacketIncoming: {
      const auto& packet = static_cast<const webrtc::RtcEventRtcpPacketIncoming&>(base).packet();
      result.bytes = EventBytes(std::span(packet.data(), packet.size())); break;
    }
    case Type::RtcpPacketOutgoing: {
      const auto& packet = static_cast<const webrtc::RtcEventRtcpPacketOutgoing&>(base).packet();
      result.bytes = EventBytes(std::span(packet.data(), packet.size())); break;
    }
    case Type::RtpPacketIncoming:
      EventRtp(static_cast<const webrtc::RtcEventRtpPacketIncoming&>(base), result); break;
    case Type::RtpPacketOutgoing: {
      const auto& value = static_cast<const webrtc::RtcEventRtpPacketOutgoing&>(base);
      EventRtp(value, result); result.probe_cluster_id = value.probe_cluster_id(); break;
    }
    default: break;
  }
  return result;
}
std::uint32_t rtc_event_kind(const NativeRtcEvent& event) noexcept {
  return static_cast<std::uint32_t>(event.GetType());
}
std::int64_t rtc_event_timestamp_us(const NativeRtcEvent& event) noexcept {
  return event.timestamp_us();
}
NativeRtcEventLogFactory::NativeRtcEventLogFactory(rust::Box<RustRtcEventLogFactory> factory) noexcept
    : factory_(std::make_shared<rust::Box<RustRtcEventLogFactory>>(std::move(factory))) {}
NativeRtcEventLogFactory::~NativeRtcEventLogFactory() = default;
std::unique_ptr<webrtc::RtcEventLogFactoryInterface> NativeRtcEventLogFactory::CreateAdapter() const noexcept {
  return std::make_unique<RustRtcEventLogFactoryAdapter>(factory_);
}
std::unique_ptr<NativeRtcEventLogFactory> new_rtc_event_log_factory(rust::Box<RustRtcEventLogFactory> factory) noexcept {
  return std::make_unique<NativeRtcEventLogFactory>(std::move(factory));
}
std::unique_ptr<webrtc::RtcEventLog> rtc_event_log_adapter(rust::Box<RustRtcEventLog> logger) noexcept {
  return std::make_unique<RustRtcEventLogAdapter>(std::move(logger));
}
}  // namespace pulsebeam::webrtc_sys
