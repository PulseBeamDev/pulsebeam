#pragma once

#include <cstddef>
#include <cstdint>
#include <memory>
#include <optional>

#include "absl/functional/any_invocable.h"
#include "api/environment/environment.h"
#include "api/field_trials_view.h"
#include "rust/cxx.h"

namespace webrtc {
class Thread;
class Timestamp;
class TaskQueueBase;
}

namespace pulsebeam::webrtc_sys {

struct RustTask;
struct RustRuntimeEnvironmentRetention;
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

  explicit NativeTaskQueueFactory(std::shared_ptr<State> state,
      std::optional<webrtc::Environment> environment = std::nullopt,
      std::shared_ptr<NativeProductionLease> production = nullptr) noexcept;
  ~NativeTaskQueueFactory();

  NativeTaskQueueFactory(const NativeTaskQueueFactory&) = delete;
  NativeTaskQueueFactory& operator=(const NativeTaskQueueFactory&) = delete;

  const std::shared_ptr<State>& state() const noexcept;
  const std::optional<webrtc::Environment>& environment() const noexcept;
  const std::shared_ptr<NativeProductionLease>& production_lease() const noexcept;

 private:
  std::shared_ptr<NativeProductionLease> production_lease_;
  std::optional<webrtc::Environment> environment_;
  std::shared_ptr<State> state_;
};

class NativeTaskQueue final {
 public:
  struct State;

  explicit NativeTaskQueue(std::unique_ptr<State> state) noexcept;
  ~NativeTaskQueue();

  NativeTaskQueue(const NativeTaskQueue&) = delete;
  NativeTaskQueue& operator=(const NativeTaskQueue&) = delete;

  const std::unique_ptr<State>& state() const noexcept;

 private:
  std::unique_ptr<State> state_;
};

class NativeEnvironment final {
 public:
  struct State;

  explicit NativeEnvironment(std::unique_ptr<State> state) noexcept;
  ~NativeEnvironment();

  NativeEnvironment(const NativeEnvironment&) = delete;
  NativeEnvironment& operator=(const NativeEnvironment&) = delete;

  const std::unique_ptr<State>& state() const noexcept;
  webrtc::Environment environment() const noexcept;

 private:
  std::unique_ptr<State> state_;
};

// Binding-internal provenance for the actual builtin VP8 encoder. This owns
// native Environment aliases only, never a Rust driver/Rc executor. Resolution
// requires an exact selected service identity and a bound cooperative factory.
class NativeBuiltinVp8Execution final {
 public:
  struct State;
  explicit NativeBuiltinVp8Execution(std::unique_ptr<State> state) noexcept;
  ~NativeBuiltinVp8Execution();
  void SetCores(int cores) noexcept;
 private:
  friend class NativeBuiltinVp8Scope;
  std::unique_ptr<State> state_;
};
std::shared_ptr<NativeBuiltinVp8Execution> builtin_vp8_execution(
    const NativeEnvironment& selected, const webrtc::Environment& actual,
    bool& valid) noexcept;
class NativeBuiltinVp8Scope final {
 public:
  explicit NativeBuiltinVp8Scope(
      const std::shared_ptr<NativeBuiltinVp8Execution>& execution) noexcept;
  ~NativeBuiltinVp8Scope();
  NativeBuiltinVp8Scope(const NativeBuiltinVp8Scope&) = delete;
  NativeBuiltinVp8Scope& operator=(const NativeBuiltinVp8Scope&) = delete;
 private:
  NativeBuiltinVp8Execution::State* previous_;
};

struct RustEnvironmentFactoryRetention;
class NativeEnvironmentFactory final {
 public:
  struct State;
  explicit NativeEnvironmentFactory(std::unique_ptr<State> state) noexcept;
  ~NativeEnvironmentFactory();
  const std::unique_ptr<State>& state() const noexcept;
 private:
  std::unique_ptr<State> state_;
};
std::unique_ptr<NativeEnvironmentFactory> new_environment_factory() noexcept;
std::unique_ptr<NativeEnvironmentFactory> environment_factory_from_environment(const NativeEnvironment& environment) noexcept;
std::unique_ptr<NativeEnvironmentFactory> clone_environment_factory(const NativeEnvironmentFactory& factory) noexcept;
void environment_factory_set_trials(NativeEnvironmentFactory& factory, std::unique_ptr<NativeFieldTrials> trials) noexcept;
void environment_factory_set_manual_clock(NativeEnvironmentFactory& factory, const NativeManualClock& clock) noexcept;
void environment_factory_set_queues(NativeEnvironmentFactory& factory, const NativeTaskQueueFactory& queues) noexcept;
void environment_factory_set_log(NativeEnvironmentFactory& factory, rust::Box<RustRtcEventLog> log) noexcept;
std::unique_ptr<NativeEnvironment> environment_factory_create(const NativeEnvironmentFactory& factory, rust::Box<RustEnvironmentFactoryRetention> retention) noexcept;
std::unique_ptr<NativeTaskQueueFactory> environment_default_queue_metadata(const NativeEnvironment& environment) noexcept;

