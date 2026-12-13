#include "pulsebeam-webrtc-sys/native/audio.h"
#include "pulsebeam-webrtc-sys/native/audio_sink_queue.h"

#include <algorithm>
#include <array>
#include <atomic>
#include <cstring>
#include <deque>
#include <limits>
#include <list>
#include <mutex>
#include <optional>
#include <span>
#include <string>
#include <utility>
#include <vector>

#include "api/frame_transformer_interface.h"
#include "pulsebeam-webrtc-sys/native/frame_callback_slot.h"
#include "pulsebeam-webrtc-sys/native/clock.h"
#include "api/make_ref_counted.h"
#include "api/media_stream_interface.h"
#include "api/notifier.h"
#include "api/peer_connection_interface.h"
#include "api/scoped_refptr.h"
#include "api/rtp_transceiver_interface.h"
#include "pulsebeam-webrtc-sys/native/execution.h"
#include "pulsebeam-webrtc-sys/native/peer.h"
#include "pulsebeam-webrtc-sys/native/rtp_values.h"
#include "pulsebeam-webrtc-sys/native/rtc_error.h"
#include "pulsebeam-webrtc-sys/native/opus_carrier.h"
#include "pulsebeam-webrtc-sys/native/video.h"
#include "pulsebeam-webrtc-sys/src/lib.rs.h"
#include "rtc_base/thread.h"

namespace pulsebeam::webrtc_sys {
namespace {

// Both the caller and worker processing scope refuse callback recursion before
// source locks. Scope identity is the stable owned State, never codec metadata.
class PcmCaptureScope {
 public:
  explicit PcmCaptureScope(const void* source) {
    admitted_ = std::find(active_.begin(), active_.end(), source) == active_.end();
    if (admitted_) active_.push_back(source);
  }
  ~PcmCaptureScope() { if (admitted_) active_.pop_back(); }
  bool admitted() const { return admitted_; }
  static bool Active(const void* source) { return std::find(active_.begin(), active_.end(), source) != active_.end(); }
 private:
  static thread_local std::vector<const void*> active_;
  bool admitted_ = false;
};
thread_local std::vector<const void*> PcmCaptureScope::active_;

// Keep the sink list synchronized with synchronous source delivery. RemoveSink
// cannot return until any in-flight OnData has finished using that sink.
class PushAudioSource : public webrtc::Notifier<webrtc::AudioSourceInterface> {
 public:
  SourceState state() const override { return closed_.load() ? kEnded : kLive; }
  bool remote() const override { return false; }
  const webrtc::AudioOptions options() const override { return {}; }
  void AddSink(webrtc::AudioTrackSinkInterface* sink) override {
    std::lock_guard lock(mutex_);
    if (closed_ || !sink ||
        next_recipient_ == std::numeric_limits<std::uint32_t>::max() ||
        std::any_of(sinks_.begin(), sinks_.end(),
                    [sink](const auto& entry) { return entry.sink == sink; }))
      return;
    sinks_.push_back({sink, ++next_recipient_});
  }
  void RemoveSink(webrtc::AudioTrackSinkInterface* sink) override {
    std::lock_guard lock(mutex_);
    // Queued native input can outlive detachment. Keep its reservation until
    // consumption, or source close; removal alone is not a consumption receipt.
    sinks_.remove_if([sink](const auto& entry) { return entry.sink == sink; });
  }
  bool HasSinks() {
    std::lock_guard lock(mutex_);
    return !closed_ && !sinks_.empty();
  }
  bool Push(const std::int16_t* samples, int sample_rate, size_t channels,
            size_t frames,
            std::optional<std::int64_t> capture_time_ms = std::nullopt) {
    std::lock_guard lock(mutex_);
    if (closed_) return false;
    for (const auto& entry : sinks_) {
      // Only explicitly mapped controlled timing is forwarded. Ordinary raw
      // caller timestamps are not automatically a TimeMillis capture clock.
      entry.sink->OnData(samples, 16, sample_rate, channels, frames, capture_time_ms);
    }
    return true;
  }
  bool PushOpus(std::span<const std::uint8_t> payload,
                std::uint32_t rtp_timestamp, std::uint32_t samples_per_channel,
                std::int64_t capture_time_us,
                const std::shared_ptr<opus_carrier::Budget>& budget,
                std::uint32_t source_id, bool has_level,
                std::uint8_t level_dbov, bool voice_activity) {
    using namespace opus_carrier;
    // Snapshot and deliver the complete packet under the same sink lock.
    // No recipient can join/leave between its individual carrier blocks.
    std::lock_guard lock(mutex_);
    if (closed_ || sinks_.empty() || !source_id) return false;
    const auto slots = samples_per_channel / 480;
    const auto capacity = kBytesPerChannelBlock * kChannels - kHeaderBytes;
    if (payload.size() > slots * capacity) return false;
    std::vector<std::uint32_t> recipients;
    recipients.reserve(sinks_.size());
    for (const auto& entry : sinks_) recipients.push_back(entry.recipient);
    const auto packet = Reserve(*budget, slots, recipients);
    if (!packet) return false;
    const auto checksum = Checksum(payload);
    for (const auto& entry : sinks_) {
      for (std::uint32_t slot = 0; slot < slots; ++slot) {
        std::array<std::int16_t, 480 * kChannels> samples{};
        auto* bytes = reinterpret_cast<std::uint8_t*>(samples.data());
        std::memcpy(bytes, kMagic.data(), kMagic.size());
        Store16(bytes + 8, static_cast<std::uint16_t>(payload.size()));
        Store16(bytes + 10, static_cast<std::uint16_t>(samples_per_channel));
        Store32(bytes + 12, rtp_timestamp);
        Store32(bytes + 16, checksum);
        Store32(bytes + 20, source_id);
        Store32(bytes + 24, *packet);
        Store32(bytes + 28, entry.recipient);
        bytes[32] = static_cast<std::uint8_t>(slot);
        bytes[33] = has_level ? level_dbov : 0;
        bytes[34] = has_level && voice_activity;
        bytes[35] = has_level;
        const auto offset = slot * capacity;
        if (offset < payload.size())
          std::memcpy(bytes + kHeaderBytes, payload.data() + offset,
                      std::min(capacity, payload.size() - offset));
        const auto capture_ms = capture_time_us < 0 ? std::nullopt :
            std::optional<std::int64_t>(capture_time_us / 1000 + slot * 10);
        entry.sink->OnData(samples.data(), 16, 48000, kChannels, 480, capture_ms);
      }
    }
    return true;
  }
  void Close() {
    {
      std::lock_guard lock(mutex_);
      if (closed_.exchange(true)) return;
    }
    FireOnChanged();
  }

