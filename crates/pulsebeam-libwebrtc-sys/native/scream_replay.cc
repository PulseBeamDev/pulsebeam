#include "pulsebeam-webrtc-sys/native/scream_replay.h"

#include <utility>

#include "api/transport/goog_cc_factory.h"
#include "api/transport/network_control.h"
#include "pulsebeam-webrtc-sys/native/execution.h"
#include "pulsebeam-webrtc-sys/src/lib.rs.h"

namespace pulsebeam::webrtc_sys {
namespace {
using webrtc::DataRate;
using webrtc::DataSize;
using webrtc::TimeDelta;
using webrtc::Timestamp;

webrtc::TargetRateConstraints Constraints(Timestamp now) {
  webrtc::TargetRateConstraints result;
  result.at_time = now;
  result.min_data_rate = DataRate::Zero();
  result.starting_rate = DataRate::BitsPerSec(300000);
  return result;
}

void Apply(ReplayBudget& budget, const webrtc::NetworkControlUpdate& update) {
  if (update.target_rate)
    budget.target_bps = update.target_rate->target_rate.bps_or(-1);
  if (update.congestion_window)
    budget.flight_bytes = update.congestion_window->bytes_or(-1);
  if (update.pacer_config) {
    budget.window_us = update.pacer_config->time_window.us_or(-1);
    budget.data_bytes = update.pacer_config->data_window.bytes_or(-1);
    budget.pad_bytes = update.pacer_config->pad_window.bytes_or(-1);
  }
}
}  // namespace

rust::Vec<ReplayBudget> replay_bwe(const NativeEnvironment& environment,
                                   const NativeManualClock& clock,
                                   rust::Slice<const ReplayStep> steps) noexcept {
  if (steps.size() > 4096 || manual_clock_time_us(clock) != 0) return {};
  webrtc::GoogCcFactoryConfig options;
  options.rfc_8888_feedback_negotiated = true;
  webrtc::GoogCcNetworkControllerFactory factory(std::move(options));
  webrtc::NetworkControllerConfig config{environment.environment()};
  config.constraints = Constraints(Timestamp::Millis(0));
  config.stream_based_config.at_time = config.constraints.at_time;
  config.stream_based_config.max_total_allocated_bitrate = DataRate::BitsPerSec(1000000);
  config.default_pacing_time_window = TimeDelta::Millis(40);
  auto controller = factory.Create(std::move(config));
  if (!controller) return {};

  rust::Vec<ReplayBudget> result;
  ReplayBudget budget{-1, -1, -1, -1, -1};
  std::int64_t sequence = 0;
  const auto advance = [&](Timestamp time) {
    const auto delta = time.us() - manual_clock_time_us(clock);
    return delta >= 0 && advance_manual_clock(clock, delta);
  };
  for (const auto& step : steps) {
    const auto now = Timestamp::Millis(step.at_ms);
    webrtc::TransportPacketsFeedback feedback;
    if (step.action == ReplayAction::Feedback) {
      if (step.sent_ms > step.arrival_ms || step.arrival_ms > step.at_ms) return {};
      const auto send = [&](std::uint32_t ms, bool lost) {
        webrtc::PacketResult packet;
        auto& sent = packet.sent_packet;
        sent.send_time = Timestamp::Millis(ms);
        if (!advance(sent.send_time)) return false;
        sent.size = DataSize::Bytes(1200);
        sent.sequence_number = ++sequence;
        sent.data_in_flight = DataSize::Bytes(feedback.packet_feedbacks.empty() ? 1200 : 2400);
        Apply(budget, controller->OnSentPacket(sent));
        packet.sent_with_ect1 = true;
        packet.reported_lost_for_the_first_time = lost;
        if (!lost) {
          packet.receive_time = Timestamp::Millis(step.arrival_ms);
          packet.arrival_time_offset = now - packet.receive_time;
          packet.ecn = step.ce ? webrtc::EcnMarking::kCe : webrtc::EcnMarking::kEct1;
        }
        feedback.packet_feedbacks.push_back(std::move(packet));
        return true;
      };
      if (step.has_loss && !send(step.lost_ms, true)) return {};
      if (!send(step.sent_ms, false)) return {};
    }
    if (!advance(now)) return {};
    switch (step.action) {
      case ReplayAction::Available: {
        webrtc::NetworkAvailability availability;
        availability.at_time = now;
        availability.network_available = true;
        Apply(budget, controller->OnNetworkAvailability(availability));
        break;
      }
      case ReplayAction::Restart:
      case ReplayAction::Route: {
        webrtc::NetworkRouteChange route;
        route.at_time = now;
        route.constraints = Constraints(now);
        route.restart_bwe = step.action == ReplayAction::Restart;
        Apply(budget, controller->OnNetworkRouteChange(route));
        break;
      }
      case ReplayAction::Timer: {
        webrtc::ProcessInterval timer;
        timer.at_time = now;
        Apply(budget, controller->OnProcessInterval(timer));
        break;
      }
      case ReplayAction::Feedback:
        feedback.feedback_time = now;
        Apply(budget, controller->OnTransportPacketsFeedback(std::move(feedback)));
        break;
      default:
        return {};
    }
    result.push_back(budget);
  }
  return result;
}
}  // namespace pulsebeam::webrtc_sys
