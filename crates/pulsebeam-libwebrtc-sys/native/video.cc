#include "pulsebeam-webrtc-sys/native/video.h"
#include "pulsebeam-webrtc-sys/native/live_frame_transformer.h"
#include "pulsebeam-webrtc-sys/native/video_sink_queue.h"
#include "pulsebeam-webrtc-sys/native/video_source_controls.h"
#include "pulsebeam-webrtc-sys/native/raw_video_source.h"
#include "pulsebeam-webrtc-sys/native/video_sink_wants.h"
#include "pulsebeam-webrtc-sys/native/source_encoded_video.h"
#include "pc/video_rtp_track_source.h"
#include "pc/video_track_source_proxy.h"
#include "pc/session_description.h"
#include "pulsebeam-webrtc-sys/native/video_codec_values.h"
#include "pulsebeam-webrtc-sys/native/rtp_values.h"
#include "pulsebeam-webrtc-sys/native/rtc_error.h"

#include <algorithm>
#include <atomic>
#include <cmath>
#include <climits>
#include <cstring>
#include <deque>
#include <limits>
#include <map>
#include <mutex>
#include <optional>
#include <string>
#include <type_traits>
#include <utility>
#include <vector>

#include "pulsebeam-webrtc-sys/native/video_encoder_selector.h"
#include "api/frame_transformer_interface.h"
#include "pulsebeam-webrtc-sys/native/frame_callback_slot.h"
#include "pulsebeam-webrtc-sys/native/media_values.h"
#include "api/make_ref_counted.h"
#include "api/media_stream_interface.h"
#include "api/peer_connection_interface.h"
#include "api/rtp_receiver_interface.h"
#include "api/rtp_parameters.h"
#include "api/rtp_sender_interface.h"
#include "api/rtp_transceiver_interface.h"
#include "api/scoped_refptr.h"
#include "api/video/i420_buffer.h"
#include "api/video_codecs/scalability_mode.h"
#include "api/video/video_frame.h"
#include "api/video/video_sink_interface.h"
#include "api/video/video_broadcaster.h"
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
#include "modules/video_capture/video_capture.h"
#include "modules/video_capture/video_capture_factory.h"
#include "modules/desktop_capture/desktop_capturer.h"
#include "modules/desktop_capture/delegated_source_list_controller.h"
#include "modules/desktop_capture/desktop_frame.h"
#include "modules/desktop_capture/desktop_capture_options.h"
#if defined(WEBRTC_USE_PIPEWIRE)
#include "modules/desktop_capture/linux/wayland/base_capturer_pipewire.h"
#include <glib.h>
#endif
#include "libyuv/convert.h"
#include "rtc_base/time_utils.h"
#endif
#include "pc/video_track_source.h"
#include "pulsebeam-webrtc-sys/native/codec.h"
#include "pulsebeam-webrtc-sys/native/execution.h"
#include "system_wrappers/include/clock.h"
#include "pulsebeam-webrtc-sys/native/peer.h"
#include "pulsebeam-webrtc-sys/src/lib.rs.h"
#include "rtc_base/thread.h"