 private:
  mutable std::mutex mutex_;
  struct Sink {
    webrtc::AudioTrackSinkInterface* sink;
    std::uint32_t recipient;
  };
  std::list<Sink> sinks_;
  std::uint32_t next_recipient_ = 0;
  std::atomic<bool> closed_{false};
};

// Opus TOC (RFC 6716 section 3) determines packet duration at 48 kHz.
std::uint32_t OpusSamples(std::span<const std::uint8_t> data) {
  if (data.empty()) return 0;
  const unsigned config = data[0] >> 3;
  const unsigned code = data[0] & 3;
  const unsigned count = code == 0 ? 1 : code == 3
      ? (data.size() > 1 ? data[1] & 63 : 0) : 2;
  if (count == 0 || count > 48) return 0;
  const unsigned per_frame = config < 12
      ? ((config & 3) == 3 ? 2880u : (480u << (config & 3)))
      : config < 16 ? (480u << (config & 1))
      : (120u << (config & 3));
  const unsigned samples = count * per_frame;
  return samples <= 5760 ? samples : 0;
}

class AudioFrameTap : public webrtc::FrameTransformerInterface {
 public:
  void RegisterTransformedFrameCallback(
      webrtc::scoped_refptr<webrtc::TransformedFrameCallback> callback) override {
    auto replacement = std::make_shared<StockFrameCallbackSlot>(std::move(callback));
    std::shared_ptr<StockFrameCallbackSlot> retired;
    {
      std::lock_guard lock(mutex_);
      retired = std::exchange(callback_, std::move(replacement));
    }
    if (retired) retired->Retire();
  }
  void UnregisterTransformedFrameCallback() override {
    std::shared_ptr<StockFrameCallbackSlot> retired;
    {
      std::lock_guard lock(mutex_);
      retired = std::move(callback_);
    }
    if (retired) retired->Retire();
  }
 protected:
  mutable std::mutex mutex_;
  std::shared_ptr<StockFrameCallbackSlot> callback_;
};

class PcmEncoderObserver : public AudioFrameTap {
 public:
  explicit PcmEncoderObserver(rust::Box<RustAudioPacketObserver> observer)
      : observer_(std::move(observer)) {}

  void Transform(std::unique_ptr<webrtc::TransformableFrameInterface> frame) override {
    std::shared_ptr<StockFrameCallbackSlot> callback;
    {
      std::lock_guard lock(mutex_);
      callback = callback_;
    }
    if (!callback) return;
    const auto data = frame->GetData();
    audio_packet_observed(*observer_, frame->GetSsrc(), frame->GetTimestamp(),
                          frame->GetPayloadType(), {data.data(), data.size()});
    callback->OnTransformedFrame(std::move(frame));
  }

