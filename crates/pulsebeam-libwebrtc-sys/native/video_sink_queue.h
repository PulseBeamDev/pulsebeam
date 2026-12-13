#pragma once

#include <cstddef>
#include <cstdint>
#include <deque>
#include <limits>
#include <memory>
#include <mutex>
#include <optional>
#include <utility>

#include "api/video/video_frame.h"
#include "api/video/video_sink_interface.h"
#include "rtc_base/time_utils.h"
#include "pulsebeam-webrtc-sys/native/codec.h"
#include "pulsebeam-webrtc-sys/native/raw_video_frame.h"
#include "pulsebeam-webrtc-sys/src/lib.rs.h"

namespace pulsebeam::webrtc_sys {

// Owning callback collector. Attachment owners retain this object until native
// RemoveSink returns. The observer borrows the native frame only during OnFrame.
class FrameSink final : public webrtc::VideoSinkInterface<webrtc::VideoFrame> {
 public:
  explicit FrameSink(std::optional<rust::Box<RustDecodedVideoObserver>> observer = std::nullopt)
      : observer_(std::move(observer)) {}

  void OnFrame(const webrtc::VideoFrame& frame) override {
    std::lock_guard lock(mutex_);
    if (!active_) return;
    // Optional synchronous facts precede retention loss. This is the SAME sink:
    // no extra VideoSinkWants, decoder, timing, or delivery policy is installed.
    if (observer_) {
      decoded_video_frame_observed(**observer_, NativeVideoFrame(frame), webrtc::TimeMicros());
    }
    // Charge retained native buffers independently of observation.
    if (frame.width() <= 0 || frame.height() <= 0) {
      Lost();
      return;
    }
    const auto bytes = raw_buffer_queue_bytes(*frame.video_frame_buffer(), kMaxBytes);
    if (bytes > kMaxBytes) {
      Lost();
      return;
    }
    while (frames_.size() >= kMaxFrames || queued_bytes_ + bytes > kMaxBytes) {
      queued_bytes_ -= frames_.front().bytes;
      frames_.pop_front();
      Lost();
    }
    frames_.push_back({std::make_unique<NativeVideoFrame>(frame), static_cast<std::size_t>(bytes)});
    queued_bytes_ += static_cast<std::size_t>(bytes);
  }

  std::unique_ptr<NativeVideoFrame> Take() {
    std::lock_guard lock(mutex_);
    if (frames_.empty()) return nullptr;
    auto frame = std::move(frames_.front());
    frames_.pop_front();
    queued_bytes_ -= frame.bytes;
    return std::move(frame.frame);
  }

  std::uint64_t DroppedFrames() {
    std::lock_guard lock(mutex_);
    return dropped_frames_;
  }

  void Deactivate() {
    std::lock_guard lock(mutex_);
    active_ = false;
    frames_.clear();
    queued_bytes_ = 0;
  }

  // Release user state only after the attachment owner's RemoveSink barrier.
  void RetireObserver() {
    std::optional<rust::Box<RustDecodedVideoObserver>> observer;
    {
      std::lock_guard lock(mutex_);
      observer.swap(observer_);
    }
  }

 private:
  void Lost() {
    if (dropped_frames_ != std::numeric_limits<std::uint64_t>::max()) {
      ++dropped_frames_;
    }
  }

  struct QueuedFrame {
    std::unique_ptr<NativeVideoFrame> frame;
    std::size_t bytes;
  };
  static constexpr std::size_t kMaxFrames = 4;
  static constexpr std::size_t kMaxBytes = 16 * 1024 * 1024;
  std::mutex mutex_;
  std::optional<rust::Box<RustDecodedVideoObserver>> observer_;
  std::deque<QueuedFrame> frames_;
  std::size_t queued_bytes_ = 0;
  std::uint64_t dropped_frames_ = 0;
  bool active_ = true;
};

}  // namespace pulsebeam::webrtc_sys
