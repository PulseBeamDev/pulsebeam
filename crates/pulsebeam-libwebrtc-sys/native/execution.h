#pragma once

#include <cstddef>
#include <cstdint>
#include <memory>
#include <utility>
#include "api/environment/environment.h"
#include "api/field_trials_view.h"
#include "rust/cxx.h"

namespace webrtc {
class Thread;
class Timestamp;
}

namespace pulsebeam::webrtc_sys {

struct RustReadiness;
using NativeFieldTrials = webrtc::FieldTrialsView;
struct RustRtcEventLog;


// Contains only a thread-safe Rust notification state, never engine handles.
class ReadinessSignal final {
 public:
  explicit ReadinessSignal(rust::Box<RustReadiness> readiness) noexcept;
  ~ReadinessSignal();
  void Signal() const noexcept;

 private:
  rust::Box<RustReadiness> readiness_;
};

class NativeReadiness final {
 public:
  explicit NativeReadiness(rust::Box<RustReadiness> readiness) noexcept;
  ~NativeReadiness();
  std::shared_ptr<ReadinessSignal> signal() const noexcept;

 private:
  std::shared_ptr<ReadinessSignal> signal_;
};

std::unique_ptr<NativeReadiness> new_readiness(
    rust::Box<RustReadiness> readiness) noexcept;

inline void SignalReadiness(const std::shared_ptr<ReadinessSignal>& signal) {
  if (signal) signal->Signal();
}

struct ReadinessNotification {
  std::shared_ptr<ReadinessSignal> readiness;
  ~ReadinessNotification() { SignalReadiness(readiness); }
};

// Reserve production before starting any engine queues/threads. Controlled
// acquisition checks the same reservation under the process-hook lock.
class NativeProductionLease final {
 public:
  NativeProductionLease() noexcept = default;
  ~NativeProductionLease();
};
std::unique_ptr<NativeProductionLease> new_production_lease() noexcept;

class NativeManualClock final {
 public:
  struct State;

  explicit NativeManualClock(std::shared_ptr<State> state) noexcept;
  ~NativeManualClock();

  NativeManualClock(const NativeManualClock&) = delete;
  NativeManualClock& operator=(const NativeManualClock&) = delete;

  const std::shared_ptr<State>& state() const noexcept;

 private:
  std::shared_ptr<State> state_;
};

class NativeTaskQueueFactory final {
 public:
  struct State;

  explicit NativeTaskQueueFactory(std::shared_ptr<State> state) noexcept;
  ~NativeTaskQueueFactory();

  NativeTaskQueueFactory(const NativeTaskQueueFactory&) = delete;
  NativeTaskQueueFactory& operator=(const NativeTaskQueueFactory&) = delete;

  const std::shared_ptr<State>& state() const noexcept;

 private:
  std::shared_ptr<State> state_;
};

class NativeEnvironment final {
 public:
  explicit NativeEnvironment(webrtc::Environment environment) noexcept
      : environment_(std::move(environment)) {}
  webrtc::Environment environment() const noexcept { return environment_; }

 private:
  webrtc::Environment environment_;
};

class NativeDriverThread final {
 public:
  struct State;

  explicit NativeDriverThread(std::unique_ptr<State> state) noexcept;
  ~NativeDriverThread();

  NativeDriverThread(const NativeDriverThread&) = delete;
  NativeDriverThread& operator=(const NativeDriverThread&) = delete;

  const std::unique_ptr<State>& state() const noexcept;
  webrtc::Thread* thread() const noexcept;
  bool uses_clock(const NativeManualClock& clock) const noexcept;

 private:
  std::unique_ptr<State> state_;
};

std::unique_ptr<NativeManualClock> new_manual_clock(
    std::int64_t initial_time_us) noexcept;
std::int64_t manual_clock_time_us(const NativeManualClock& clock) noexcept;
bool advance_manual_clock(const NativeManualClock& clock,
                          std::int64_t delta_us) noexcept;

std::unique_ptr<NativeTaskQueueFactory>
new_default_task_queue_factory() noexcept;
std::unique_ptr<NativeTaskQueueFactory> new_cooperative_task_queue_factory(
    const NativeManualClock& clock) noexcept;
bool task_queue_factory_is_cooperative(
    const NativeTaskQueueFactory& factory) noexcept;
bool task_queue_factory_is_current(
    const NativeTaskQueueFactory& factory) noexcept;
bool task_queue_factory_uses_clock(const NativeTaskQueueFactory& factory,
                                   const NativeManualClock& clock) noexcept;
std::unique_ptr<NativeFieldTrials> parse_field_trials(rust::Str configuration) noexcept;
std::unique_ptr<NativeFieldTrials> environment_field_trials(const NativeEnvironment& environment) noexcept;
std::unique_ptr<NativeFieldTrials> field_trials_copy(const NativeFieldTrials& view) noexcept;
rust::String field_trials_lookup(const NativeFieldTrials& view, rust::Str key) noexcept;
bool field_trials_is_enabled(const NativeFieldTrials& view, rust::Str key) noexcept;

std::unique_ptr<NativeEnvironment> create_environment(
    const NativeManualClock* clock,
    const NativeTaskQueueFactory& factory,
    std::unique_ptr<webrtc::FieldTrialsView> field_trials,
    rust::Box<RustRtcEventLog> event_log) noexcept;
bool environment_uses_system_clock(const NativeEnvironment& environment) noexcept;
std::unique_ptr<NativeEnvironment> bind_driver_environment(
    const NativeDriverThread& driver, const NativeEnvironment& environment) noexcept;
std::unique_ptr<NativeEnvironment> clone_environment(
    const NativeEnvironment& environment) noexcept;
std::int64_t MediaTimestampBits(webrtc::Timestamp value) noexcept;
std::int64_t environment_timestamp(const NativeEnvironment& environment) noexcept;

std::unique_ptr<NativeDriverThread> new_seeded_driver_thread(
    const NativeManualClock& clock, std::uint64_t seed) noexcept;
std::size_t driver_pump(const NativeDriverThread& driver,
                        std::size_t budget) noexcept;
std::int64_t driver_next_deadline_us(const NativeDriverThread& driver) noexcept;
bool driver_is_current(const NativeDriverThread& driver) noexcept;

}  // namespace pulsebeam::webrtc_sys