 private:
  rust::Box<RustAudioPacketObserver> observer_;
};

// ChannelReceive requires one transformer identity across reconfiguration.
// Intercept before NetEq only while an encoded sink owns the receiver.
class EncodedAudioCollector : public AudioFrameTap {
 public:
  explicit EncodedAudioCollector(std::shared_ptr<ReadinessSignal> readiness)
      : readiness_(std::move(readiness)) {}
  void Transform(std::unique_ptr<webrtc::TransformableFrameInterface> frame) override {
    ReadinessNotification notify{};
    std::unique_lock lock(mutex_);
    if (!active_) {
      auto callback = callback_;
      lock.unlock();
      if (callback) callback->OnTransformedFrame(std::move(frame));
      return;
    }
    notify.readiness = readiness_;
    const auto data = frame->GetData();
    if (frame->GetDirection() !=
            webrtc::TransformableFrameInterface::Direction::kReceiver ||
        frame->GetMimeType() != "audio/opus" || data.size() > 65536) {
      Lost();
      return;
    }
    // Empty receive callbacks expose no encoded media or reason for its absence.
    if (data.empty()) return;
    const auto samples = OpusSamples(data);
    if (!samples) {
      Lost();
      return;
    }
    while (!frames_.empty() &&
           (frames_.size() >= 64 || bytes_ > 262144 - data.size())) {
      bytes_ -= frames_.front().data.size();
      frames_.pop_front();
      Lost();
    }
    Frame saved;
    saved.data.assign(data.begin(), data.end());
    saved.rtp_timestamp = frame->GetTimestamp();
    saved.ssrc = frame->GetSsrc();
    saved.payload_type = frame->GetPayloadType();
    saved.samples = static_cast<std::uint32_t>(samples);
    // This transformer is installed on an audio receiver's declared native
    // callback, whose frames implement the public audio-specific interface.
    const auto* audio_frame =
        static_cast<const webrtc::TransformableAudioFrameInterface*>(frame.get());
    saved.sequence_number = audio_frame->SequenceNumber();
    saved.audio_level_dbov = audio_frame->AudioLevel();
    // Pinned TransformableIncomingAudioFrame::Type projects the received
    // RFC6464 V bit, not decoder/PCM speech classification. It returns CN
    // also when the extension is absent, so presence is required here.
    // This collector only accepts the native receiver's unmodified frames.
    if (saved.audio_level_dbov) {
      using Type = webrtc::TransformableAudioFrameInterface::FrameType;
      if (audio_frame->Type() == Type::kAudioFrameSpeech)
        saved.voice_activity = true;
      else if (audio_frame->Type() == Type::kAudioFrameCN)
        saved.voice_activity = false;
    }
    if (auto time = frame->CaptureTime()) saved.capture_us = MediaTimestampBits(*time);
    if (auto time = frame->ReceiveTime()) saved.receive_us = MediaTimestampBits(*time);
    bytes_ += saved.data.size();
    frames_.push_back(std::move(saved));
  }
  void Activate() {
    std::lock_guard lock(mutex_);
    dropped_ = 0;
    active_ = true;
  }
  FfiEncodedAudioFrame Take() {
    std::lock_guard lock(mutex_);
    FfiEncodedAudioFrame out{};
    if (frames_.empty()) return out;
    auto frame = std::move(frames_.front());
    frames_.pop_front();
    bytes_ -= frame.data.size();
    out.available = true;
    for (auto byte : frame.data) out.data.push_back(byte);
    out.rtp_timestamp = frame.rtp_timestamp;
    out.ssrc = frame.ssrc;
    out.payload_type = frame.payload_type;
    out.samples_per_channel = frame.samples;
    out.has_sequence_number = frame.sequence_number.has_value();
    out.sequence_number = frame.sequence_number.value_or(0);
    out.has_audio_level = frame.audio_level_dbov.has_value();
    out.audio_level_dbov = frame.audio_level_dbov.value_or(0);
    out.has_voice_activity = frame.voice_activity.has_value();
    out.voice_activity = frame.voice_activity.value_or(false);
    out.has_capture_time = frame.capture_us.has_value();
    out.capture_time_us = frame.capture_us.value_or(0);
    out.has_receive_time = frame.receive_us.has_value();
    out.receive_time_us = frame.receive_us.value_or(0);
    return out;
  }
  std::uint64_t DroppedFrames() const {
    std::lock_guard lock(mutex_);
    return dropped_;
  }
  void Deactivate() {
    std::lock_guard lock(mutex_);
    active_ = false;
    frames_.clear();
    bytes_ = 0;
  }