class NativeRandomnessLease final {
 public:
  NativeRandomnessLease() noexcept = default;
  ~NativeRandomnessLease();

  NativeRandomnessLease(const NativeRandomnessLease&) = delete;
  NativeRandomnessLease& operator=(const NativeRandomnessLease&) = delete;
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
std::int64_t system_clock_time_us() noexcept;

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
std::unique_ptr<NativeTaskQueue> create_task_queue(
    const NativeTaskQueueFactory& factory,
    rust::Slice<const std::uint8_t> name,
    std::uint8_t priority) noexcept;
bool post_task(const NativeTaskQueue& queue, rust::Box<RustTask> task) noexcept;
bool post_delayed_task(const NativeTaskQueue& queue,
                       std::int64_t delay_us,
                       rust::Box<RustTask> task) noexcept;
bool task_queue_is_current(const NativeTaskQueue& queue) noexcept;
rust::Vec<std::uint8_t> task_queue_name(const NativeTaskQueue& queue) noexcept;
std::size_t run_ready_tasks(const NativeTaskQueueFactory& factory) noexcept;
std::size_t pump_ready_tasks(const NativeTaskQueueFactory& factory,
                            std::size_t budget) noexcept;
std::int64_t next_task_deadline_us(
    const NativeTaskQueueFactory& factory) noexcept;

std::unique_ptr<NativeFieldTrials> parse_field_trials(rust::Str configuration) noexcept;
std::unique_ptr<NativeFieldTrials> h264_receiver_trials(std::unique_ptr<NativeFieldTrials> inherited) noexcept;
std::unique_ptr<NativeFieldTrials> environment_field_trials(const NativeEnvironment& environment) noexcept;
std::unique_ptr<NativeFieldTrials> field_trials_copy(const NativeFieldTrials& view) noexcept;
rust::String field_trials_lookup(const NativeFieldTrials& view, rust::Str key) noexcept;
bool field_trials_is_enabled(const NativeFieldTrials& view, rust::Str key) noexcept;

std::unique_ptr<NativeEnvironment> create_environment(
    const NativeManualClock* clock,
    const NativeTaskQueueFactory& factory,
    std::unique_ptr<webrtc::FieldTrialsView> field_trials,
    rust::Box<RustRtcEventLog> event_log) noexcept;
std::unique_ptr<NativeEnvironment> retain_environment_from_sdk(
    const webrtc::Environment& environment, const NativeEnvironment* selected = nullptr) noexcept;
bool environment_uses_system_clock(const NativeEnvironment& environment) noexcept;
bool environment_uses_manual_clock(const NativeEnvironment& environment) noexcept;
bool environment_clock_identity_matches(const NativeEnvironment& environment,
    const NativeEnvironment& other) noexcept;
bool environment_queue_factory_identity_matches(const NativeEnvironment& environment,
    const NativeEnvironment& other) noexcept;
bool environment_context_retention_contract(const NativeEnvironment& environment,
    const NativeEnvironment& other) noexcept;
std::unique_ptr<NativeTaskQueueFactory> environment_task_queue_factory(
    const NativeEnvironment& environment, const NativeTaskQueueFactory& selected) noexcept;
std::unique_ptr<NativeEnvironment> bind_environment_selection(
    std::unique_ptr<NativeEnvironment> environment, const NativeEnvironment& selected) noexcept;
std::unique_ptr<NativeEnvironment> bind_driver_environment(
    const NativeDriverThread& driver, const NativeEnvironment& environment,
    rust::Box<RustRuntimeEnvironmentRetention> retained) noexcept;
std::unique_ptr<NativeEnvironment> clone_environment(
    const NativeEnvironment& environment) noexcept;
std::int64_t MediaTimestampBits(webrtc::Timestamp value) noexcept;
std::int64_t environment_timestamp(const NativeEnvironment& environment) noexcept;

std::unique_ptr<NativeRandomnessLease> new_seeded_randomness(
    std::uint64_t seed) noexcept;
std::uint64_t next_seeded_random_u64(
    const NativeRandomnessLease& lease) noexcept;

std::unique_ptr<NativeDriverThread> new_driver_thread(
    const NativeManualClock& clock) noexcept;
std::unique_ptr<NativeDriverThread> new_seeded_driver_thread(
    const NativeManualClock& clock, std::uint64_t seed) noexcept;
std::size_t driver_pump(const NativeDriverThread& driver,
                        std::size_t budget) noexcept;
bool driver_run_ready(const NativeDriverThread& driver) noexcept;
bool test_driver_lifecycle_yield(
    const NativeDriverThread& driver,
    const NativeTaskQueueFactory& factory) noexcept;
std::int64_t driver_next_deadline_us(const NativeDriverThread& driver) noexcept;
bool driver_is_current(const NativeDriverThread& driver) noexcept;

}  // namespace pulsebeam::webrtc_sys