namespace pulsebeam::webrtc_sys {
void rtp_sender_set_encoder_selector(const NativeRtpSender& sender, const NativeVideoEncoderSelector* selector) noexcept {
  sender.sender()->SetEncoderSelector(selector ? selector->value() : nullptr);
}
void rtp_sender_set_owned_encoder_selector(const NativeRtpSender& sender, std::unique_ptr<NativeOwnedVideoEncoderSelector> selector) noexcept {
  sender.sender()->SetEncoderSelector(selector ? selector->Take() : nullptr);
}

namespace {

#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
class ScreenFrameSink final : public webrtc::DesktopCapturer::Callback {
 public:
  ScreenFrameSink(webrtc::scoped_refptr<PushVideoSource> source,
                  const std::atomic<bool>& source_closed,
                  std::atomic<std::uint8_t>& status,
                  webrtc::Clock* clock)
      : source_(std::move(source)), source_closed_(source_closed), status_(status), clock_(clock) {}
  void OnCaptureResult(webrtc::DesktopCapturer::Result result,
                       std::unique_ptr<webrtc::DesktopFrame> frame) override {
    if (source_closed_.load()) return;
    if (result != webrtc::DesktopCapturer::Result::SUCCESS || !frame) {
      if (result == webrtc::DesktopCapturer::Result::ERROR_PERMANENT) {
        auto current = status_.load();
        while (current != 6 && !status_.compare_exchange_weak(current, 4)) {}
      }
      Failed();
      return;
    }
    if (status_.load() == 3 || status_.load() == 4 || status_.load() == 6) return;
    std::uint8_t current = status_.load();
    while (current != 2 && current != 3 && current != 4 && current != 6 &&
           !status_.compare_exchange_weak(current, 2)) {}
    if (current == 3 || current == 4 || current == 6) return;
    const int width = frame->size().width();
    const int height = frame->size().height();
    // Portal/accelerated capturers can return texture-backed frames with no
    // CPU buffer. Do not dereference them or interpret non-ARGB pixels as ARGB.
    const std::int64_t stride = frame->stride();
    const std::int64_t absolute_stride = stride < 0 ? -stride : stride;
    if (width <= 0 || height <= 0 || width > INT32_MAX / 4 ||
        width > INT32_MAX / height / 4 ||
        !frame->data() || frame->pixel_format() != webrtc::FOURCC_ARGB ||
        absolute_stride < std::int64_t(width) * webrtc::DesktopFrame::kBytesPerPixel ||
        absolute_stride > INT32_MAX / height) {
      Failed();
      return;
    }
    auto buffer = webrtc::I420Buffer::Create(width, height);
    if (libyuv::ARGBToI420(frame->data(), frame->stride(),
                          buffer->MutableDataY(), buffer->StrideY(),
                          buffer->MutableDataU(), buffer->StrideU(),
                          buffer->MutableDataV(), buffer->StrideV(),
                          width, height) != 0) {
      Failed();
      return;
    }
    if (status_.load() == 6) return;
    source_->Push(webrtc::VideoFrame::Builder()
                      .set_video_frame_buffer(std::move(buffer))
                      .set_timestamp_us(clock_->CurrentTime().us()).build());
  }
  std::uint64_t failed_frames() const { return failed_frames_.load(); }
 private:
  void Failed() {
    auto old = failed_frames_.load();
    while (old != std::numeric_limits<std::uint64_t>::max() &&
           !failed_frames_.compare_exchange_weak(old, old + 1)) {}
  }
  webrtc::scoped_refptr<PushVideoSource> source_;
  const std::atomic<bool>& source_closed_;
  std::atomic<std::uint8_t>& status_;
  webrtc::Clock* clock_;  // Borrowed from the owning capture's retained options.
  std::atomic<std::uint64_t> failed_frames_{0};
};

class ScreenSelectionObserver final
    : public webrtc::DelegatedSourceListController::Observer {
 public:
  explicit ScreenSelectionObserver(std::atomic<std::uint8_t>& status)
      : status_(status) {}
  void OnSelection() override {
    std::uint8_t pending = 0;
    status_.compare_exchange_strong(pending, 1);
  }
  void OnCancelled() override { SetUnlessSessionClosed(3); }
  void OnError() override { SetUnlessSessionClosed(4); }
 private:
  void SetUnlessSessionClosed(std::uint8_t value) {
    auto current = status_.load();
    while (current != 6 && !status_.compare_exchange_weak(current, value)) {}
  }
  std::atomic<std::uint8_t>& status_;
};

#if defined(WEBRTC_USE_PIPEWIRE)
// Use the same upstream PipeWire capturer selected by the Linux factory, but
// retain the portal notifier event which DesktopCapturer does not expose.
class ObservablePipeWireCapturer final : public webrtc::BaseCapturerPipeWire {
 public:
  ObservablePipeWireCapturer(const webrtc::DesktopCaptureOptions& options,
                            webrtc::CaptureType type,
                            std::atomic<std::uint8_t>& status,
                            const std::atomic<bool>& closed)
      : BaseCapturerPipeWire(options, type), status_(status), closed_(closed) {}
  void OnScreenCastSessionClosed() override {
    auto current = status_.load();
    while (!closed_.load() && current != 3 && current != 4 && current != 6 &&
           !status_.compare_exchange_weak(current, 6)) {}
    BaseCapturerPipeWire::OnScreenCastSessionClosed();
  }
 private:
  std::atomic<std::uint8_t>& status_;
  const std::atomic<bool>& closed_;
};
#endif

class CameraFrameSink final : public webrtc::VideoSinkInterface<webrtc::VideoFrame> {
 public:
  CameraFrameSink(webrtc::scoped_refptr<PushVideoSource> source,
                  const std::atomic<bool>& source_closed,
                  std::atomic<std::int64_t>& last_frame_us,
                  std::atomic<bool>& frame_seen)
      : source_(std::move(source)), source_closed_(source_closed),
        last_frame_us_(last_frame_us), frame_seen_(frame_seen) {}
  void OnFrame(const webrtc::VideoFrame& frame) override {
    if (source_closed_.load()) return;
    last_frame_us_.store(webrtc::TimeMicros());
    frame_seen_.store(true);
    source_->Push(frame);
  }
 private:
  webrtc::scoped_refptr<PushVideoSource> source_;
  const std::atomic<bool>& source_closed_;
  std::atomic<std::int64_t>& last_frame_us_;
  std::atomic<bool>& frame_seen_;
};
#endif



// Raw interception consumes receiver frames before native reference finding.
// Ordered observation snapshots metadata and forwards the original unchanged;
// decoder ingress then selects snapshots using the SDK stream and RTP identity.
// Keep one transformer per receiver lifetime: replacing upstream's delegate
// does not reset the old callback registration in this pinned revision.
// Dispatch owned observations only after releasing collector locks. Shared
// ownership fences concurrent callback retirement and native sink teardown.
struct EncodedObserverNotification {
  std::shared_ptr<rust::Box<RustEncodedVideoObserver>> observer;
  FfiEncodedVideoFrame frame{};
  std::uint64_t dropped = 0;
  ~EncodedObserverNotification() {
    if (observer && (frame.available || dropped))
      encoded_video_frame_observed(**observer, std::move(frame), dropped);
  }
};

class EncodedFrameCollector
    : public webrtc::FrameTransformerInterface {
 public:
  EncodedFrameCollector(std::shared_ptr<ReadinessSignal> readiness, bool ordered,
      std::optional<rust::Box<RustEncodedVideoObserver>> observer = std::nullopt)
      : readiness_(std::move(readiness)), ordered_(ordered) {
    if (observer) observer_ =
        std::make_shared<rust::Box<RustEncodedVideoObserver>>(std::move(*observer));
  }
  void Transform(std::unique_ptr<webrtc::TransformableFrameInterface> frame) override {
    ReadinessNotification notify{};
    EncodedObserverNotification observation;
    std::shared_ptr<StockFrameCallbackSlot> callback;
    {
      std::lock_guard lock(mutex_);
      if (active_ && frame->GetDirection() ==
                         webrtc::TransformableFrameInterface::Direction::kReceiver) {
        observation.observer = observer_;
        auto* video = static_cast<webrtc::TransformableVideoFrameInterface*>(frame.get());
        const auto data = frame->GetData();
        if (data.size() <= kMaxBytes) {
          auto& queue = ordered_ ? pending_frames_ : frames_;
          auto& queued_bytes = ordered_ ? pending_bytes_ : queued_bytes_;
          const auto max_frames = ordered_ ? kMaxPendingFrames : kMaxFrames;
          while (!queue.empty() &&
                 (queue.size() >= max_frames ||
                  queued_bytes > kMaxBytes - data.size())) {
            queued_bytes -= queue.front().data.size();
            queue.pop_front();
            Lost();
            ++observation.dropped;
          }
          StoredFrame snapshot;
          snapshot.data.assign(data.begin(), data.end());
          snapshot.mime_type = frame->GetMimeType();
          snapshot.rtp_timestamp = frame->GetTimestamp();
          snapshot.ssrc = frame->GetSsrc();
          snapshot.payload_type = frame->GetPayloadType();
          snapshot.key_frame = video->IsKeyFrame();
          snapshot.rid = video->Rid();
          if (auto time = video->CaptureTime()) snapshot.capture_time_us = MediaTimestampBits(*time);
          if (auto time = video->ReceiveTime()) snapshot.receive_time_us = MediaTimestampBits(*time);
          const auto metadata = video->Metadata();
          snapshot.frame_id = metadata.GetFrameId();
          if (snapshot.frame_id) {
            snapshot.spatial_index = metadata.GetSpatialIndex();
            snapshot.temporal_index = metadata.GetTemporalIndex();
            if (auto dependencies = metadata.GetDependencies()) {
              snapshot.dependencies.assign(dependencies->begin(), dependencies->end());
            }
            for (auto indication : metadata.GetDecodeTargetIndications())
              snapshot.decode_target_indications.push_back(static_cast<std::uint8_t>(indication));
          }
          queued_bytes += snapshot.data.size();
          queue.push_back(std::move(snapshot));
        } else {
          Lost();
          ++observation.dropped;
        }
        if (!ordered_) {
          notify.readiness = readiness_;
          return;
        }
      }
      const auto it = callbacks_.find(frame->GetSsrc());
      if (it != callbacks_.end()) callback = it->second;
    }
    // Native reference finding, frame buffering, and decode scheduling remain
    // authoritative. The decoder observer selects only inputs reaching that path.
    if (callback) callback->OnTransformedFrame(std::move(frame));
  }

  void OnSelected(const webrtc::EncodedImage& frame, std::uint32_t ssrc) {
    ReadinessNotification notify{};
    EncodedObserverNotification observation;
    {
      std::lock_guard lock(mutex_);
      if (!active_ || !ordered_ || !callbacks_.contains(ssrc)) return;
      observation.observer = observer_;
      if (!frame.data() || frame.size() == 0) {
        Lost();
        observation.dropped = 1;
        return;
      }
      const auto rtp_timestamp = frame.RtpTimestamp();
      const auto match = std::find_if(
          pending_frames_.begin(), pending_frames_.end(), [&](const StoredFrame& candidate) {
            return candidate.rtp_timestamp == rtp_timestamp &&
                   candidate.ssrc == ssrc;
          });
      if (match == pending_frames_.end() ||
          match->key_frame != (frame.frame_type() == webrtc::VideoFrameType::kVideoFrameKey) ||
          match->data.size() != frame.size() ||
          !std::equal(match->data.begin(), match->data.end(), frame.data())) {
        Lost();
        observation.dropped = 1;
        return;
      }
      StoredFrame snapshot = std::move(*match);
      pending_bytes_ -= snapshot.data.size();
      pending_frames_.erase(match);
      if (observation.observer) observation.frame = Snapshot(snapshot);
      while (!frames_.empty() &&
             (frames_.size() >= kMaxFrames ||
              queued_bytes_ > kMaxBytes - snapshot.data.size())) {
        queued_bytes_ -= frames_.front().data.size();
        frames_.pop_front();
        Lost();
      }
      queued_bytes_ += snapshot.data.size();
      frames_.push_back(std::move(snapshot));
      notify.readiness = readiness_;
    }
  }

  void RegisterTransformedFrameSinkCallback(
      webrtc::scoped_refptr<webrtc::TransformedFrameCallback> callback,
      std::uint32_t ssrc) override {
    auto replacement = std::make_shared<StockFrameCallbackSlot>(std::move(callback));
    std::shared_ptr<StockFrameCallbackSlot> retired;
    {
      std::lock_guard lock(mutex_);
      retired = std::exchange(callbacks_[ssrc], std::move(replacement));
    }
    if (retired) retired->Retire();
  }
  void UnregisterTransformedFrameSinkCallback(std::uint32_t ssrc) override {
    std::shared_ptr<StockFrameCallbackSlot> retired;
    {
      std::lock_guard lock(mutex_);
      const auto it = callbacks_.find(ssrc);
      if (it != callbacks_.end()) {
        retired = std::move(it->second);
        callbacks_.erase(it);
      }
    }
    if (retired) retired->Retire();
  }

  FfiEncodedVideoFrame Take() {
    std::lock_guard lock(mutex_);
    FfiEncodedVideoFrame result{};
    if (frames_.empty()) return result;
    auto frame = std::move(frames_.front());
    frames_.pop_front();
    queued_bytes_ -= frame.data.size();
    return Snapshot(frame);
  }
  std::uint64_t DroppedFrames() {
    std::lock_guard lock(mutex_);
    return dropped_frames_;
  }
  void Deactivate() {
    std::shared_ptr<rust::Box<RustEncodedVideoObserver>> retired;
    {
      std::lock_guard lock(mutex_);
      active_ = false;
      pending_frames_.clear();
      pending_bytes_ = 0;
      frames_.clear();
      queued_bytes_ = 0;
      retired = std::move(observer_);
    }
    if (retired) encoded_video_observer_closed(**retired);
  }

 private:
  void Lost() {
    if (dropped_frames_ != std::numeric_limits<std::uint64_t>::max()) ++dropped_frames_;
  }
  struct StoredFrame {
    std::vector<std::uint8_t> data;
    std::string mime_type;
    std::uint32_t rtp_timestamp = 0;
    std::uint32_t ssrc = 0;
    std::uint8_t payload_type = 0;
    bool key_frame = false;
    std::optional<std::string> rid;
    std::optional<std::int64_t> capture_time_us;
    std::optional<std::int64_t> receive_time_us;
    std::optional<std::int64_t> frame_id;
    std::int32_t spatial_index = 0;
    std::int32_t temporal_index = 0;
    std::vector<std::int64_t> dependencies;
    std::vector<std::uint8_t> decode_target_indications;
  };
  static FfiEncodedVideoFrame Snapshot(const StoredFrame& frame) {
    FfiEncodedVideoFrame result{};
    result.available = true;
    for (auto byte : frame.data) result.data.push_back(byte);
    result.mime_type = frame.mime_type;
    result.rtp_timestamp = frame.rtp_timestamp;
    result.ssrc = frame.ssrc;
    result.payload_type = frame.payload_type;
    result.key_frame = frame.key_frame;
    result.has_rid = frame.rid.has_value();
    result.rid = frame.rid.value_or("");
    result.has_capture_time = frame.capture_time_us.has_value();
    result.capture_time_us = frame.capture_time_us.value_or(0);
    result.has_receive_time = frame.receive_time_us.has_value();
    result.receive_time_us = frame.receive_time_us.value_or(0);
    result.has_frame_id = frame.frame_id.has_value();
    result.frame_id = frame.frame_id.value_or(0);
    result.spatial_index = frame.spatial_index;
    result.temporal_index = frame.temporal_index;
    for (auto dependency : frame.dependencies) result.dependencies.push_back(dependency);
    for (auto indication : frame.decode_target_indications)
      result.decode_target_indications.push_back(indication);
    return result;
  }
  const std::shared_ptr<ReadinessSignal> readiness_;
  std::shared_ptr<rust::Box<RustEncodedVideoObserver>> observer_;
  const bool ordered_;
  // Native reference recovery can synchronously release a two-second 30 fps
  // history before the host can drain it. The byte cap still bounds retention.
  static constexpr std::size_t kMaxFrames = 64;
  static constexpr std::size_t kMaxPendingFrames = 512;
  static constexpr std::size_t kMaxBytes = 4 * 1024 * 1024;
  std::mutex mutex_;
  std::map<std::uint32_t, std::shared_ptr<StockFrameCallbackSlot>> callbacks_;
  std::deque<StoredFrame> pending_frames_;
  std::size_t pending_bytes_ = 0;
  std::deque<StoredFrame> frames_;
  std::size_t queued_bytes_ = 0;
  std::uint64_t dropped_frames_ = 0;
  bool active_ = true;
};

std::optional<webrtc::RtpTransceiverDirection> Direction(std::uint8_t value) {
  if (value > static_cast<std::uint8_t>(
                  webrtc::RtpTransceiverDirection::kInactive)) {
    return std::nullopt;
  }
  return static_cast<webrtc::RtpTransceiverDirection>(value);
}

void SetError(const webrtc::RTCError& rtc_error, std::uint8_t& error_type,
              rust::String& error) {
  error_type = static_cast<std::uint8_t>(rtc_error.type());
  error = rtc_error.message();
}

webrtc::scoped_refptr<webrtc::VideoTrackInterface> VideoTrack(
    const webrtc::scoped_refptr<webrtc::MediaStreamTrackInterface>& track) {
  if (!track || track->kind() != webrtc::MediaStreamTrackInterface::kVideoKind) {
    return nullptr;
  }
  return webrtc::scoped_refptr<webrtc::VideoTrackInterface>(
      static_cast<webrtc::VideoTrackInterface*>(track.get()));
}

}  // namespace

// The SDK portal uses GIO's thread-default context but supplies no pump.
// Use an isolated context on the existing SDK role: pumping the global GTK
// context here could dispatch unrelated UI callbacks on the wrong OS thread.
// No new executor or process-global binding registry is introduced. The SDK's
// PortalGuard gates late callbacks after retirement. The SDK does not expose
// cancellation-completion accounting; Stop drains ready work, not future I/O.
// See the documented native limitation for SDK-only pending GTask resources.
class CaptureGlibContext final : public std::enable_shared_from_this<CaptureGlibContext> {
 public:
  explicit CaptureGlibContext(webrtc::Thread* role) : role_(role) {
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && defined(WEBRTC_USE_PIPEWIRE) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
    context_ = g_main_context_new();
#endif
  }
  ~CaptureGlibContext() {
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && defined(WEBRTC_USE_PIPEWIRE) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
    g_main_context_unref(context_);
#endif
  }
  static std::shared_ptr<CaptureGlibContext> Create(webrtc::Thread* role) {
    auto result = std::make_shared<CaptureGlibContext>(role);
    result->Schedule();
    return result;
  }
  bool IsCurrent() const {
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && defined(WEBRTC_USE_PIPEWIRE) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
    return role_->IsCurrent() && g_main_context_is_owner(context_);
#else
    return false;
#endif
  }
  class Scope {
   public:
    explicit Scope(const CaptureGlibContext* owner) : owner_(owner) {
      (void)owner_;
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && defined(WEBRTC_USE_PIPEWIRE) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
      if (owner_) g_main_context_push_thread_default(owner_->context_);
#endif
    }
    ~Scope() {
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && defined(WEBRTC_USE_PIPEWIRE) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
      if (owner_) g_main_context_pop_thread_default(owner_->context_);
#endif
    }
   private:
    const CaptureGlibContext* owner_;
  };
  template <typename F> auto Call(F&& call) const -> std::invoke_result_t<F> {
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && defined(WEBRTC_USE_PIPEWIRE) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
    auto invoke = [&]() -> std::invoke_result_t<F> {
      Scope scope(this);
      return std::forward<F>(call)();
    };
    return role_->IsCurrent() ? invoke() : role_->BlockingCall(invoke);
#else
    return std::forward<F>(call)();
#endif
  }
  void Stop() {
    active_.store(false);
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && defined(WEBRTC_USE_PIPEWIRE) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
    // Called on the role after SDK destruction invalidates PortalGuard and
    // joins stream callbacks. Ready cancellation/unsubscribe work is safe to
    // dispatch. An empty queue is NOT proof that all asynchronous I/O finished.
    while (g_main_context_iteration(context_, false)) {}
#endif
  }
 private:
  void Schedule() {
    (void)role_;
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && defined(WEBRTC_USE_PIPEWIRE) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
    std::weak_ptr<CaptureGlibContext> weak = shared_from_this();
    role_->PostDelayedTask([weak] {
      auto owner = weak.lock();
      if (!owner || !owner->active_.load()) return;
      // A bounded batch lets other SDK queue work run even when GIO stays ready.
      // This context contains SDK portal work only, never application GTK work.
      if (g_main_context_acquire(owner->context_)) {
        {
          Scope scope(owner.get());
          for (unsigned i = 0; i < 32 && owner->active_.load(); ++i)
            if (!g_main_context_iteration(owner->context_, false)) break;
        }
        g_main_context_release(owner->context_);
      }
      if (owner->active_.load()) owner->Schedule();
    }, webrtc::TimeDelta::Millis(2));
#endif
  }
  webrtc::Thread* role_;
  std::atomic<bool> active_{true};
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && defined(WEBRTC_USE_PIPEWIRE) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  GMainContext* context_;
#endif
};

struct NativeScreenCapture::State {
  webrtc::Thread* role = nullptr;
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  std::optional<webrtc::DesktopCaptureOptions> options;
  std::shared_ptr<CaptureGlibContext> context;
  std::unique_ptr<webrtc::DesktopCapturer> capturer;
  std::unique_ptr<ScreenFrameSink> sink;
  std::unique_ptr<ScreenSelectionObserver> selection;
#endif
  std::atomic<std::uint8_t> status{0};
  std::uint64_t final_failed_frames = 0;
  std::atomic<bool> closed{false};
  ~State() {
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
    // Also covers failed construction after observer installation. The SDK
    // must retire borrowed sink/observer pointers before those members die.
    capturer.reset();
    if (context) context->Stop();
#endif
  }
};

struct NativeCamera::State {
  webrtc::Thread* role = nullptr;
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  webrtc::scoped_refptr<webrtc::VideoCaptureModule> module;
  std::unique_ptr<CameraFrameSink> sink;
  std::atomic<std::int64_t> last_frame_us{0};
  std::atomic<bool> frame_seen{false};
#endif
  std::atomic<bool> closed{false};
};

struct NativeVideoSource::State {
  webrtc::scoped_refptr<PushVideoSource> source;
  webrtc::Thread* signaling_thread = nullptr;
  webrtc::Thread* worker_thread = nullptr;
  std::atomic<bool> closed{false};
};

struct NativeVideoTrack::State {
  webrtc::scoped_refptr<webrtc::VideoTrackInterface> track;
};

struct NativeVideoSourceView::State {
  webrtc::scoped_refptr<webrtc::VideoTrackSourceInterface> source;
  webrtc::scoped_refptr<PushVideoSource> producer;
  webrtc::VideoBroadcaster* remote_broadcaster = nullptr;
  webrtc::Thread* signaling = nullptr;
  webrtc::Thread* worker = nullptr;
};
struct NativeVideoObserver::State final : webrtc::ObserverInterface {
  webrtc::scoped_refptr<webrtc::VideoTrackSourceInterface> source;
  webrtc::scoped_refptr<webrtc::VideoTrackInterface> track;
  webrtc::Thread* signaling = nullptr;
  bool registered = false;  // signaling only
  std::mutex mutex;
  std::size_t capacity = 0;
  std::size_t pending = 0;
  std::uint64_t dropped = 0;
  webrtc::NotifierInterface* notifier() const {
    return source ? static_cast<webrtc::NotifierInterface*>(source.get())
                  : static_cast<webrtc::NotifierInterface*>(track.get());
  }
  void OnChanged() override {
    std::lock_guard lock(mutex);
    if (pending < capacity) ++pending;
    else if (dropped != std::numeric_limits<std::uint64_t>::max()) ++dropped;
  }
};
NativeVideoSourceView::NativeVideoSourceView(std::unique_ptr<State> state) noexcept : state_(std::move(state)) {}
NativeVideoSourceView::~NativeVideoSourceView() {
  state_->signaling->BlockingCall([&] {
    state_->producer = nullptr;
    state_->source = nullptr;
  });
}
const std::unique_ptr<NativeVideoSourceView::State>& NativeVideoSourceView::state() const noexcept { return state_; }
std::uint64_t video_source_rejected_sink_requests(const NativeVideoSource& source) noexcept {
  return source.state()->source->broadcaster().RejectedRequests();
}
std::unique_ptr<NativeVideoSourceView> video_source_as_view(const NativeVideoSource& source) noexcept {
  auto state = std::make_unique<NativeVideoSourceView::State>();
  state->signaling = source.state()->signaling_thread;
  state->worker = source.state()->worker_thread;
  state->signaling->BlockingCall([&] {
    state->source = source.state()->source;
    state->producer = source.state()->source;
  });
  return std::make_unique<NativeVideoSourceView>(std::move(state));
}
std::unique_ptr<NativeVideoSourceView> video_track_source(const NativeVideoTrack& track, const NativePeerConnectionFactory& factory) noexcept {
  auto state = std::make_unique<NativeVideoSourceView::State>();
  state->signaling = factory.signaling_thread();
  state->worker = factory.worker_thread();
  state->signaling->BlockingCall([&] {
    state->source = track.state()->track->GetSource();
    if (!state->source) return;
    // Closed safe-Rust construction: all tracks are SDK VideoTrack objects,
    // whose GetSource returns this exact proxy specialization. Its immutable
    // internal source is either our Push source or SDK VideoRtpTrackSource.
    // No user SourceInterface/TrackInterface injection exists in this graph.
    auto* internal = static_cast<webrtc::VideoTrackSourceProxyWithInternal<
        webrtc::VideoTrackSourceInterface>*>(state->source.get())->internal();
    if (internal->remote()) {
      state->remote_broadcaster = static_cast<webrtc::VideoBroadcaster*>(
          static_cast<webrtc::VideoRtpTrackSource*>(internal)->source());
    } else {
      state->producer = static_cast<PushVideoSource*>(internal);
    }
  });
  if (!state->source) return nullptr;
  return std::make_unique<NativeVideoSourceView>(std::move(state));
}
std::unique_ptr<NativeVideoSourceView> video_track_source_from_producer(
    const NativeVideoTrack& track, const NativePeerConnectionFactory& factory,
    const NativeVideoSource& source) noexcept {
  auto view = video_track_source(track, factory);
  if (view && view->state()->producer.get() != source.state()->source.get()) return nullptr;
  return view;
}
bool video_source_view_rejected_sink_requests(
    const NativeVideoSourceView& source, std::uint64_t& count) noexcept {
  if (!source.state()->producer) return false;
  count = source.state()->producer->broadcaster().RejectedRequests();
  return true;
}
struct NativeVideoSourceEncodedSink::State {
  webrtc::scoped_refptr<webrtc::VideoTrackSourceInterface> source;
  webrtc::Thread* worker = nullptr;
  SourceEncodedFrameSink sink;
  bool closed = false;
};
NativeVideoSourceEncodedSink::NativeVideoSourceEncodedSink(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeVideoSourceEncodedSink::~NativeVideoSourceEncodedSink() { video_source_encoded_close(*this); }
const std::unique_ptr<NativeVideoSourceEncodedSink::State>&
NativeVideoSourceEncodedSink::state() const noexcept { return state_; }
std::unique_ptr<NativeVideoSourceEncodedSink> video_source_attach_encoded_output(
    const NativeVideoSourceView& source) noexcept {
  if (!source.state()->signaling->BlockingCall([&] {
        return source.state()->source->SupportsEncodedOutput();
      })) return nullptr;
  auto state = std::make_unique<NativeVideoSourceEncodedSink::State>();
  state->source = source.state()->source;
  state->worker = source.state()->worker;
  state->worker->BlockingCall([&] { state->source->AddEncodedSink(&state->sink); });
  return std::make_unique<NativeVideoSourceEncodedSink>(std::move(state));
}
FfiRecordableVideoFrame video_source_encoded_take_frame(const NativeVideoSourceEncodedSink& sink) noexcept {
  return sink.state()->sink.Take();
}
FfiVideoSinkEvent video_source_encoded_take_event(const NativeVideoSourceEncodedSink& sink) noexcept {
  return sink.state()->sink.TakeEvent();
}
std::uint64_t video_source_encoded_dropped_frames(const NativeVideoSourceEncodedSink& sink) noexcept {
  return sink.state()->sink.DroppedFrames();
}
std::uint64_t video_source_encoded_dropped_events(const NativeVideoSourceEncodedSink& sink) noexcept {
  return sink.state()->sink.DroppedEvents();
}
void video_source_encoded_close(const NativeVideoSourceEncodedSink& sink) noexcept {
  auto& state = *sink.state();
  if (state.closed) return;
  state.closed = true;
  state.sink.Deactivate();
  state.worker->BlockingCall([&] { state.source->RemoveEncodedSink(&state.sink); });
}

void video_source_view_request_refresh(const NativeVideoSourceView& view) noexcept {
  RequestVideoSourceRefresh(*view.state()->source, *view.state()->worker);
}
void video_source_view_generate_key_frame(const NativeVideoSourceView& view) noexcept {
  GenerateVideoSourceKeyFrame(*view.state()->source, *view.state()->worker);
}
void video_source_view_process_constraints(const NativeVideoSourceView& view,
    bool has_min, double min, bool has_max, double max) noexcept {
  webrtc::VideoTrackSourceConstraints constraints;
  if (has_min) constraints.min_fps = min;
  if (has_max) constraints.max_fps = max;
  ProcessVideoSourceConstraints(*view.state()->source, *view.state()->worker, constraints);
}
void video_track_request_refresh(const NativeVideoTrack& track) noexcept {
  track.state()->track->RequestRefreshFrame();
}
bool video_source_views_same_interface(const NativeVideoSourceView& a, const NativeVideoSourceView& b) noexcept {
  return a.state()->source.get() == b.state()->source.get();
}
std::uint8_t video_source_view_state(const NativeVideoSourceView& source) noexcept {
  return source.state()->signaling->BlockingCall([&] { return static_cast<std::uint8_t>(source.state()->source->state()); });
}
bool video_source_view_remote(const NativeVideoSourceView& source) noexcept {
  return source.state()->signaling->BlockingCall([&] { return source.state()->source->remote(); });
}
bool video_source_view_screencast(const NativeVideoSourceView& source) noexcept {
  return source.state()->signaling->BlockingCall([&] { return source.state()->source->is_screencast(); });
}
std::int8_t video_source_view_denoising(const NativeVideoSourceView& source) noexcept {
  return source.state()->signaling->BlockingCall([&]() -> std::int8_t {
    const auto value = source.state()->source->needs_denoising();
    return value ? static_cast<std::int8_t>(*value) : -1;
  });
}
bool video_source_view_encoded_output(const NativeVideoSourceView& source) noexcept {
  return source.state()->signaling->BlockingCall([&] { return source.state()->source->SupportsEncodedOutput(); });
}
FfiVideoSourceStats video_source_view_stats(const NativeVideoSourceView& source) noexcept {
  return source.state()->signaling->BlockingCall([&] {
    FfiVideoSourceStats out;
    webrtc::VideoTrackSourceInterface::Stats stats{};
    if (source.state()->source->GetStats(&stats)) {
      out.available = true;
      out.input_width = stats.input_width;
      out.input_height = stats.input_height;
    }
    return out;
  });
}
NativeVideoObserver::NativeVideoObserver(std::unique_ptr<State> state) noexcept : state_(std::move(state)) {}
NativeVideoObserver::~NativeVideoObserver() {
  video_observer_close(*this);
  state_->signaling->BlockingCall([&] { state_->source = nullptr; state_->track = nullptr; });
}
const std::unique_ptr<NativeVideoObserver::State>& NativeVideoObserver::state() const noexcept { return state_; }
std::unique_ptr<NativeVideoObserver> video_source_view_observe(const NativeVideoSourceView& source, std::size_t capacity) noexcept {
  if (!capacity) return nullptr;
  auto state = std::make_unique<NativeVideoObserver::State>();
  state->signaling = source.state()->signaling;
  state->capacity = capacity;
  state->signaling->BlockingCall([&] {
    state->source = source.state()->source;
    state->notifier()->RegisterObserver(state.get());
    state->registered = true;
  });
  return std::make_unique<NativeVideoObserver>(std::move(state));
}
std::unique_ptr<NativeVideoObserver> video_track_observe(const NativeVideoTrack& track, const NativePeerConnectionFactory& factory, std::size_t capacity) noexcept {
  if (!capacity) return nullptr;
  auto state = std::make_unique<NativeVideoObserver::State>();
  state->signaling = factory.signaling_thread();
  state->capacity = capacity;
  state->signaling->BlockingCall([&] {
    state->track = track.state()->track;
    state->notifier()->RegisterObserver(state.get());
    state->registered = true;
  });
  return std::make_unique<NativeVideoObserver>(std::move(state));
}
bool video_observer_take(const NativeVideoObserver& observer) noexcept {
  auto& state = *observer.state();
  std::lock_guard lock(state.mutex);
  if (!state.pending) return false;
  --state.pending;
  return true;
}
std::uint64_t video_observer_take_dropped(const NativeVideoObserver& observer) noexcept {
  auto& state = *observer.state();
  std::lock_guard lock(state.mutex);
  return std::exchange(state.dropped, 0);
}
void video_observer_close(const NativeVideoObserver& observer) noexcept {
  auto& state = *observer.state();
  state.signaling->BlockingCall([&] {
    if (!state.registered) return;
    state.notifier()->UnregisterObserver(&state);
    state.registered = false;
  });
}

struct NativeEncodedVideoSink::State {
  webrtc::scoped_refptr<EncodedFrameCollector> collector;
  std::shared_ptr<EncodedFrameSelection> selection;
  std::atomic<bool> closed{false};
};

struct NativeVideoSink::State {
  webrtc::scoped_refptr<webrtc::VideoTrackSourceInterface> source;
  webrtc::scoped_refptr<PushVideoSource> producer;
  webrtc::VideoBroadcaster* remote_broadcaster = nullptr;
  webrtc::Thread* worker = nullptr;
  webrtc::scoped_refptr<webrtc::VideoTrackInterface> track;
  std::unique_ptr<FrameSink> sink;
  std::atomic<bool> closed{false};
};

struct NativeRtpSender::State {
  webrtc::scoped_refptr<webrtc::RtpSenderInterface> sender;
  webrtc::scoped_refptr<webrtc::RtpTransceiverInterface> owner;
};

struct NativeRtpReceiver::State {
  webrtc::scoped_refptr<webrtc::RtpReceiverInterface> receiver;
};

struct NativeRtpTransceiver::State {
  webrtc::scoped_refptr<webrtc::RtpTransceiverInterface> transceiver;
};

struct NativeTransceiverList::State {
  std::vector<webrtc::scoped_refptr<webrtc::RtpTransceiverInterface>> transceivers;
};

NativeScreenCapture::NativeScreenCapture(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeScreenCapture::~NativeScreenCapture() { close_screen(*this); }
const std::unique_ptr<NativeScreenCapture::State>&
NativeScreenCapture::state() const noexcept { return state_; }

NativeCamera::NativeCamera(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeCamera::~NativeCamera() { close_camera(*this); }
const std::unique_ptr<NativeCamera::State>& NativeCamera::state() const noexcept {
  return state_;
}

NativeVideoSource::NativeVideoSource(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeVideoSource::~NativeVideoSource() {
  close_video_source(*this);
  if (state_ && state_->source && state_->signaling_thread) {
    state_->signaling_thread->BlockingCall([this] { state_->source = nullptr; });
  }
}
const std::unique_ptr<NativeVideoSource::State>&
NativeVideoSource::state() const noexcept {
  return state_;
}

NativeVideoTrack::NativeVideoTrack(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeVideoTrack::~NativeVideoTrack() = default;
const std::unique_ptr<NativeVideoTrack::State>&
NativeVideoTrack::state() const noexcept {
  return state_;
}

NativeEncodedVideoSink::NativeEncodedVideoSink(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeEncodedVideoSink::~NativeEncodedVideoSink() {
  close_encoded_video_sink(*this);
}
const std::unique_ptr<NativeEncodedVideoSink::State>&
NativeEncodedVideoSink::state() const noexcept {
  return state_;
}

NativeVideoSink::NativeVideoSink(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeVideoSink::~NativeVideoSink() { close_video_sink(*this); }
const std::unique_ptr<NativeVideoSink::State>&
NativeVideoSink::state() const noexcept {
  return state_;
}

NativeRtpSender::NativeRtpSender(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeRtpSender::~NativeRtpSender() = default;
webrtc::scoped_refptr<webrtc::RtpSenderInterface> NativeRtpSender::sender() const noexcept { return state_->sender; }
const std::unique_ptr<NativeRtpSender::State>&
NativeRtpSender::state() const noexcept {
  return state_;
}


NativeRtpReceiver::NativeRtpReceiver(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeRtpReceiver::~NativeRtpReceiver() = default;
const std::unique_ptr<NativeRtpReceiver::State>&
NativeRtpReceiver::state() const noexcept {
  return state_;
}
webrtc::scoped_refptr<webrtc::RtpReceiverInterface>
NativeRtpReceiver::receiver() const noexcept { return state_->receiver; }

NativeRtpTransceiver::NativeRtpTransceiver(
    std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeRtpTransceiver::~NativeRtpTransceiver() = default;
const std::unique_ptr<NativeRtpTransceiver::State>&
NativeRtpTransceiver::state() const noexcept {
  return state_;
}

bool screen_sources(bool windows, rust::Vec<FfiScreenSource>& screens,
                    rust::String& error) noexcept {
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  auto options = webrtc::DesktopCaptureOptions::CreateDefault();
  auto capturer = windows
      ? webrtc::DesktopCapturer::CreateWindowCapturer(options)
      : webrtc::DesktopCapturer::CreateScreenCapturer(options);
  if (!capturer) { error = "desktop capture unavailable on this platform"; return false; }
  webrtc::DesktopCapturer::SourceList sources;
  if (!capturer->GetSourceList(&sources)) {
    error = "screen source enumeration failed";
    return false;
  }
  for (const auto& source : sources) {
    FfiScreenSource screen{};
    screen.id = static_cast<std::int64_t>(source.id);
    screen.name = source.title;
    screen.display_id = source.display_id;
    screens.push_back(std::move(screen));
  }
  return true;
#else
  error = "screen capture requires a native artifact";
  return false;
#endif
}
static std::unique_ptr<NativeScreenCapture> open_screen_impl(
    const NativeVideoSource& source, std::int64_t screen_id, bool window,
    std::shared_ptr<CaptureGlibContext> context, rust::String& error) noexcept {
  auto* role = source.state()->signaling_thread;
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  if (source.state()->closed.load() || !source.state()->source) {
    error = "desktop source is closed";
    return nullptr;
  }
  auto options = webrtc::DesktopCaptureOptions::CreateDefault();
  auto state = std::make_unique<NativeScreenCapture::State>();
  state->role = role;
  state->options = options;
  state->context = std::move(context);
  std::unique_ptr<webrtc::DesktopCapturer> capturer;
#if defined(WEBRTC_USE_PIPEWIRE)
  if (webrtc::BaseCapturerPipeWire::IsSupported()) {
    capturer = std::make_unique<ObservablePipeWireCapturer>(
        options, window ? webrtc::CaptureType::kWindow
                        : webrtc::CaptureType::kScreen,
        state->status, state->closed);
  }
#endif
  if (!capturer) {
    capturer = window
        ? webrtc::DesktopCapturer::CreateWindowCapturer(options)
        : webrtc::DesktopCapturer::CreateScreenCapturer(options);
  }
  if (!capturer) { error = "desktop capture unavailable on this platform"; return nullptr; }
  webrtc::DesktopCapturer::SourceList available;
  if (!capturer->GetSourceList(&available) ||
      std::none_of(available.begin(), available.end(), [screen_id](const auto& item) {
        return static_cast<std::int64_t>(item.id) == screen_id;
      }) ||
      !capturer->SelectSource(static_cast<webrtc::DesktopCapturer::SourceId>(screen_id))) {
    error = "screen source is not available";
    return nullptr;
  }
  state->sink = std::make_unique<ScreenFrameSink>(
      source.state()->source, source.state()->closed, state->status, &state->options->clock());
  if (auto* delegated = capturer->GetDelegatedSourceListController()) {
    state->selection = std::make_unique<ScreenSelectionObserver>(state->status);
    delegated->Observe(state->selection.get());
  } else {
    state->status.store(1);
  }
  capturer->Start(state->sink.get());
  state->capturer = std::move(capturer);
  return std::make_unique<NativeScreenCapture>(std::move(state));
#else
  error = "screen capture requires a native artifact";
  return nullptr;
#endif
}
std::unique_ptr<NativeScreenCapture> open_screen(
    const NativeVideoSource& source, std::int64_t screen_id, bool window,
    rust::String& error) noexcept {
  auto* role = source.state()->signaling_thread;
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && defined(WEBRTC_USE_PIPEWIRE) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  if (webrtc::BaseCapturerPipeWire::IsSupported()) {
    if (!role) { error = "Wayland progress requires a retained SDK role"; return nullptr; }
    auto context = CaptureGlibContext::Create(role);
    return context->Call([&] { return open_screen_impl(source, screen_id, window, context, error); });
  }
#endif
  auto create = [&] { return open_screen_impl(source, screen_id, window, nullptr, error); };
  return role && !role->IsCurrent() ? role->BlockingCall(create) : create();
}
bool screen_capture_next_frame(const NativeScreenCapture& capture) noexcept {
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  auto context = capture.state()->context;
  if (context && !context->IsCurrent()) return context->Call([&] { return screen_capture_next_frame(capture); });
  CaptureGlibContext::Scope scope(context.get());
#endif
  auto* role = capture.state()->role;
  if (
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
      !context &&
#endif
      role && !role->IsCurrent())
    return role->BlockingCall([&] { return screen_capture_next_frame(capture); });
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  if (capture.state()->closed.load() || !capture.state()->capturer) return false;
  capture.state()->capturer->CaptureFrame();
  return true;
#else
  return false;
#endif
}
std::uint8_t screen_capture_status(const NativeScreenCapture& capture) noexcept {
  if (capture.state()->closed.load()) return 5;
  return capture.state()->status.load();
}
std::uint64_t screen_capture_failed_frames(const NativeScreenCapture& capture) noexcept {
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  auto context = capture.state()->context;
  if (context && !context->IsCurrent()) return context->Call([&] { return screen_capture_failed_frames(capture); });
  CaptureGlibContext::Scope scope(context.get());
#endif
  auto* role = capture.state()->role;
  if (
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
      !context &&
#endif
      role && !role->IsCurrent())
    return role->BlockingCall([&] { return screen_capture_failed_frames(capture); });
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  return capture.state()->sink ? capture.state()->sink->failed_frames()
                               : capture.state()->final_failed_frames;
#else
  return 0;
#endif
}
bool close_screen(const NativeScreenCapture& capture) noexcept {
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  auto context = capture.state()->context;
  if (context && !context->IsCurrent()) return context->Call([&] { return close_screen(capture); });
  CaptureGlibContext::Scope scope(context.get());
#endif
  auto* role = capture.state()->role;
  if (
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
      !context &&
#endif
      role && !role->IsCurrent())
    return role->BlockingCall([&] { return close_screen(capture); });
  if (capture.state()->closed.exchange(true)) return true;
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  capture.state()->capturer.reset();
  capture.state()->final_failed_frames = capture.state()->sink->failed_frames();
  capture.state()->sink.reset();
  capture.state()->selection.reset();
  capture.state()->options.reset();
  if (context) context->Stop();
  capture.state()->context.reset();
#endif
  return true;
}

bool camera_devices(rust::Vec<FfiCameraDevice>& devices,
                    rust::String& error) noexcept {
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  std::unique_ptr<webrtc::VideoCaptureModule::DeviceInfo> info(
      webrtc::VideoCaptureFactory::CreateDeviceInfo());
  if (!info) {
    error = "camera enumeration unavailable on this platform";
    return false;
  }
  for (std::uint32_t i = 0; i < info->NumberOfDevices(); ++i) {
    char name[webrtc::kVideoCaptureDeviceNameLength] = {};
    char id[webrtc::kVideoCaptureUniqueNameLength] = {};
    char product[webrtc::kVideoCaptureProductIdLength] = {};
    if (info->GetDeviceName(i, name, sizeof(name), id, sizeof(id), product, sizeof(product)) != 0) {
      devices.clear();
      error = "camera device lookup failed";
      return false;
    }
    FfiCameraDevice device{};
    device.name = name;
    device.id = id;
    device.product_id = product;
    devices.push_back(std::move(device));
  }
  return true;
#else
  error = "camera enumeration requires a supported native artifact";
  return false;
#endif
}

bool camera_formats(rust::Str device_id,
                    rust::Vec<FfiCameraFormat>& formats,
                    rust::String& error) noexcept {
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  const std::string id(device_id.data(), device_id.size());
  if (id.empty() || id.find('\0') != std::string::npos) {
    error = "invalid camera device id";
    return false;
  }
  std::unique_ptr<webrtc::VideoCaptureModule::DeviceInfo> info(
      webrtc::VideoCaptureFactory::CreateDeviceInfo());
  if (!info) { error = "camera formats unavailable on this platform"; return false; }
  const int count = info->NumberOfCapabilities(id.c_str());
  if (count < 0) { error = "camera device is unavailable"; return false; }
  for (int i = 0; i < count; ++i) {
    webrtc::VideoCaptureCapability cap{};
    if (info->GetCapability(id.c_str(), i, cap) != 0) {
      formats.clear();
      error = "camera capability lookup failed";
      return false;
    }
    if (cap.width <= 0 || cap.height <= 0 || cap.maxFPS <= 0) continue;
    FfiCameraFormat format{};
    format.width = static_cast<std::uint32_t>(cap.width);
    format.height = static_cast<std::uint32_t>(cap.height);
    format.max_fps = static_cast<std::uint32_t>(cap.maxFPS);
    format.pixel_format = static_cast<std::int32_t>(cap.videoType);
    formats.push_back(format);
  }
  return true;
#else
  error = "camera formats require a supported native artifact";
  return false;
#endif
}

std::unique_ptr<NativeCamera> open_camera(const NativeVideoSource& source,
                                           rust::Str device_id,
                                           std::uint32_t width,
                                           std::uint32_t height,
                                           std::uint32_t fps,
                                           rust::String& error) noexcept {
  auto* role = source.state()->signaling_thread;
  if (role && !role->IsCurrent()) {
    return role->BlockingCall([&] { return open_camera(source, device_id, width, height, fps, error); });
  }
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  if (source.state()->closed.load() || !source.state()->source ||
      device_id.empty() || width == 0 || height == 0 || fps == 0 ||
      width > 4096 || height > 4096 || fps > 120) {
    error = "invalid camera source or capture settings";
    return nullptr;
  }
  const std::string id(device_id.data(), device_id.size());
  if (id.find('\0') != std::string::npos) {
    error = "camera device id contains a NUL byte";
    return nullptr;
  }
  std::unique_ptr<webrtc::VideoCaptureModule::DeviceInfo> info(
      webrtc::VideoCaptureFactory::CreateDeviceInfo());
  if (!info) { error = "camera capture unavailable on this platform"; return nullptr; }
  webrtc::VideoCaptureCapability requested{};
  requested.width = static_cast<int>(width);
  requested.height = static_cast<int>(height);
  requested.maxFPS = static_cast<int>(fps);
  webrtc::VideoCaptureCapability chosen{};
  if (info->GetBestMatchedCapability(id.c_str(), requested, chosen) < 0) {
    error = "camera has no matching capture capability";
    return nullptr;
  }
  auto module = webrtc::VideoCaptureFactory::Create(id.c_str());
  if (!module) { error = "camera capture module unavailable"; return nullptr; }
  auto state = std::make_unique<NativeCamera::State>();
  state->role = role;
  state->last_frame_us.store(webrtc::TimeMicros());
  state->sink = std::make_unique<CameraFrameSink>(source.state()->source,
      source.state()->closed, state->last_frame_us, state->frame_seen);
  state->module = std::move(module);
  state->module->RegisterCaptureDataCallback(state->sink.get());
  auto camera = std::make_unique<NativeCamera>(std::move(state));
  if (camera->state()->module->StartCapture(chosen) != 0) {
    error = "camera start failed";
    return nullptr;
  }
  return camera;
#else
  error = "camera capture requires a supported native artifact";
  return nullptr;
#endif
}
std::uint8_t camera_capture_status(const NativeCamera& camera,
                                   std::uint64_t stale_after_ms) noexcept {
  const auto& state = camera.state();
  if (state->role && !state->role->IsCurrent())
    return state->role->BlockingCall([&] { return camera_capture_status(camera, stale_after_ms); });
  if (state->closed.load()) return 3;
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  if (!state->module) return 4;
  if (!state->module->CaptureStarted()) return 4;
  const auto last = state->last_frame_us.load();
  const auto elapsed = webrtc::TimeMicros() - last;
  // Saturate instead of overflowing when an application supplies a very
  // large timeout. A stale frame means delivery stopped, not a diagnosed
  // hardware or permission cause.
  const auto limit = stale_after_ms > static_cast<std::uint64_t>(INT64_MAX / 1000)
                         ? INT64_MAX
                         : static_cast<std::int64_t>(stale_after_ms * 1000);
  if (elapsed >= limit) return 2;
  return state->frame_seen.load() ? 1 : 0;
#else
  (void)stale_after_ms;
  return 4;
#endif
}

bool close_camera(const NativeCamera& camera) noexcept {
  auto* role = camera.state()->role;
  if (role && !role->IsCurrent())
    return role->BlockingCall([&] { return close_camera(camera); });
  if (camera.state()->closed.exchange(true)) return true;
  bool stopped = true;
#if defined(PULSEBEAM_WEBRTC_NATIVE_AUDIO) && !defined(WEBRTC_ANDROID) && !defined(WEBRTC_IOS)
  if (camera.state()->module) {
    stopped = camera.state()->module->StopCapture() == 0;
    camera.state()->module->DeRegisterCaptureDataCallback();
    camera.state()->sink.reset();
    camera.state()->module = nullptr;
  }
#endif
  return stopped;
}

std::unique_ptr<NativeVideoSource> create_video_source(
    const NativePeerConnectionFactory& factory) noexcept {
  auto state = std::make_unique<NativeVideoSource::State>();
  state->signaling_thread = factory.signaling_thread();
  state->worker_thread = factory.worker_thread();
  if (!state->signaling_thread) {
    return nullptr;
  }
  state->signaling_thread->BlockingCall(
      [&state] {
        state->source = webrtc::make_ref_counted<PushVideoSource>();
        state->source->SetState(webrtc::MediaSourceInterface::kLive);
      });
  return std::make_unique<NativeVideoSource>(std::move(state));
}

bool close_video_source(const NativeVideoSource& source) noexcept {
  auto& state = *source.state();
  if (state.closed.exchange(true)) {
    return true;
  }
  if (!state.source || !state.signaling_thread) {
    return false;
  }
  state.signaling_thread->BlockingCall(
      [&state] { state.source->SetState(webrtc::MediaSourceInterface::kEnded); });
  return true;
}

std::uint8_t video_source_state(const NativeVideoSource& source) noexcept {
  return source.state()->signaling_thread->BlockingCall([&] {
    return static_cast<std::uint8_t>(source.state()->source->state());
  });
}

bool video_source_push_encoded_trigger(
    const NativeVideoSource& source, std::uint32_t width,
    std::uint32_t height, std::int64_t timestamp_us,
    std::int64_t token) noexcept {
  if (source.state()->closed.load() || width == 0 || height == 0 ||
      width > 4096 || height > 4096 || token <= 0 || timestamp_us < 0) return false;
  auto buffer = webrtc::I420Buffer::Create(static_cast<int>(width),
                                           static_cast<int>(height));
  buffer->InitializeData();
  auto frame = webrtc::VideoFrame::Builder()
                   .set_video_frame_buffer(std::move(buffer))
                   .set_timestamp_us(timestamp_us)
                   .set_presentation_timestamp(webrtc::Timestamp::Micros(token))
                   .build();
  source.state()->signaling_thread->BlockingCall(
      [&] { source.state()->source->Push(frame); });
  return true;
}

std::size_t video_source_i420_allocation_size(std::uint32_t width,
                                             std::uint32_t height) noexcept {
  static_assert(std::numeric_limits<int>::max() == INT32_MAX);
  if (width == 0 || height == 0 || width > INT32_MAX || height > INT32_MAX) return 0;
  // I420Buffer::I420DataSize narrows this exact packed allocation to int.
  // Widen first. For int32 dimensions the products and sum fit uint64_t.
  const std::uint64_t w = width, h = height;
  const auto size = w * h + 2 * ((w + 1) / 2) * ((h + 1) / 2);
  if (size > INT32_MAX) return 0;
  // This bound also proves width+1 and height+1 in the SDK constructors
  // cannot overflow int, including their odd-dimension chroma rounding.
  return static_cast<std::size_t>(size);
}

bool video_source_push_frame(const NativeVideoSource& source,
                             rust::Slice<const std::uint8_t> data,
                             std::uint32_t width, std::uint32_t height,
                             std::int64_t timestamp_us,
                             std::uint32_t rtp_timestamp,
                             std::uint16_t rotation) noexcept {
  const auto allocation_size = video_source_i420_allocation_size(width, height);
  if (source.state()->closed.load() || allocation_size == 0 ||
      timestamp_us == INT64_MIN || timestamp_us == INT64_MAX ||
      data.size() != allocation_size ||
      (rotation != 0 && rotation != 90 && rotation != 180 && rotation != 270)) {
    return false;
  }
  const std::size_t chroma_width = (static_cast<std::size_t>(width) + 1) / 2;
  const std::size_t chroma_height = (static_cast<std::size_t>(height) + 1) / 2;
  const std::size_t y_size = static_cast<std::size_t>(width) * height;
  const std::size_t chroma_size = chroma_width * chroma_height;
  auto buffer = webrtc::I420Buffer::Create(static_cast<int>(width),
                                           static_cast<int>(height));
  std::memcpy(buffer->MutableDataY(), data.data(), y_size);
  std::memcpy(buffer->MutableDataU(), data.data() + y_size, chroma_size);
  std::memcpy(buffer->MutableDataV(), data.data() + y_size + chroma_size,
              chroma_size);
  source.state()->source->Push(
      webrtc::VideoFrame::Builder()
          .set_video_frame_buffer(std::move(buffer))
          .set_timestamp_us(timestamp_us)
          .set_rtp_timestamp(rtp_timestamp)
          .set_rotation(static_cast<webrtc::VideoRotation>(rotation))
          .build());
  return true;
}

bool video_source_push_native_frame(const NativeVideoSource& source, const NativeRawVideoFrame& frame) noexcept {
  if (source.state()->closed.load() || frame.value().width() <= 0 || frame.value().height() <= 0 ||
      frame.value().timestamp_us() == INT64_MIN || frame.value().timestamp_us() == INT64_MAX ||
      video_source_i420_allocation_size(frame.value().width(), frame.value().height()) == 0) return false;
  source.state()->source->Push(frame.value());
  return true;
}

std::unique_ptr<NativeVideoTrack> create_video_track(
    const NativePeerConnectionFactory& factory,
    const NativeVideoSource& source, rust::Str id) noexcept {
  if (source.state()->closed.load()) {
    return nullptr;
  }
  auto track = factory.factory()->CreateVideoTrack(
      source.state()->source, std::string_view(id.data(), id.size()));
  if (!track) {
    return nullptr;
  }
  auto state = std::make_unique<NativeVideoTrack::State>();
  state->track = std::move(track);
  return std::make_unique<NativeVideoTrack>(std::move(state));
}

bool rtp_receiver_track_id(const NativeRtpReceiver& receiver, rust::Vec<std::uint8_t>& id) noexcept {
  auto track = receiver.state()->receiver->track();
  if (!track) return false;
  for (unsigned char c : track->id()) id.push_back(c);
  return true;
}

bool rtp_sender_set_track_enabled(const NativeRtpSender& sender, bool& enabled) noexcept {
  auto track = sender.state()->sender->track();
  if (!track) return false;
  // SetEnabled reports a change, not the resulting state.
  track->set_enabled(enabled);
  enabled = track->enabled();
  return true;
}
rust::String video_track_id(const NativeVideoTrack& track) noexcept {
  return track.state()->track->id();
}
bool video_track_enabled(const NativeVideoTrack& track) noexcept {
  return track.state()->track->enabled();
}
bool video_track_set_enabled(const NativeVideoTrack& track,
                             bool enabled) noexcept {
  return track.state()->track->set_enabled(enabled);
}
std::uint8_t video_track_state(const NativeVideoTrack& track) noexcept {
  return static_cast<std::uint8_t>(track.state()->track->state());
}

rust::String video_track_kind(const NativeVideoTrack& track) noexcept {
  return track.state()->track->kind();
}
std::uint8_t video_track_content_hint(const NativeVideoTrack& track) noexcept {
  return static_cast<std::uint8_t>(track.state()->track->content_hint());
}
void video_track_set_content_hint(const NativeVideoTrack& track, std::uint8_t hint) noexcept {
  // Closed SDK enum; only the four typed Rust variants cross this bridge.
  track.state()->track->set_content_hint(static_cast<webrtc::VideoTrackInterface::ContentHint>(hint));
}

namespace {
// Binding outcomes, not invented SDK errors: 0 invoked, 1 closed, 2 unsafe
// alignment, 3 invalid target. The complete scope runs on the existing worker.
std::uint8_t ApplySinkWants(NativeVideoSink::State& state,
                            const webrtc::VideoSinkWants& wants) {
  if (state.closed.load()) return 1;
  auto apply = [&] {
    if (state.track) state.track->AddOrUpdateSink(state.sink.get(), wants);
    else state.source->AddOrUpdateSink(state.sink.get(), wants);
  };
  if (state.producer) {
    return state.producer->broadcaster().AdmitAndApply(state.sink.get(), wants, apply) ? 0 : 2;
  }
  // Closed remote construction has only app raw sinks; both this preflight and
  // application run on the same worker as every other raw mutation/replay.
  if (!state.remote_broadcaster) return 3;
  if (!RemoteBroadcasterObservation::Admits(*state.remote_broadcaster, state.sink.get(), wants)) return 2;
  apply();
  return 0;
}
std::unique_ptr<NativeVideoSink> AttachVideoSink(
    const NativeVideoSourceView& view,
    webrtc::scoped_refptr<webrtc::VideoTrackInterface> track,
    const FfiVideoSinkWants& input, std::uint8_t& status,
    std::optional<rust::Box<RustDecodedVideoObserver>> observer = std::nullopt) {
  auto state = std::make_unique<NativeVideoSink::State>();
  state->source = view.state()->source;
  state->producer = view.state()->producer;
  state->remote_broadcaster = view.state()->remote_broadcaster;
  state->worker = view.state()->worker;
  state->track = std::move(track);
  if (state->track && state->track->GetSource() != state->source.get()) {
    status = 3;
    return nullptr;
  }
  state->sink = std::make_unique<FrameSink>(std::move(observer));
  const auto wants = ToVideoSinkWants(input);
  status = state->worker->BlockingCall([&] { return ApplySinkWants(*state, wants); });
  if (status != 0) return nullptr;
  return std::make_unique<NativeVideoSink>(std::move(state));
}
}  // namespace
FfiVideoSinkWants video_sink_default_wants() noexcept {
  return FromVideoSinkWants(webrtc::VideoSinkWants{});
}
std::unique_ptr<NativeVideoSink> video_track_attach_sink(
    const NativeVideoTrack& track, const NativeVideoSourceView& source,
    const FfiVideoSinkWants& wants, std::uint8_t& status) noexcept {
  return AttachVideoSink(source, track.state()->track, wants, status);
}
std::unique_ptr<NativeVideoSink> video_track_attach_observed_sink(
    const NativeVideoTrack& track, const NativeVideoSourceView& source,
    const FfiVideoSinkWants& wants, rust::Box<RustDecodedVideoObserver> observer,
    std::uint8_t& status) noexcept {
  return AttachVideoSink(source, track.state()->track, wants, status,
                         std::make_optional(std::move(observer)));
}
std::unique_ptr<NativeVideoSink> video_source_attach_sink(
    const NativeVideoSourceView& source, const FfiVideoSinkWants& wants,
    std::uint8_t& status) noexcept {
  return AttachVideoSink(source, nullptr, wants, status);
}
std::uint8_t video_sink_update_wants(const NativeVideoSink& sink,
                                     const FfiVideoSinkWants& input) noexcept {
  const auto wants = ToVideoSinkWants(input);
  return sink.state()->worker->BlockingCall([&] { return ApplySinkWants(*sink.state(), wants); });
}
FfiVideoSinkWants video_sink_wants(const NativeVideoSink& sink) noexcept {
  auto& state = *sink.state();
  return state.worker->BlockingCall([&]() -> FfiVideoSinkWants {
    if (state.closed.load()) return {};
    auto wants = state.producer
        ? state.producer->broadcaster().WantsForSink(state.sink.get())
        : RemoteBroadcasterObservation::WantsForSink(*state.remote_broadcaster, state.sink.get());
    return wants ? FromVideoSinkWants(*wants) : FfiVideoSinkWants{};
  });
}

std::unique_ptr<NativeRawVideoFrame> video_sink_take_native_frame(const NativeVideoSink& sink) noexcept {
  return sink.state()->sink ? sink.state()->sink->TakeNative() : nullptr;
}

std::unique_ptr<NativeVideoFrame> video_sink_take_frame(
    const NativeVideoSink& sink) noexcept {
  return sink.state()->sink ? sink.state()->sink->Take() : nullptr;
}

std::uint64_t video_sink_dropped_frames(const NativeVideoSink& sink) noexcept {
  return sink.state()->sink ? sink.state()->sink->DroppedFrames() : 0;
}

FfiVideoSinkEvent video_sink_take_event(const NativeVideoSink& sink) noexcept {
  return sink.state()->sink ? sink.state()->sink->TakeEvent() : FfiVideoSinkEvent{};
}

std::uint64_t video_sink_dropped_events(const NativeVideoSink& sink) noexcept {
  return sink.state()->sink ? sink.state()->sink->DroppedEvents() : 0;
}

bool close_video_sink(const NativeVideoSink& sink) noexcept {
  auto& state = *sink.state();
  if (state.closed.exchange(true)) {
    return true;
  }
  if (!state.source || !state.sink) return false;
  state.sink->Deactivate();
  state.worker->BlockingCall([&] {
    if (state.track) state.track->RemoveSink(state.sink.get());
    else state.source->RemoveSink(state.sink.get());
  });
  state.sink->RetireObserver();
  return true;
}

NativeTransceiverList::NativeTransceiverList(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeTransceiverList::~NativeTransceiverList() = default;
const std::unique_ptr<NativeTransceiverList::State>&
NativeTransceiverList::state() const noexcept { return state_; }

std::unique_ptr<NativeTransceiverList> peer_transceivers(
    const NativePeerConnection& peer) noexcept {
  auto state = std::make_unique<NativeTransceiverList::State>();
  state->transceivers = peer.peer()->GetTransceivers();
  return std::make_unique<NativeTransceiverList>(std::move(state));
}

bool rtp_sender_sends_dependency_descriptor(const NativeRtpSender& sender) noexcept {
  const auto& owner = sender.state()->owner;
  for (const auto& extension : owner->GetNegotiatedHeaderExtensions()) {
    if (extension.uri == webrtc::RtpExtension::kDependencyDescriptorUri &&
        (extension.direction == webrtc::RtpTransceiverDirection::kSendRecv ||
         extension.direction == webrtc::RtpTransceiverDirection::kSendOnly)) {
      return true;
    }
  }
  return false;
}

std::size_t transceiver_list_len(const NativeTransceiverList& list) noexcept {
  return list.state()->transceivers.size();
}

std::unique_ptr<NativeRtpTransceiver> transceiver_list_at(
    const NativeTransceiverList& list, std::size_t index) noexcept {
  if (index >= list.state()->transceivers.size()) {
    return nullptr;
  }
  return wrap_rtp_transceiver(list.state()->transceivers[index]);
}

std::unique_ptr<NativeRtpTransceiver> wrap_rtp_transceiver(
    webrtc::scoped_refptr<webrtc::RtpTransceiverInterface> transceiver) noexcept {
  if (!transceiver) {
    return nullptr;
  }
  auto state = std::make_unique<NativeRtpTransceiver::State>();
  state->transceiver = std::move(transceiver);
  return std::make_unique<NativeRtpTransceiver>(std::move(state));
}

bool rtp_receiver_request_keyframe(
    const NativePeerConnection& peer, const NativeRtpReceiver& receiver) noexcept {
  if (!peer.worker_thread()) return false;
  const auto receivers = peer.peer()->GetReceivers();
  if (std::find(receivers.begin(), receivers.end(), receiver.state()->receiver) ==
      receivers.end()) return false;
  auto track = VideoTrack(receiver.state()->receiver->track());
  if (!track || track->state() != webrtc::MediaStreamTrackInterface::kLive ||
      !track->GetSource() || !track->GetSource()->remote()) return false;
  peer.worker_thread()->BlockingCall([&] { track->GetSource()->GenerateKeyFrame(); });
  return true;
}

static std::unique_ptr<NativeEncodedVideoSink> AttachEncodedVideoSink(
    const NativePeerConnection& peer, const NativeRtpReceiver& receiver,
    bool ordered, std::optional<rust::Box<RustEncodedVideoObserver>> observer) noexcept {
  if (!peer.worker_thread()) return nullptr;
  // Receiver handles may outlive their original peer or come from another peer.
  const auto receivers = peer.peer()->GetReceivers();
  if (std::find(receivers.begin(), receivers.end(), receiver.state()->receiver) ==
      receivers.end()) return nullptr;
  if (!peer.reserve_encoded_receiver(receiver.state()->receiver->id())) return nullptr;
  auto track = VideoTrack(receiver.state()->receiver->track());
  if (!track || !track->GetSource() || !track->GetSource()->remote()) return nullptr;
  auto state = std::make_unique<NativeEncodedVideoSink::State>();
  state->collector = webrtc::make_ref_counted<EncodedFrameCollector>(
      peer.readiness(), ordered, std::move(observer));
  if (ordered) {
    state->selection = peer.observe_encoded_frames(
        [collector = state->collector](const webrtc::EncodedImage& frame,
                                        std::uint32_t ssrc) {
          collector->OnSelected(frame, ssrc);
        });
    if (!state->selection) return nullptr;
  }
  peer.worker_thread()->BlockingCall([&] {
    peer.frame_transformer_hosts().Receiver(peer, receiver.state()->receiver)->SetCollector(state->collector);
    if (ordered) track->GetSource()->GenerateKeyFrame();
  });
  return std::make_unique<NativeEncodedVideoSink>(std::move(state));
}

std::unique_ptr<NativeEncodedVideoSink> rtp_receiver_attach_encoded_video_sink(
    const NativePeerConnection& peer, const NativeRtpReceiver& receiver,
    bool ordered) noexcept {
  return AttachEncodedVideoSink(peer, receiver, ordered, std::nullopt);
}
std::unique_ptr<NativeEncodedVideoSink> rtp_receiver_attach_observed_encoded_video_sink(
    const NativePeerConnection& peer, const NativeRtpReceiver& receiver,
    rust::Box<RustEncodedVideoObserver> observer) noexcept {
  return AttachEncodedVideoSink(peer, receiver, true, std::move(observer));
}

FfiEncodedVideoFrame encoded_video_sink_take_frame(
    const NativeEncodedVideoSink& sink) noexcept {
  return sink.state()->collector->Take();
}
std::uint64_t encoded_video_sink_dropped_frames(
    const NativeEncodedVideoSink& sink) noexcept {
  return sink.state()->collector->DroppedFrames();
}
bool close_encoded_video_sink(const NativeEncodedVideoSink& sink) noexcept {
  auto& state = *sink.state();
  if (state.closed.exchange(true)) return true;
  state.selection.reset();
  state.collector->Deactivate();
  return true;
}

std::unique_ptr<NativeRtpReceiver> wrap_rtp_receiver(
    webrtc::scoped_refptr<webrtc::RtpReceiverInterface> receiver) noexcept {
  if (!receiver) {
    return nullptr;
  }
  auto state = std::make_unique<NativeRtpReceiver::State>();
  state->receiver = std::move(receiver);
  return std::make_unique<NativeRtpReceiver>(std::move(state));
}

namespace { bool VideoParameterConsumptionSafe(const std::vector<webrtc::RtpEncodingParameters>&); }
bool transceiver_init_consumption_safe(const NativeRtpTransceiverInit& init, bool video) noexcept {
  const auto direction = static_cast<int>(init.value().direction);
  return direction >= 0 && direction <= 4 &&
         (!video || VideoParameterConsumptionSafe(init.value().send_encodings));
}
std::unique_ptr<NativeRtpTransceiver> peer_add_transceiver_value(
    const NativePeerConnection& peer, std::int32_t kind, const NativeRtpTransceiverInit& init,
    bool& valid, std::unique_ptr<NativeRtcError>& error) noexcept {
  valid = transceiver_init_consumption_safe(init, kind == static_cast<int>(webrtc::MediaType::VIDEO));
  if (!valid) return nullptr;
  auto result = peer.peer()->AddTransceiver(static_cast<webrtc::MediaType>(kind), init.value());
  if (!result.ok()) { error = std::make_unique<NativeRtcError>(result.MoveError()); return nullptr; }
  return wrap_rtp_transceiver(result.MoveValue());
}
std::unique_ptr<NativeRtpTransceiver> peer_add_video_transceiver_value(
    const NativePeerConnection& peer, const NativeVideoTrack& track, const NativeRtpTransceiverInit& init,
    bool& valid, std::unique_ptr<NativeRtcError>& error) noexcept {
  valid = transceiver_init_consumption_safe(init, true);
  if (!valid) return nullptr;
  auto result = peer.peer()->AddTransceiver(track.state()->track, init.value());
  if (!result.ok()) { error = std::make_unique<NativeRtcError>(result.MoveError()); return nullptr; }
  return wrap_rtp_transceiver(result.MoveValue());
}
std::unique_ptr<NativeRtpTransceiver> peer_add_video_transceiver(
    const NativePeerConnection& peer, const NativeVideoTrack& track,
    std::uint8_t direction, rust::Slice<const rust::String> rids,
    std::uint8_t& error_type, rust::String& error) noexcept {
  const auto parsed = Direction(direction);
  if (!parsed) {
    error_type = static_cast<std::uint8_t>(webrtc::RTCErrorType::INVALID_PARAMETER);
    error = "invalid RTP transceiver direction";
    return nullptr;
  }
  webrtc::RtpTransceiverInit init;
  init.direction = *parsed;
  for (const auto& rid : rids) {
    webrtc::RtpEncodingParameters encoding;
    encoding.rid = std::string(rid);
    init.send_encodings.push_back(std::move(encoding));
  }
  auto result = peer.peer()->AddTransceiver(track.state()->track, init);
  if (!result.ok()) {
    SetError(result.error(), error_type, error);
    return nullptr;
  }
  return wrap_rtp_transceiver(result.MoveValue());
}

bool peer_remove_track(const NativePeerConnection& peer,
                       const NativeRtpSender& sender,
                       std::uint8_t& error_type, rust::String& error) noexcept {
  auto result = peer.peer()->RemoveTrackOrError(sender.state()->sender);
  if (!result.ok()) {
    SetError(result, error_type, error);
    return false;
  }
  return true;
}

std::unique_ptr<NativeRtpSender> rtp_transceiver_sender(
    const NativeRtpTransceiver& transceiver) noexcept {
  auto state = std::make_unique<NativeRtpSender::State>();
  state->sender = transceiver.state()->transceiver->sender();
  state->owner = transceiver.state()->transceiver;
  return std::make_unique<NativeRtpSender>(std::move(state));
}

std::unique_ptr<NativeRtpReceiver> rtp_transceiver_receiver(
    const NativeRtpTransceiver& transceiver) noexcept {
  return wrap_rtp_receiver(transceiver.state()->transceiver->receiver());
}

std::uint8_t rtp_transceiver_direction(
    const NativeRtpTransceiver& transceiver) noexcept {
  return static_cast<std::uint8_t>(
      transceiver.state()->transceiver->direction());
}

std::int8_t rtp_transceiver_current_direction(
    const NativeRtpTransceiver& transceiver) noexcept {
  const auto direction = transceiver.state()->transceiver->current_direction();
  return direction ? static_cast<std::int8_t>(*direction) : -1;
}

std::int32_t rtp_transceiver_direction_value(
    const NativeRtpTransceiver& transceiver) noexcept {
  return static_cast<std::int32_t>(transceiver.state()->transceiver->direction());
}

bool rtp_transceiver_current_direction_value(
    const NativeRtpTransceiver& transceiver, std::int32_t& direction) noexcept {
  const auto value = transceiver.state()->transceiver->current_direction();
  if (!value) return false;
  direction = static_cast<std::int32_t>(*value);
  return true;
}

std::unique_ptr<NativeRtcError> rtp_transceiver_set_direction_value(
    const NativeRtpTransceiver& transceiver, std::int32_t direction,
    bool& safe) noexcept {
  // SetDirectionWithError accepts unknowns on an active transceiver, but
  // deferred CreateOffer direction-based codec selection CHECKs. Guard only
  // that consumer; do not narrow standalone or header capability metadata.
  safe = direction >= static_cast<std::int32_t>(webrtc::RtpTransceiverDirection::kSendRecv) &&
         direction <= static_cast<std::int32_t>(webrtc::RtpTransceiverDirection::kStopped);
  if (!safe) return nullptr;
  return std::make_unique<NativeRtcError>(
      transceiver.state()->transceiver->SetDirectionWithError(
          static_cast<webrtc::RtpTransceiverDirection>(direction)));
}
std::unique_ptr<NativeRtcError> rtp_transceiver_stop_standard(
    const NativeRtpTransceiver& transceiver) noexcept {
  return std::make_unique<NativeRtcError>(
      transceiver.state()->transceiver->StopStandard());
}

std::int32_t rtp_transceiver_media_type(const NativeRtpTransceiver& transceiver) noexcept {
  return static_cast<std::int32_t>(transceiver.state()->transceiver->media_type());
}
bool rtp_transceiver_stopping(const NativeRtpTransceiver& transceiver) noexcept {
  return transceiver.state()->transceiver->stopping();
}
bool rtp_transceiver_receptive(const NativeRtpTransceiver& transceiver) noexcept {
  return transceiver.state()->transceiver->receptive();
}
bool rtp_transceiver_fired_direction(
    const NativeRtpTransceiver& transceiver, std::int32_t& direction) noexcept {
  const auto value = transceiver.state()->transceiver->fired_direction();
  if (!value) return false;
  direction = static_cast<std::int32_t>(*value);
  return true;
}
std::unique_ptr<NativeRtcError> rtp_transceiver_set_codec_preferences_value(
    const NativeRtpTransceiver& transceiver,
    rust::Slice<const FfiRtpCodecRef> values) noexcept {
  // The SDK takes a mutable span and retains its own preferences.
  std::vector<webrtc::RtpCodecCapability> requested;
  requested.reserve(values.size());
  for (const auto& value : values) requested.push_back(value.codec.value());
  auto result = transceiver.state()->transceiver->SetCodecPreferences(requested);
  return std::make_unique<NativeRtcError>(std::move(result));
}
rust::Vec<FfiRtpHeaderExtension> rtp_transceiver_header_extensions(
    const NativeRtpTransceiver& transceiver, bool negotiated) noexcept {
  const auto extensions = negotiated
      ? transceiver.state()->transceiver->GetNegotiatedHeaderExtensions()
      : transceiver.state()->transceiver->GetHeaderExtensionsToNegotiate();
  rust::Vec<FfiRtpHeaderExtension> result;
  for (const auto& extension : extensions) {
    result.push_back(FfiRtpHeaderExtension{
        extension.uri,
        extension.preferred_id ? static_cast<int>(*extension.preferred_id) : -1,
        extension.preferred_encrypt, static_cast<std::uint8_t>(extension.direction)});
  }
  return result;
}

bool rtp_transceiver_set_header_extensions(
    const NativeRtpTransceiver& transceiver,
    rust::Slice<const FfiRtpHeaderExtension> extensions,
    std::uint8_t& error_type, rust::String& error) noexcept {
  std::vector<webrtc::RtpHeaderExtensionCapability> requested;
  for (const auto& extension : extensions) {
    if (extension.direction > static_cast<std::uint8_t>(webrtc::RtpTransceiverDirection::kStopped)) {
      error_type = static_cast<std::uint8_t>(webrtc::RTCErrorType::INVALID_PARAMETER);
      error = "invalid RTP header extension direction";
      return false;
    }
    webrtc::RtpHeaderExtensionCapability value;
    value.uri = std::string(extension.uri);
    value.direction = static_cast<webrtc::RtpTransceiverDirection>(extension.direction);
    requested.push_back(std::move(value));
  }
  const auto result = transceiver.state()->transceiver->SetHeaderExtensionsToNegotiate(requested);
  if (!result.ok()) {
    SetError(result, error_type, error);
    return false;
  }
  return true;
}

bool rtp_transceiver_stopped(
    const NativeRtpTransceiver& transceiver) noexcept {
  return transceiver.state()->transceiver->stopped();
}

bool peer_rtp_transceiver_applied_local_cname(
    const NativePeerConnection& peer, const NativeRtpTransceiver& transceiver,
    rust::Vec<std::uint8_t>& cname) noexcept {
  if (!peer.peer() || !peer.signaling_thread()) return false;
  return peer.signaling_thread()->BlockingCall([&] {
    if (peer.peer()->signaling_state() == webrtc::PeerConnectionInterface::kClosed ||
        transceiver.state()->transceiver->stopped()) return false;
    const auto mid = transceiver.state()->transceiver->mid();
    const auto* local = peer.peer()->current_local_description();
    if (!mid || !local || !local->description()) return false;
    const auto* content = local->description()->GetContentByName(*mid);
    if (!content || !content->media_description()) return false;
    const auto sender_id = transceiver.state()->transceiver->sender()->id();
    for (const auto& stream : content->media_description()->streams()) {
      if (stream.id != sender_id || stream.cname.empty()) continue;
      // RID streams retain CNAME here even when SDP serializes no SSRC lines.
      cname.reserve(stream.cname.size());
      for (unsigned char byte : stream.cname) cname.push_back(byte);
      return true;
    }
    return false;
  });
}

bool rtp_transceiver_mid(const NativeRtpTransceiver& transceiver,
                         rust::String& mid) noexcept {
  const auto value = transceiver.state()->transceiver->mid();
  if (!value) {
    return false;
  }
  mid = *value;
  return true;
}

bool rtp_transceiver_stop(const NativeRtpTransceiver& transceiver,
                          std::uint8_t& error_type,
                          rust::String& error) noexcept {
  auto result = transceiver.state()->transceiver->StopStandard();
  if (!result.ok()) {
    SetError(result, error_type, error);
    return false;
  }
  return true;
}

bool rtp_transceiver_set_direction(const NativeRtpTransceiver& transceiver,
                                   std::uint8_t direction,
                                   std::uint8_t& error_type,
                                   rust::String& error) noexcept {
  const auto parsed = Direction(direction);
  if (!parsed) {
    error_type = static_cast<std::uint8_t>(webrtc::RTCErrorType::INVALID_PARAMETER);
    error = "invalid RTP transceiver direction";
    return false;
  }
  auto result = transceiver.state()->transceiver->SetDirectionWithError(*parsed);
  if (!result.ok()) {
    SetError(result, error_type, error);
    return false;
  }
  return true;
}

std::size_t rtp_sender_identity(const NativeRtpSender& sender) noexcept {
  return reinterpret_cast<std::uintptr_t>(sender.state()->sender.get());
}
std::unique_ptr<NativeRtpSender> rtp_sender_copy(const NativeRtpSender& sender) noexcept {
  auto state = std::make_unique<NativeRtpSender::State>();
  state->sender = sender.state()->sender;
  state->owner = sender.state()->owner;
  return std::make_unique<NativeRtpSender>(std::move(state));
}
bool rtp_sender_same_resource(const NativeRtpSender& first, const NativeRtpSender& second) noexcept {
  return first.sender().get() == second.sender().get();
}
bool rtp_receiver_same_resource(const NativeRtpReceiver& first, const NativeRtpReceiver& second) noexcept {
  return first.receiver().get() == second.receiver().get();
}
bool rtp_transceiver_same_resource(const NativeRtpTransceiver& first, const NativeRtpTransceiver& second) noexcept {
  return first.state()->transceiver.get() == second.state()->transceiver.get();
}
bool media_type_to_string(std::int32_t kind, rust::String& name) noexcept {
  // UNSUPPORTED/ANY are real enum alternatives but the pinned converter's
  // default branch asserts. Guard at the actual converter consumption.
  if (kind < 0 || kind > 2) return false;
  const auto value = webrtc::MediaTypeToString(static_cast<webrtc::MediaType>(kind));
  name = rust::String(value.data(), value.size());
  return true;
}
std::unique_ptr<NativeRtpEncodingList> rtp_sender_initial_encodings(const NativeRtpSender& sender) noexcept {
  // The sender proxy executes this getter on signaling and returns SDK value
  // copies. Subsequent list/value ownership has no engine origin affinity.
  return std::make_unique<NativeRtpEncodingList>(sender.state()->sender->init_send_encodings());
}
namespace {
bool VideoParameterConsumptionSafe(const std::vector<webrtc::RtpEncodingParameters>& encodings) {
  for (const auto& encoding : encodings) {
    if (encoding.max_framerate &&
        (!std::isfinite(*encoding.max_framerate) || *encoding.max_framerate < 0 ||
         *encoding.max_framerate >= static_cast<double>(INT_MAX) + 1.0)) return false;
    if (encoding.scale_resolution_down_by && !std::isfinite(*encoding.scale_resolution_down_by)) return false;
    if (encoding.scale_resolution_down_to) {
      const auto resolution = *encoding.scale_resolution_down_to;
      const auto pixels = static_cast<std::int64_t>(resolution.width) * resolution.height;
      if (resolution.width <= 0 || resolution.height <= 0 || pixels > INT_MAX) return false;
    }
  }
  return true;
}
}  // namespace

bool rtp_sender_set_parameters(const NativeRtpSender& sender,
                               const NativeRtpParameters& parameters,
                               std::uint8_t& error_type,
                               rust::String& error) noexcept {
  if (sender.sender()->media_type() == webrtc::MediaType::VIDEO &&
      !VideoParameterConsumptionSafe(parameters.value().encodings)) {
    error_type = static_cast<std::uint8_t>(webrtc::RTCErrorType::INVALID_PARAMETER);
    error = "unsafe native sender parameter arithmetic";
    return false;
  }
  const auto result = sender.sender()->SetParameters(parameters.value());
  if (!result.ok()) SetError(result, error_type, error);
  return result.ok();
}
std::unique_ptr<NativeRtpParameters> rtp_sender_parameters_value(const NativeRtpSender& sender) noexcept {
  // NativeRtpSender holds the stock signaling-thread proxy; the blocking
  // getter returns the entire SDK value and starts its actual transaction.
  // Do not consult/update the legacy overlay cache or call GetParameters twice.
  return std::make_unique<NativeRtpParameters>(sender.state()->sender->GetParameters());
}
std::uint32_t rtp_sender_ssrc(const NativeRtpSender& sender) noexcept {
  return sender.state()->sender->ssrc();
}
std::int32_t rtp_sender_media_type(const NativeRtpSender& sender) noexcept {
  return static_cast<std::int32_t>(sender.state()->sender->media_type());
}
rust::String rtp_sender_id(const NativeRtpSender& sender) noexcept {
  return sender.state()->sender->id();
}

std::unique_ptr<NativeRtcError> rtp_sender_generate_keyframe(
    const NativeRtpSender& sender, const NativePeerConnection& peer,
    rust::Slice<const FfiRtpByteString> rids) noexcept {
  if (!peer.peer() || !peer.signaling_thread()) return nullptr;
  std::vector<std::string> names;
  names.reserve(rids.size());
  for (const auto& rid : rids)
    names.emplace_back(reinterpret_cast<const char*>(rid.bytes.data()), rid.bytes.size());
  // The retained native proxy marshals to signaling; explicit ownership of the
  // peer/factory graph keeps that role alive for the complete native call.
  return std::make_unique<NativeRtcError>(sender.sender()->GenerateKeyFrame(names));
}
bool rtp_sender_request_keyframe(const NativeRtpSender& sender,
                                 const NativePeerConnection& peer,
                                 rust::Slice<const rust::String> rids,
                                 std::uint8_t& error_type,
                                 rust::String& error) noexcept {
  if (!peer.peer() || !peer.signaling_thread()) {
    error_type = static_cast<std::uint8_t>(webrtc::RTCErrorType::INVALID_STATE);
    error = "peer is unavailable";
    return false;
  }
  std::vector<std::string> names;
  names.reserve(rids.size());
  for (const auto& rid : rids) {
    names.emplace_back(std::string(rid));
  }
  const auto result = peer.signaling_thread()->BlockingCall([&] {
    return sender.state()->sender->GenerateKeyFrame(names);
  });
  if (!result.ok()) {
    SetError(result, error_type, error);
    return false;
  }
  return true;
}

std::unique_ptr<NativeVideoTrack> rtp_sender_track(
    const NativeRtpSender& sender) noexcept {
  auto track = VideoTrack(sender.state()->sender->track());
  if (!track) {
    return nullptr;
  }
  auto state = std::make_unique<NativeVideoTrack::State>();
  state->track = std::move(track);
  return std::make_unique<NativeVideoTrack>(std::move(state));
}

bool rtp_sender_set_video_track(const NativeRtpSender& sender,
                                const NativeVideoTrack& track) noexcept {
  return sender.state()->sender->SetTrack(track.state()->track.get());
}

bool rtp_sender_clear_track(const NativeRtpSender& sender) noexcept {
  return sender.state()->sender->SetTrack(nullptr);
}
bool rtp_receiver_set_jitter_buffer_minimum_delay(
    const NativeRtpReceiver& receiver, bool present, double seconds) noexcept {
  // JitterBufferDelay::GetMs uses saturated_cast<int>, which CHECKs on NaN.
  // Guard before even caching the value: consumption may happen after start.
  // All other values retain native saturation/clamping and optionality.
  if (present && std::isnan(seconds)) return false;
  receiver.state()->receiver->SetJitterBufferMinimumDelay(
      present ? std::optional<double>(seconds) : std::nullopt);
  return true;
}
std::int32_t rtp_receiver_media_type(const NativeRtpReceiver& receiver) noexcept {
  return static_cast<std::int32_t>(receiver.state()->receiver->media_type());
}
rust::Vec<std::uint8_t> rtp_receiver_id_bytes(const NativeRtpReceiver& receiver) noexcept {
  rust::Vec<std::uint8_t> out; for (unsigned char c : receiver.state()->receiver->id()) out.push_back(c); return out;
}
rust::Vec<std::uint8_t> rtp_sender_id_bytes(const NativeRtpSender& sender) noexcept {
  rust::Vec<std::uint8_t> out; for (unsigned char c : sender.state()->sender->id()) out.push_back(c); return out;
}
rust::String rtp_receiver_id(const NativeRtpReceiver& receiver) noexcept {
  return receiver.state()->receiver->id();
}
std::unique_ptr<NativeVideoTrack> rtp_receiver_track(
    const NativeRtpReceiver& receiver) noexcept {
  auto track = VideoTrack(receiver.state()->receiver->track());
  if (!track) {
    return nullptr;
  }
  auto state = std::make_unique<NativeVideoTrack::State>();
  state->track = std::move(track);
  return std::make_unique<NativeVideoTrack>(std::move(state));
}

}  // namespace pulsebeam::webrtc_sys
