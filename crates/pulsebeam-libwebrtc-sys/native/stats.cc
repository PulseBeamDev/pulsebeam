#include "pulsebeam-webrtc-sys/native/stats.h"
#include "pulsebeam-webrtc-sys/src/lib.rs.h"
#include "api/stats/rtcstats_objects.h"
#include <optional>
#include <string_view>
#include <type_traits>

namespace pulsebeam::webrtc_sys {
namespace {
rust::Vec<std::uint8_t> Bytes(std::string_view value) {
  rust::Vec<std::uint8_t> out;
  out.reserve(value.size());
  for (unsigned char byte : value) out.push_back(byte);
  return out;
}

template <typename T>
void AddStatsField(rust::Vec<FfiStatsField>& fields, const char* name,
                   const std::optional<T>& value) {
  if (!value) {
    return;
  }
  FfiStatsField field;
  field.name = name;
  if constexpr (std::is_same_v<T, std::string>) {
    field.kind = 1;
    field.text = Bytes(*value);
  } else if constexpr (std::is_floating_point_v<T>) {
    field.kind = 4;
    field.decimal = *value;
  } else if constexpr (std::is_same_v<T, bool>) {
    field.kind = 5;
    field.flag = *value;
  } else if constexpr (std::is_signed_v<T>) {
    field.kind = 3;
    field.signed_value = *value;
  } else {
    field.kind = 2;
    field.unsigned_value = *value;
  }
  fields.push_back(std::move(field));
}

FfiStatsRecord NewStatsRecord(const webrtc::RTCStats& stats,
                              std::uint8_t kind) {
  FfiStatsRecord record;
  record.id = Bytes(stats.id());
  record.kind = kind;
  record.timestamp_us = stats.timestamp().us();
  return record;
}
}  // namespace

bool rtc_stats_report_json(const NativeRtcStatsReport& snapshot, rust::Vec<std::uint8_t>& bytes) noexcept {
  for (const auto& stat : *snapshot.value) {
    if (!stat.timestamp().IsFinite()) return false;
  }
  bytes = Bytes(snapshot.value->ToJson());
  return true;
}

rust::Vec<FfiStatsRecord> rtc_stats_records(const NativeRtcStatsReport& snapshot) noexcept {
  const auto& report = snapshot.value;
  rust::Vec<FfiStatsRecord> records;
#define COPY(member) AddStatsField(record.fields, #member, stat->member)
  for (const auto* stat :
       report->GetStatsOfType<webrtc::RTCIceCandidatePairStats>()) {
    auto record = NewStatsRecord(*stat, 1);
    COPY(transport_id); COPY(local_candidate_id); COPY(remote_candidate_id);
    COPY(state); COPY(nominated); COPY(packets_sent); COPY(packets_received);
    COPY(bytes_sent); COPY(bytes_received); COPY(current_round_trip_time);
    COPY(available_outgoing_bitrate); COPY(available_incoming_bitrate);
    records.push_back(std::move(record));
  }
  for (const auto* stat : report->GetStatsOfType<webrtc::RTCTransportStats>()) {
    auto record = NewStatsRecord(*stat, 2);
    COPY(selected_candidate_pair_id); COPY(ice_state); COPY(dtls_state);
    COPY(packets_sent); COPY(packets_received); COPY(bytes_sent);
    COPY(bytes_received);
    records.push_back(std::move(record));
  }
  for (const auto* stat :
       report->GetStatsOfType<webrtc::RTCInboundRtpStreamStats>()) {
    auto record = NewStatsRecord(*stat, 3);
    COPY(kind); COPY(ssrc); COPY(transport_id); COPY(mid);
    COPY(packets_received); COPY(packets_lost); COPY(bytes_received);
    COPY(jitter); COPY(frames_received); COPY(frames_decoded);
    COPY(pli_count); COPY(fir_count);
    records.push_back(std::move(record));
  }
  for (const auto* stat :
       report->GetStatsOfType<webrtc::RTCOutboundRtpStreamStats>()) {
    auto record = NewStatsRecord(*stat, 4);
    COPY(kind); COPY(ssrc); COPY(rtx_ssrc); COPY(pli_count); COPY(transport_id); COPY(mid); COPY(rid);
    COPY(packets_sent); COPY(bytes_sent); COPY(target_bitrate);
    COPY(nack_count);
    COPY(frames_encoded); COPY(frames_sent);
    records.push_back(std::move(record));
  }
  for (const auto* stat :
       report->GetStatsOfType<webrtc::RTCDataChannelStats>()) {
    auto record = NewStatsRecord(*stat, 5);
    COPY(label); COPY(protocol); COPY(state); COPY(data_channel_identifier);
    COPY(messages_sent); COPY(messages_received); COPY(bytes_sent);
    COPY(bytes_received);
    records.push_back(std::move(record));
  }
  for (const auto* stat :
       report->GetStatsOfType<webrtc::RTCRemoteInboundRtpStreamStats>()) {
    auto record = NewStatsRecord(*stat, 6);
    COPY(ssrc); COPY(packets_lost); COPY(jitter);
    records.push_back(std::move(record));
  }
#undef COPY
  return records;
}
}  // namespace pulsebeam::webrtc_sys