 private:
  void Lost() {
    if (dropped_ != std::numeric_limits<std::uint64_t>::max()) ++dropped_;
  }
  struct Frame {
    std::vector<std::uint8_t> data;
    std::uint32_t rtp_timestamp = 0;
    std::uint32_t ssrc = 0;
    std::uint8_t payload_type = 0;
    std::uint32_t samples = 0;
    std::optional<std::uint16_t> sequence_number;
    std::optional<std::uint8_t> audio_level_dbov;
    std::optional<bool> voice_activity;
    std::optional<std::int64_t> capture_us;
    std::optional<std::int64_t> receive_us;
  };
  const std::shared_ptr<ReadinessSignal> readiness_;
  std::deque<Frame> frames_;
  std::size_t bytes_ = 0;
  std::uint64_t dropped_ = 0;
  bool active_ = true;
};

}  // namespace

void ConfigureAudioProcessing(webrtc::AudioProcessing::Config& config,
                              const FfiAudioProcessingConfig& settings,
                              const webrtc::AudioOptions& options) noexcept {
  using Config = webrtc::AudioProcessing::Config;
  config.echo_canceller.enabled =
      options.echo_cancellation.value_or(settings.echo_cancellation);
  config.noise_suppression.enabled =
      options.noise_suppression.value_or(settings.noise_suppression != 0);
  if (settings.noise_suppression != 0) {
    config.noise_suppression.level = static_cast<Config::NoiseSuppression::Level>(
        settings.noise_suppression - 1);
  }
  const bool gain = options.auto_gain_control.value_or(settings.gain_control != 0);
  config.gain_controller1.enabled = gain && settings.gain_control != 4;
  config.gain_controller2.enabled = gain && settings.gain_control == 4;
  if (settings.gain_control >= 1 && settings.gain_control <= 3) {
    config.gain_controller1.mode = static_cast<Config::GainController1::Mode>(
        settings.gain_control - 1);
    config.gain_controller1.analog_gain_controller.enabled = settings.gain_control == 1;
  }
  if (settings.gain_control == 4)
    config.gain_controller2.adaptive_digital.enabled = true;
}

bool observe_pcm_encoder(const NativePeerConnection& peer,
                         const NativeRtpSender& sender,
                         rust::Box<RustAudioPacketObserver> observer) noexcept {
  auto endpoint = sender.sender();
  if (!endpoint || peer.opus_transformer() ||
      endpoint->media_type() != webrtc::MediaType::AUDIO) return false;
  peer.signaling_thread()->BlockingCall([&] {
    endpoint->SetFrameTransformer(
        webrtc::make_ref_counted<PcmEncoderObserver>(std::move(observer)));
  });
  return true;
}

struct AudioReceiverBinding {
  webrtc::scoped_refptr<webrtc::RtpReceiverInterface> receiver;
  webrtc::scoped_refptr<EncodedAudioCollector> collector;
};

struct NativeEncodedAudioSink::State {
  const NativePeerConnection* peer = nullptr;
  std::string receiver_id;
  webrtc::scoped_refptr<EncodedAudioCollector> collector;
  std::uint64_t final_drops = 0;
  std::atomic<bool> closed{false};
};

struct NativeAudioSink::State {
  const NativePeerConnection* peer = nullptr;
  std::string receiver_id;
  webrtc::scoped_refptr<webrtc::AudioTrackInterface> track;
  std::unique_ptr<ReceivedAudioCollector> collector;
  webrtc::Thread* signaling_thread = nullptr;
  std::atomic<bool> closed{false};
};

struct NativeAudioSource::State {
  webrtc::scoped_refptr<PushAudioSource> source;
  webrtc::scoped_refptr<webrtc::AudioProcessing> processing;
  FfiAudioProcessingConfig processing_config{};
  webrtc::Thread* signaling_thread = nullptr;
  webrtc::Thread* worker_thread = nullptr;
  std::mutex frame_mutex;
  std::shared_ptr<opus_carrier::Budget> budget;
  std::uint32_t budget_id = 0;
  std::uint8_t encoded_channels = 0;
};

struct NativeAudioTrack::State {
  bool opus_frames = false;
  webrtc::scoped_refptr<webrtc::AudioTrackInterface> track;
  webrtc::scoped_refptr<webrtc::AudioSourceInterface> microphone_source;
  webrtc::Thread* signaling_thread = nullptr;
};

NativeEncodedAudioSink::NativeEncodedAudioSink(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeEncodedAudioSink::~NativeEncodedAudioSink() { close_encoded_audio_sink(*this); }
const std::unique_ptr<NativeEncodedAudioSink::State>&
NativeEncodedAudioSink::state() const noexcept { return state_; }

NativeAudioSink::NativeAudioSink(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeAudioSink::~NativeAudioSink() { close_audio_sink(*this); }
const std::unique_ptr<NativeAudioSink::State>& NativeAudioSink::state() const noexcept {
  return state_;
}

NativeAudioSource::NativeAudioSource(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeAudioSource::~NativeAudioSource() {
  close_audio_source(*this);
  if (state_ && state_->signaling_thread) {
    state_->signaling_thread->BlockingCall([this] { state_->source = nullptr; });
  }
}
const std::unique_ptr<NativeAudioSource::State>& NativeAudioSource::state() const noexcept {
  return state_;
}
NativeAudioTrack::NativeAudioTrack(std::unique_ptr<State> state) noexcept
    : state_(std::move(state)) {}
NativeAudioTrack::~NativeAudioTrack() = default;
const std::unique_ptr<NativeAudioTrack::State>& NativeAudioTrack::state() const noexcept {
  return state_;
}

std::unique_ptr<NativeAudioSource> create_audio_source(
    const NativePeerConnectionFactory& factory, std::uint8_t& failure) noexcept {
  failure = 0;
  auto state = std::make_unique<NativeAudioSource::State>();
  state->signaling_thread = factory.signaling_thread();
  state->worker_thread = factory.worker_thread();
  state->processing = factory.audio_processing();
  state->processing_config = factory.audio_processing_config();
  // Native capture owns the shared APM's capture thread. Do not call that
  // instance from a second custom capture path or manufacture another module.
  if (state->processing && factory.audio_device()) { failure = 1; return nullptr; }
  if (!state->signaling_thread || !state->worker_thread) return nullptr;
  state->signaling_thread->BlockingCall(
      [&] { state->source = webrtc::make_ref_counted<PushAudioSource>(); });
  return std::make_unique<NativeAudioSource>(std::move(state));
}
std::unique_ptr<NativeAudioSource> create_encoded_audio_source(
    const NativePeerConnectionFactory& factory, std::uint8_t channels) noexcept {
  if (channels != 1 && channels != 2) return nullptr;
  std::uint8_t failure = 0;
  auto source = create_audio_source(factory, failure);
  if (source) source->state()->encoded_channels = channels;
  return source;
}
bool audio_source_capture_active(const NativeAudioSource& source) noexcept {
  return PcmCaptureScope::Active(source.state().get());
}
bool close_audio_source(const NativeAudioSource& source) noexcept {
  if (audio_source_capture_active(source)) return false;
  auto& state = *source.state();
  if (!state.source || !state.signaling_thread) return false;
  {
    std::lock_guard lock(state.frame_mutex);
    if (state.budget_id) {
      opus_carrier::Unregister(state.budget_id);
      state.budget_id = 0;
      state.budget.reset();
    }
    state.signaling_thread->BlockingCall([&] { state.source->Close(); });
  }
  return true;
}
bool audio_source_push_pcm(const NativeAudioSource& source,
                           rust::Slice<const std::int16_t> samples,
                           std::uint32_t sample_rate_hz,
                           std::uint8_t channels,
                           std::int64_t timestamp_us,
                           std::int64_t capture_time_us,
                           std::uint8_t& failure,
                           std::int32_t& processing_error) noexcept {
  failure = 0;
  processing_error = 0;
  auto& state = *source.state();
  PcmCaptureScope caller_scope(&state);
  if (!caller_scope.admitted()) { failure = 3; return false; }
  const auto capture_ms = capture_time_us < 0 ? std::nullopt
      : std::optional<std::int64_t>(capture_time_us / 1000);
  if (capture_time_us < -1 || capture_time_us / 1000 > std::numeric_limits<std::int64_t>::max() / 48000) return false;
  if (timestamp_us < 0 ||
      sample_rate_hz < 100 || sample_rate_hz > 48000 ||
      (channels != 1 && channels != 2 && channels != 4 && channels != 6 && channels != 8) ||
      samples.size() != (sample_rate_hz / 100) * channels) return false;
  if (state.processing && ((sample_rate_hz != 8000 && sample_rate_hz != 16000 && sample_rate_hz != 32000 && sample_rate_hz != 48000) || (channels != 1 && channels != 2))) return false;
  if (!state.processing)
    return state.source->Push(samples.data(), static_cast<int>(sample_rate_hz),
                              channels, sample_rate_hz / 100, capture_ms);
  std::lock_guard lock(state.frame_mutex);
  // This is an owned input copy for in-place native processing, not initialized
  // output used to disguise a failed or partial processing result.
  std::vector<std::int16_t> processed(samples.begin(), samples.end());
  state.worker_thread->BlockingCall([&] {
    PcmCaptureScope worker_scope(&state);
    // BlockingCall may run directly when the caller already owns this worker.
    // Its caller scope already protects that case; a different worker needs its
    // own scope before APM can call environment dependencies.
    const auto current = state.processing->GetConfig();
    auto config = current;
    ConfigureAudioProcessing(config, state.processing_config, state.source->options());
    if (config.echo_canceller.enabled ||
        (config.gain_controller1.enabled && config.gain_controller1.mode ==
             webrtc::AudioProcessing::Config::GainController1::kAdaptiveAnalog)) {
      // Custom PCM has no render/delay or microphone gain feedback contract.
      // These features remain usable through the real native capture transport.
      failure = 2;
      return;
    }
    // The voice engine's generic Linux options force analog AGC and High NS.
    // At this custom capture boundary preserve the actual selected algorithms,
    // while applying the source's native enable/disable choices. Reconfigure
    // only when those settings differ, retaining ordinary DSP history.
    if (config.echo_canceller.enabled != current.echo_canceller.enabled ||
        config.noise_suppression.enabled != current.noise_suppression.enabled ||
        config.noise_suppression.level != current.noise_suppression.level ||
        config.gain_controller1 != current.gain_controller1 ||
        config.gain_controller2 != current.gain_controller2)
      state.processing->ApplyConfig(config);
    state.processing->set_output_will_be_muted(!state.source->HasSinks());
    const webrtc::StreamConfig stream(static_cast<int>(sample_rate_hz), channels);
    processing_error = state.processing->ProcessStream(processed.data(), stream, stream, processed.data());
    if (processing_error != webrtc::AudioProcessing::kNoError) failure = 1;
  });
  if (failure) return false;
  return state.source->Push(processed.data(), static_cast<int>(sample_rate_hz),
                            channels, sample_rate_hz / 100, capture_ms);
}
bool audio_source_push_opus(const NativeAudioSource& source,
                            rust::Slice<const std::uint8_t> payload,
                            std::uint32_t rtp_timestamp,
                            std::uint32_t samples_per_channel) noexcept {
  return audio_source_push_opus_at(source, payload, rtp_timestamp,
                                   samples_per_channel, -1);
}
bool audio_source_push_opus_at(const NativeAudioSource& source,
                            rust::Slice<const std::uint8_t> payload,
                            std::uint32_t rtp_timestamp,
                            std::uint32_t samples_per_channel,
                            std::int64_t capture_time_us) noexcept {
  return audio_source_push_opus_with_level_at(source, payload, rtp_timestamp,
      samples_per_channel, capture_time_us, false, 0, false);
}
bool audio_source_push_opus_with_level_at(const NativeAudioSource& source,
                            rust::Slice<const std::uint8_t> payload,
                            std::uint32_t rtp_timestamp,
                            std::uint32_t samples_per_channel,
                            std::int64_t capture_time_us, bool has_level,
                            std::uint8_t level_dbov, bool voice_activity) noexcept {
  if (capture_time_us < -1 || (has_level && level_dbov > 127)) return false;
  using namespace opus_carrier;
  // Validate the genuine encoded payload independently of the fixed private
  // input layout shared by PushOpus and OpusCarrierEncoder.
  const auto channels = source.state()->encoded_channels;
  const auto block_bytes = kBytesPerChannelBlock * kChannels;
  if ((channels != 1 && channels != 2) ||
      samples_per_channel == 0 || samples_per_channel > 2880 ||
      samples_per_channel % 480 != 0 || payload.empty() ||
      payload.size() > kMaxPayloadBytes ||
      ((payload[0] & 4) != 0) != (channels == 2) ||
      OpusSamples({payload.data(), payload.size()}) != samples_per_channel ||
      payload.size() >
          (samples_per_channel / 480) * (block_bytes - kHeaderBytes)) return false;
  auto& state = *source.state();
  std::lock_guard lock(state.frame_mutex);
  if (!state.budget) {
    state.budget = std::make_shared<Budget>();
    state.budget_id = Register(state.budget);
  }
  // Order delivery after media startup on the factory's worker/network thread.
  // Signaling Connected alone can precede SRTP setup and encoder activation.
  return state.worker_thread->BlockingCall([&] {
    return state.source->PushOpus({payload.data(), payload.size()}, rtp_timestamp,
                                  samples_per_channel, capture_time_us,
                                  state.budget, state.budget_id, has_level,
                                  level_dbov, voice_activity);
  });
}
std::unique_ptr<NativeAudioTrack> create_microphone_track(
    const NativePeerConnectionFactory& factory, rust::Str id) noexcept {
  if (!factory.audio_device() || !factory.factory() || id.empty()) return nullptr;
  auto source = factory.factory()->CreateAudioSource(webrtc::AudioOptions{});
  if (!source) return nullptr;
  auto track = factory.factory()->CreateAudioTrack(
      std::string(id.data(), id.size()), source.get());
  if (!track) return nullptr;
  auto state = std::make_unique<NativeAudioTrack::State>();
  state->track = std::move(track);
  state->microphone_source = std::move(source);
  state->signaling_thread = factory.signaling_thread();
  return std::make_unique<NativeAudioTrack>(std::move(state));
}
std::unique_ptr<NativeAudioTrack> create_audio_track(
    const NativePeerConnectionFactory& factory, const NativeAudioSource& source,
    rust::Str id) noexcept {
  if (!source.state()->source || source.state()->source->state() !=
      webrtc::MediaSourceInterface::kLive || id.empty()) return nullptr;
  auto track = factory.factory()->CreateAudioTrack(
      std::string(id.data(), id.size()), source.state()->source.get());
  if (!track) return nullptr;
  auto state = std::make_unique<NativeAudioTrack::State>();
  state->track = std::move(track);
  state->signaling_thread = factory.signaling_thread();
  state->opus_frames = source.state()->encoded_channels != 0;
  return std::make_unique<NativeAudioTrack>(std::move(state));
}
std::unique_ptr<NativeAudioSink> audio_track_attach_sink(const NativeAudioTrack& track) noexcept {
  if (track.state()->opus_frames || !track.state()->signaling_thread || !track.state()->track ||
      track.state()->track->state() != webrtc::MediaStreamTrackInterface::kLive)
    return nullptr;
  auto state = std::make_unique<NativeAudioSink::State>();
  state->track = track.state()->track;
  state->signaling_thread = track.state()->signaling_thread;
  state->collector = std::make_unique<ReceivedAudioCollector>();
  state->signaling_thread->BlockingCall([&] { state->track->AddSink(state->collector.get()); });
  return std::make_unique<NativeAudioSink>(std::move(state));
}
bool rtp_sender_set_audio_track(const NativeRtpSender& sender, const NativeAudioTrack& track) noexcept {
  return sender.sender()->SetTrack(track.state()->track.get());
}
std::unique_ptr<NativeAudioSink> rtp_receiver_attach_audio_sink(
    const NativePeerConnection& peer, const NativeRtpReceiver& receiver) noexcept {
  if (!peer.peer() || !peer.signaling_thread()) return nullptr;
  const auto remote = receiver.receiver();
  bool belongs = false;
  for (const auto& candidate : peer.peer()->GetReceivers()) {
    if (candidate == remote) belongs = true;
  }
  if (!belongs || !remote || !remote->track() ||
      remote->track()->kind() != webrtc::MediaStreamTrackInterface::kAudioKind ||
      !peer.reserve_audio_receiver(remote->id())) {
    return nullptr;
  }
  auto state = std::make_unique<NativeAudioSink::State>();
  state->peer = &peer;
  state->receiver_id = remote->id();
  state->track = static_cast<webrtc::AudioTrackInterface*>(remote->track().get());
  state->collector = std::make_unique<ReceivedAudioCollector>();
  state->signaling_thread = peer.signaling_thread();
  auto* track = state->track.get();
  auto* collector = state->collector.get();
  state->signaling_thread->BlockingCall([&] { track->AddSink(collector); });
  return std::make_unique<NativeAudioSink>(std::move(state));
}
FfiReceivedAudioFrame audio_sink_take_frame(const NativeAudioSink& sink) noexcept {
  // A retired receiver must not drain stale PCM or trigger headless playout
  // for unrelated live receivers when its empty sink is polled.
  if (sink.state()->closed.load() ||
      sink.state()->track->state() == webrtc::MediaStreamTrackInterface::kEnded)
    return {};
  auto frame = sink.state()->collector->Take();
  if (!frame.valid && !sink.state()->closed.load() && sink.state()->peer &&
      pump_headless_audio(*sink.state()->peer)) {
    frame = sink.state()->collector->Take();
  }
  return frame;
}
std::uint64_t audio_sink_dropped_frames(const NativeAudioSink& sink) noexcept {
  return sink.state()->collector->DroppedFrames();
}
bool close_audio_sink(const NativeAudioSink& sink) noexcept {
  auto& state = *sink.state();
  if (state.closed.exchange(true)) return true;
  state.collector->Deactivate();
  state.signaling_thread->BlockingCall([&] {
    state.track->RemoveSink(state.collector.get());
  });
  if (state.peer) state.peer->release_audio_receiver(state.receiver_id);
  return true;
}
std::unique_ptr<NativeEncodedAudioSink> rtp_receiver_attach_encoded_audio_sink(
    const NativePeerConnection& peer, const NativeRtpReceiver& receiver) noexcept {
  if (!peer.peer() || !peer.worker_thread() || !receiver.receiver()) return nullptr;
  const auto remote = receiver.receiver();
  bool belongs = false;
  for (const auto& candidate : peer.peer()->GetReceivers()) {
    if (candidate == remote) belongs = true;
  }
  if (!belongs || remote->media_type() != webrtc::MediaType::AUDIO) return nullptr;
  bool opus = false;
  for (const auto& codec : remote->GetParameters().codecs) {
    if (codec.name == "opus" || codec.name == "OPUS") opus = true;
  }
  if (!opus || !peer.reserve_audio_receiver(remote->id())) return nullptr;
  auto state = std::make_unique<NativeEncodedAudioSink::State>();
  state->peer = &peer;
  state->receiver_id = remote->id();
  auto& binding = peer.audio_binding(state->receiver_id);
  if (!binding || binding->receiver != remote) {
    binding = std::make_shared<AudioReceiverBinding>();
    binding->receiver = remote;
    binding->collector = webrtc::make_ref_counted<EncodedAudioCollector>(peer.readiness());
    peer.worker_thread()->BlockingCall([&] {
      remote->SetFrameTransformer(binding->collector);
    });
  } else {
    binding->collector->Activate();
  }
  state->collector = binding->collector;
  return std::make_unique<NativeEncodedAudioSink>(std::move(state));
}
FfiEncodedAudioFrame encoded_audio_sink_take_frame(
    const NativeEncodedAudioSink& sink) noexcept {
  return sink.state()->closed ? FfiEncodedAudioFrame{} : sink.state()->collector->Take();
}
std::uint64_t encoded_audio_sink_dropped_frames(
    const NativeEncodedAudioSink& sink) noexcept {
  return sink.state()->closed ? sink.state()->final_drops : sink.state()->collector->DroppedFrames();
}
bool close_encoded_audio_sink(const NativeEncodedAudioSink& sink) noexcept {
  auto& state = *sink.state();
  if (state.closed.exchange(true)) return true;
  state.collector->Deactivate();
  state.final_drops = state.collector->DroppedFrames();
  state.peer->release_audio_receiver(state.receiver_id);
  return true;
}
std::unique_ptr<NativeRtpTransceiver> peer_add_audio_transceiver_value(
    const NativePeerConnection& peer, const NativeAudioTrack& track,
    const NativeRtpTransceiverInit& init, bool& valid,
    std::unique_ptr<NativeRtcError>& error) noexcept {
  valid = transceiver_init_consumption_safe(init, false);
  if (!valid) return nullptr;
  auto result = peer.peer()->AddTransceiver(track.state()->track, init.value());
  if (!result.ok()) { error = std::make_unique<NativeRtcError>(result.MoveError()); return nullptr; }
  return wrap_rtp_transceiver(result.MoveValue());
}
std::unique_ptr<NativeRtpTransceiver> peer_add_audio_transceiver(
    const NativePeerConnection& peer, const NativeAudioTrack& track,
    std::uint8_t direction, std::uint8_t& error_type,
    rust::String& error) noexcept {
  webrtc::RtpTransceiverInit init;
  switch (direction) {
    case 0: init.direction = webrtc::RtpTransceiverDirection::kSendRecv; break;
    case 1: init.direction = webrtc::RtpTransceiverDirection::kSendOnly; break;
    case 2: init.direction = webrtc::RtpTransceiverDirection::kRecvOnly; break;
    case 3: init.direction = webrtc::RtpTransceiverDirection::kInactive; break;
    default:
      error_type = static_cast<std::uint8_t>(webrtc::RTCErrorType::INVALID_PARAMETER);
      error = "invalid RTP transceiver direction";
      return nullptr;
  }
  auto result = peer.peer()->AddTransceiver(track.state()->track, init);
  if (!result.ok()) {
    error_type = static_cast<std::uint8_t>(result.error().type());
    error = result.error().message();
    return nullptr;
  }
  auto transceiver = result.MoveValue();
  if (track.state()->opus_frames) {
    if (auto transformer = peer.opus_transformer()) {
      auto sender = transceiver->sender();
      peer.signaling_thread()->BlockingCall([&] {
        sender->SetFrameTransformer(std::move(transformer));
      });
    }
  }
  return wrap_rtp_transceiver(std::move(transceiver));
}

}  // namespace pulsebeam::webrtc_sys
