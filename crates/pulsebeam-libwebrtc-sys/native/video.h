#pragma once

#include <cstddef>
#include <cstdint>
#include <memory>
#include <vector>

#include "api/scoped_refptr.h"
#include "rust/cxx.h"

namespace webrtc {
class RtpSenderInterface;
class RtpReceiverInterface;
class RtpTransceiverInterface;
}  // namespace webrtc

namespace pulsebeam::webrtc_sys {

class NativePeerConnectionFactory;
class NativePeerConnection;
struct FfiRtpCodecRef;
class NativeRtcError;
class NativeVideoFrame;
struct FfiEncodedVideoFrame;
struct FfiRtpHeaderExtension;

class NativeVideoSource final {
 public:
  struct State;
  explicit NativeVideoSource(std::unique_ptr<State> state) noexcept;
  ~NativeVideoSource();
  const std::unique_ptr<State>& state() const noexcept;

 private:
  std::unique_ptr<State> state_;
};

class NativeVideoTrack;
class NativeRtpSender;
class NativeRtpReceiver;
bool rtp_receiver_track_id(const NativeRtpReceiver&, rust::Vec<std::uint8_t>&) noexcept;
bool rtp_sender_set_track_enabled(const NativeRtpSender&, bool&) noexcept;

class NativeVideoTrack final {
 public:
  struct State;
  explicit NativeVideoTrack(std::unique_ptr<State> state) noexcept;
  ~NativeVideoTrack();
  const std::unique_ptr<State>& state() const noexcept;

 private:
  std::unique_ptr<State> state_;
};

class NativeEncodedVideoSink final {
 public:
  struct State;
  explicit NativeEncodedVideoSink(std::unique_ptr<State> state) noexcept;
  ~NativeEncodedVideoSink();
  const std::unique_ptr<State>& state() const noexcept;

 private:
  std::unique_ptr<State> state_;
};

class NativeVideoSink final {
 public:
  struct State;
  explicit NativeVideoSink(std::unique_ptr<State> state) noexcept;
  ~NativeVideoSink();
  const std::unique_ptr<State>& state() const noexcept;

 private:
  std::unique_ptr<State> state_;
};

class NativeRtcError;
class NativePeerConnection;
struct FfiRtpByteString;
class NativeRtpSender;
class NativeRtpReceiver;
class NativeRtpSender final {
 public:
  struct State;
  explicit NativeRtpSender(std::unique_ptr<State> state) noexcept;
  ~NativeRtpSender();
  const std::unique_ptr<State>& state() const noexcept;
  webrtc::scoped_refptr<webrtc::RtpSenderInterface> sender() const noexcept;

 private:
  std::unique_ptr<State> state_;
};


class NativeRtcError;
class NativeRtpParameters;
class NativeRtpTransceiverInit;
class NativeRtpTransceiver;
bool transceiver_init_consumption_safe(const NativeRtpTransceiverInit&, bool video) noexcept;
std::unique_ptr<NativeRtpTransceiver> peer_add_transceiver_value(const NativePeerConnection&, std::int32_t, const NativeRtpTransceiverInit&, bool&, std::unique_ptr<NativeRtcError>&) noexcept;
std::unique_ptr<NativeRtpTransceiver> peer_add_video_transceiver_value(const NativePeerConnection&, const NativeVideoTrack&, const NativeRtpTransceiverInit&, bool&, std::unique_ptr<NativeRtcError>&) noexcept;
bool rtp_sender_set_parameters(const NativeRtpSender&, const NativeRtpParameters&,
                               std::uint8_t&, rust::String&) noexcept;
class NativeRtpReceiver;

class NativeRtpReceiver final {
 public:
  struct State;
  explicit NativeRtpReceiver(std::unique_ptr<State> state) noexcept;
  ~NativeRtpReceiver();
  const std::unique_ptr<State>& state() const noexcept;
  webrtc::scoped_refptr<webrtc::RtpReceiverInterface> receiver() const noexcept;

