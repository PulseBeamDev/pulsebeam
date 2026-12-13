#pragma once

#include <condition_variable>
#include <cstdint>
#include <deque>
#include <memory>
#include <mutex>
#include <optional>
#include <thread>
#include <utility>

#include "api/environment/environment.h"
#include "api/task_queue/task_queue_factory.h"
#include "api/task_queue/task_queue_base.h"
#include "rtc_base/checks.h"

namespace pulsebeam::webrtc_sys {

// Only the creator destroys environment dependencies. The last SDK alias
// transfers ownership to the creator, never an Rc driver to the releasing thread.
class NativeRuntimeRetirement final {
 public:
  void Retain() {
    RTC_CHECK(creator_ == std::this_thread::get_id());
    ++outstanding_;
  }
  void Release(webrtc::Environment environment) {
    std::lock_guard lock(mutex_);
    ready_.push_back(std::move(environment));
    ++generation_;
    changed_.notify_all();
  }
  void Drain() {
    RTC_CHECK(creator_ == std::this_thread::get_id());
    for (;;) {
      // Destruction may call providers or enqueue another release.
      std::optional<webrtc::Environment> retired;
      {
        std::lock_guard lock(mutex_);
        if (ready_.empty()) return;
        retired.emplace(std::move(ready_.front()));
        ready_.pop_front();
      }
      RTC_CHECK_GT(outstanding_, 0u);
      --outstanding_;
    }
  }
  bool empty() const {
    RTC_CHECK(creator_ == std::this_thread::get_id());
    return outstanding_ == 0;
  }
  std::uint64_t generation() const {
    std::lock_guard lock(mutex_);
    return generation_;
  }
  void Wake() {
    std::lock_guard lock(mutex_);
    ++generation_;
    changed_.notify_all();
  }
  void Wait(std::uint64_t generation) {
    std::unique_lock lock(mutex_);
    changed_.wait(lock, [&] { return generation_ != generation; });
  }
  ~NativeRuntimeRetirement() {
    // A late temporary notification owner may die on another thread, but the
    // creator must already have retired every affine finalizer before that.
    RTC_CHECK_EQ(outstanding_, 0u);
  }
 private:
  const std::thread::id creator_ = std::this_thread::get_id();
  mutable std::mutex mutex_;
  std::condition_variable changed_;
  std::deque<webrtc::Environment> ready_;
  std::size_t outstanding_ = 0;
  std::uint64_t generation_ = 0;
};

// The scoped Environment owns just this factory. Its other utilities borrow
// from the original Environment held here until the final SDK alias retires.
class RuntimeBoundTaskQueueFactory final : public webrtc::TaskQueueFactory {
 public:
  RuntimeBoundTaskQueueFactory(webrtc::Environment original,
      std::shared_ptr<NativeRuntimeRetirement> owner)
      : original_(std::move(original)), owner_(std::move(owner)) {
    owner_->Retain();
  }
  RuntimeBoundTaskQueueFactory(const RuntimeBoundTaskQueueFactory&) = delete;
  RuntimeBoundTaskQueueFactory& operator=(const RuntimeBoundTaskQueueFactory&) = delete;
  ~RuntimeBoundTaskQueueFactory() override { owner_->Release(std::move(original_)); }
  std::unique_ptr<webrtc::TaskQueueBase, webrtc::TaskQueueDeleter> CreateTaskQueue(
      absl::string_view name, Priority priority) const override {
    return original_.task_queue_factory().CreateTaskQueue(name, priority);
  }
 private:
  webrtc::Environment original_;
  std::shared_ptr<NativeRuntimeRetirement> owner_;
};

}  // namespace pulsebeam::webrtc_sys