 private:
  std::unique_ptr<State> state_;
};

class NativeTransceiverList final {
 public:
  struct State;
  explicit NativeTransceiverList(std::unique_ptr<State> state) noexcept;
  ~NativeTransceiverList();
  const std::unique_ptr<State>& state() const noexcept;

 private:
  std::unique_ptr<State> state_;
};

class NativeRtpTransceiver final {
 public:
  struct State;
  explicit NativeRtpTransceiver(std::unique_ptr<State> state) noexcept;
  ~NativeRtpTransceiver();
  const std::unique_ptr<State>& state() const noexcept;

 private:
  std::unique_ptr<State> state_;
};

std::unique_ptr<NativeVideoSource> create_video_source(
    const NativePeerConnectionFactory& factory) noexcept;
bool close_video_source(const NativeVideoSource& source) noexcept;
std::uint8_t video_source_state(const NativeVideoSource& source) noexcept;
bool video_source_push_encoded_trigger(
    const NativeVideoSource& source, std::uint32_t width,
    std::uint32_t height, std::int64_t timestamp_us,
    std::int64_t token) noexcept;
bool video_source_push_frame(const NativeVideoSource&, const NativeVideoFrame&) noexcept;
std::unique_ptr<NativeVideoTrack> create_video_track(
    const NativePeerConnectionFactory& factory,
    const NativeVideoSource& source, rust::Str id) noexcept;
std::uint8_t video_track_state(const NativeVideoTrack& track) noexcept;
struct RustDecodedVideoObserver;
std::unique_ptr<NativeVideoSink> video_track_attach_sink(
    const NativeVideoTrack&, const NativePeerConnectionFactory&) noexcept;
std::unique_ptr<NativeVideoSink> video_track_attach_observed_sink(
    const NativeVideoTrack&, const NativePeerConnectionFactory&,
    rust::Box<RustDecodedVideoObserver>) noexcept;
std::unique_ptr<NativeVideoFrame> video_sink_take_frame(
    const NativeVideoSink& sink) noexcept;
std::uint64_t video_sink_dropped_frames(const NativeVideoSink& sink) noexcept;
bool close_video_sink(const NativeVideoSink& sink) noexcept;

std::unique_ptr<NativeTransceiverList> peer_transceivers(
    const NativePeerConnection& peer) noexcept;
bool rtp_sender_allows_temporal_input(const NativeRtpSender& sender) noexcept;
std::size_t transceiver_list_len(const NativeTransceiverList& list) noexcept;
std::unique_ptr<NativeRtpTransceiver> transceiver_list_at(
    const NativeTransceiverList& list, std::size_t index) noexcept;
std::unique_ptr<NativeRtpTransceiver> peer_add_video_transceiver(
    const NativePeerConnection& peer, const NativeVideoTrack& track,
    std::uint8_t direction, rust::Slice<const rust::String> rids,
    std::uint8_t& error_type, rust::String& error) noexcept;
std::unique_ptr<NativeRtpTransceiver> wrap_rtp_transceiver(
    webrtc::scoped_refptr<webrtc::RtpTransceiverInterface> transceiver) noexcept;
bool rtp_receiver_request_keyframe(
    const NativePeerConnection& peer, const NativeRtpReceiver& receiver) noexcept;
std::unique_ptr<NativeEncodedVideoSink> rtp_receiver_attach_encoded_video_sink(
    const NativePeerConnection& peer, const NativeRtpReceiver& receiver) noexcept;
struct RustEncodedVideoObserver;
std::unique_ptr<NativeEncodedVideoSink> rtp_receiver_attach_observed_encoded_video_sink(
    const NativePeerConnection&, const NativeRtpReceiver&,
    rust::Box<RustEncodedVideoObserver>) noexcept;
FfiEncodedVideoFrame encoded_video_sink_take_frame(
    const NativeEncodedVideoSink& sink) noexcept;
std::uint64_t encoded_video_sink_dropped_frames(
    const NativeEncodedVideoSink& sink) noexcept;
bool close_encoded_video_sink(const NativeEncodedVideoSink& sink) noexcept;

std::unique_ptr<NativeRtpReceiver> wrap_rtp_receiver(
    webrtc::scoped_refptr<webrtc::RtpReceiverInterface> receiver) noexcept;
std::unique_ptr<NativeRtpSender> rtp_transceiver_sender(
    const NativeRtpTransceiver& transceiver) noexcept;
std::unique_ptr<NativeRtpReceiver> rtp_transceiver_receiver(
    const NativeRtpTransceiver& transceiver) noexcept;
std::int32_t rtp_transceiver_direction_value(
    const NativeRtpTransceiver& transceiver) noexcept;
bool rtp_transceiver_current_direction_value(
    const NativeRtpTransceiver& transceiver, std::int32_t& direction) noexcept;
std::unique_ptr<NativeRtcError> rtp_transceiver_set_direction_value(
    const NativeRtpTransceiver& transceiver, std::int32_t direction,
    bool& safe) noexcept;
std::unique_ptr<NativeRtcError> rtp_transceiver_stop_standard(
    const NativeRtpTransceiver& transceiver) noexcept;
bool rtp_transceiver_stopped(
    const NativeRtpTransceiver& transceiver) noexcept;
std::int32_t rtp_transceiver_media_type(
    const NativeRtpTransceiver& transceiver) noexcept;
bool rtp_transceiver_stopping(const NativeRtpTransceiver& transceiver) noexcept;
std::unique_ptr<NativeRtcError> rtp_transceiver_set_codec_preferences_value(
    const NativeRtpTransceiver& transceiver,
    rust::Slice<const FfiRtpCodecRef> values) noexcept;
rust::Vec<FfiRtpHeaderExtension> rtp_transceiver_header_extensions(
    const NativeRtpTransceiver& transceiver, bool negotiated) noexcept;
bool rtp_transceiver_set_header_extensions(
    const NativeRtpTransceiver& transceiver,
    rust::Slice<const FfiRtpHeaderExtension> extensions,
    std::uint8_t& error_type, rust::String& error) noexcept;
bool peer_rtp_transceiver_applied_local_cname(
    const NativePeerConnection& peer, const NativeRtpTransceiver& transceiver,
    rust::Vec<std::uint8_t>& cname) noexcept;
bool rtp_transceiver_mid(const NativeRtpTransceiver& transceiver,
                         rust::String& mid) noexcept;
bool rtp_sender_same_resource(const NativeRtpSender& first, const NativeRtpSender& second) noexcept;
bool rtp_receiver_same_resource(const NativeRtpReceiver& first, const NativeRtpReceiver& second) noexcept;
bool rtp_transceiver_same_resource(const NativeRtpTransceiver& first, const NativeRtpTransceiver& second) noexcept;
std::uint32_t rtp_sender_ssrc(const NativeRtpSender& sender) noexcept;
rust::Vec<std::uint8_t> rtp_receiver_id_bytes(const NativeRtpReceiver&) noexcept;
rust::String rtp_sender_id(const NativeRtpSender& sender) noexcept;
std::unique_ptr<NativeRtcError> rtp_sender_generate_keyframe(
    const NativeRtpSender& sender, const NativePeerConnection& peer,
    rust::Slice<const FfiRtpByteString> rids) noexcept;
bool rtp_sender_set_video_track(const NativeRtpSender& sender,
                                const NativeVideoTrack& track) noexcept;
bool rtp_sender_clear_track(const NativeRtpSender& sender) noexcept;
std::int32_t rtp_receiver_media_type(const NativeRtpReceiver& receiver) noexcept;
std::unique_ptr<NativeVideoTrack> rtp_receiver_track(
    const NativeRtpReceiver& receiver) noexcept;

}  // namespace pulsebeam::webrtc_sys
