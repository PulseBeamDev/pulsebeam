use std::{
    cell::{Cell, RefCell},
    fmt,
    rc::{Rc, Weak},
};

use crate::{
    CodecError, VideoFrame, ffi,
    peer::{FactoryInner, PeerError, PeerErrorKind, PeerInner, error_kind},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum RtpTransceiverDirection {
    SendReceive = 0,
    SendOnly = 1,
    ReceiveOnly = 2,
    Inactive = 3,
}

/// Native direction of a negotiable RTP header extension.
/// `Stopped` disables advertisement without stopping the transceiver.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum RtpHeaderExtensionDirection {
    SendReceive = 0,
    SendOnly = 1,
    ReceiveOnly = 2,
    Inactive = 3,
    Stopped = 4,
}

/// Native extension capability snapshot. Only its direction is configurable.
/// Preserve the complete ordered vector when applying negotiation preferences.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RtpHeaderExtensionCapability {
    uri: String,
    preferred_id: Option<i32>,
    preferred_encrypt: bool,
    pub direction: RtpHeaderExtensionDirection,
}

impl RtpHeaderExtensionCapability {
    pub fn uri(&self) -> &str {
        &self.uri
    }
    pub fn preferred_id(&self) -> Option<i32> {
        self.preferred_id
    }
    pub fn preferred_encrypt(&self) -> bool {
        self.preferred_encrypt
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoSourceState {
    Initializing,
    Live,
    Ended,
    Muted,
}
impl VideoSourceState {
    fn from_native(value: u8) -> Self {
        match value {
            0 => Self::Initializing,
            1 => Self::Live,
            2 => Self::Ended,
            3 => Self::Muted,
            value => unreachable!("native adapter returned invalid video source state {value}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoTrackState {
    Live,
    Ended,
}

/// A platform screen identified by WebRTC's desktop capture module.
#[cfg(feature = "native")]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScreenSource {
    pub id: i64,
    pub name: String,
    /// Native display identity, including the SDK invalid-display sentinel.
    pub display_id: i64,
}

/// A window shares the desktop capturer's ID and title representation. On
/// Wayland, IDs can be portal placeholders rather than unrestricted windows.
#[cfg(feature = "native")]
pub type WindowSource = ScreenSource;

/// A window uses the same caller-paced capture and lifecycle contract.
#[cfg(feature = "native")]
pub type WindowCapture = ScreenCapture;

/// Native screen capture lifecycle. On Wayland, the selection UI is owned by
/// the desktop portal and may remain pending until the user responds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg(feature = "native")]
pub enum ScreenCaptureStatus {
    PendingSelection,
    Selected,
    Streaming,
    /// The portal reported user cancellation (which may include a denial).
    CancelledOrDenied,
    /// Upstream's generic error; missing service, denial, and capture errors
    /// cannot be distinguished through this callback.
    Failed,
    /// The Wayland portal closed an active session (not the same as `stop`).
    PortalSessionClosed,
    Closed,
}

/// Caller-paced native screen capture. Call [`Self::capture_next_frame`] to
/// request each frame, then use [`Self::source`] to attach a video track.
#[cfg(feature = "native")]
pub struct ScreenCapture {
    native: cxx::UniquePtr<ffi::NativeScreenCapture>,
    source: VideoSource,
}

#[cfg(feature = "native")]
impl ScreenCapture {
    pub(crate) fn new(
        native: cxx::UniquePtr<ffi::NativeScreenCapture>,
        source: VideoSource,
    ) -> Self {
        Self { native, source }
    }

    pub fn source(&self) -> &VideoSource {
        &self.source
    }

    /// Capture and conversion failures are accumulated by [`Self::failed_frames`].
    pub fn capture_next_frame(&self) -> Result<(), PeerError> {
        self.source.inner._factory.check_control_call()?;
        let native = self.native.as_ref().expect("validated desktop capture");
        match self.status() {
            ScreenCaptureStatus::Closed => {
                return Err(PeerError {
                    kind: PeerErrorKind::Closed,
                    message: "desktop capture is closed".into(),
                });
            }
            ScreenCaptureStatus::CancelledOrDenied => {
                return Err(PeerError {
                    kind: PeerErrorKind::Operation,
                    message: "desktop selection was cancelled or denied".into(),
                });
            }
            ScreenCaptureStatus::Failed => {
                return Err(PeerError {
                    kind: PeerErrorKind::Operation,
                    message: "desktop capture failed".into(),
                });
            }
            ScreenCaptureStatus::PortalSessionClosed => {
                return Err(PeerError {
                    kind: PeerErrorKind::Operation,
                    message: "desktop portal session closed".into(),
                });
            }
            _ => {}
        }
        if !ffi::screen_capture_next_frame(native) {
            return Err(PeerError {
                kind: PeerErrorKind::Closed,
                message: "desktop capture is closed".into(),
            });
        }
        match self.status() {
            ScreenCaptureStatus::Failed => Err(PeerError {
                kind: PeerErrorKind::Operation,
                message: "desktop capture failed".into(),
            }),
            ScreenCaptureStatus::PortalSessionClosed => Err(PeerError {
                kind: PeerErrorKind::Operation,
                message: "desktop portal session closed".into(),
            }),
            _ => Ok(()),
        }
    }

    /// Portal selection and capture state. `CancelledOrDenied`, `Failed`, and
    /// `PortalSessionClosed` are terminal; check with [`Self::failed_frames`] after requesting
    /// frames. Headless X11 selections begin in `Selected`.
    pub fn status(&self) -> ScreenCaptureStatus {
        match ffi::screen_capture_status(self.native.as_ref().expect("validated screen capture")) {
            0 => ScreenCaptureStatus::PendingSelection,
            1 => ScreenCaptureStatus::Selected,
            2 => ScreenCaptureStatus::Streaming,
            3 => ScreenCaptureStatus::CancelledOrDenied,
            4 => ScreenCaptureStatus::Failed,
            6 => ScreenCaptureStatus::PortalSessionClosed,
            _ => ScreenCaptureStatus::Closed,
        }
    }

    /// Number of failed capture callbacks or frames rejected before delivery.
    pub fn failed_frames(&self) -> u64 {
        ffi::screen_capture_failed_frames(self.native.as_ref().expect("validated screen capture"))
    }

    /// Stop capture and end the associated video source. Repeated stops succeed.
    pub fn stop(&mut self) -> Result<(), PeerError> {
        self.source.inner._factory.check_control_call()?;
        let stopped = self.native.as_ref().is_some_and(ffi::close_screen);
        let source_stopped = self.source.close().is_ok();
        (stopped && source_stopped)
            .then_some(())
            .ok_or_else(|| PeerError {
                kind: PeerErrorKind::Operation,
                message: "failed to stop desktop capture or end its video source".into(),
            })
    }
}

#[cfg(feature = "native")]
impl Drop for ScreenCapture {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Pixel layout offered by a platform capture device. Formats other than
/// I420/NV12 are converted to I420 by WebRTC before track delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg(feature = "native")]
pub enum CameraPixelFormat {
    Unknown,
    I420,
    Iyuv,
    Rgb24,
    Bgr24,
    Argb,
    Abgr,
    Rgb565,
    Yuy2,
    Yv12,
    Uyvy,
    Mjpeg,
    Bgra,
    Nv12,
    /// Unknown signed scoped-enum bits, retained without normalization.
    UnknownValue(i32),
}

#[cfg(feature = "native")]
impl CameraPixelFormat {
    pub(crate) fn from_native(value: i32) -> Self {
        match value {
            1 => Self::I420,
            2 => Self::Iyuv,
            3 => Self::Rgb24,
            4 => Self::Bgr24,
            5 => Self::Argb,
            6 => Self::Abgr,
            7 => Self::Rgb565,
            8 => Self::Yuy2,
            9 => Self::Yv12,
            10 => Self::Uyvy,
            11 => Self::Mjpeg,
            12 => Self::Bgra,
            13 => Self::Nv12,
            0 => Self::Unknown,
            value => Self::UnknownValue(value),
        }
    }
}

/// A capture format advertised by a native camera.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg(feature = "native")]
pub struct CameraFormat {
    pub width: u32,
    pub height: u32,
    pub max_fps: u32,
    pub pixel_format: CameraPixelFormat,
}

/// A native camera name and stable device identifier reported by WebRTC.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg(feature = "native")]
pub struct CameraDevice {
    pub name: String,
    pub id: String,
    pub product_id: String,
}

/// Observable camera delivery state. `Stalled` means no frame arrived within
/// the caller's timeout, not a diagnosed reason for device loss.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg(feature = "native")]
pub enum CameraCaptureStatus {
    Starting,
    Streaming,
    Stalled,
    Closed,
    Failed,
    /// Sampling would require a forbidden synchronous SDK role hop. This is
    /// not device failure; sample again from an ordinary control context.
    ControlUnavailable,
}

/// A running camera bound to a caller-owned video source. Capture stops on
/// drop; the source remains usable for a track while this handle is alive.
#[cfg(feature = "native")]
pub struct CameraCapture {
    native: cxx::UniquePtr<ffi::NativeCamera>,
    source: VideoSource,
}

#[cfg(feature = "native")]
impl CameraCapture {
    pub(crate) fn new(native: cxx::UniquePtr<ffi::NativeCamera>, source: VideoSource) -> Self {
        Self { native, source }
    }

    pub fn source(&self) -> &VideoSource {
        &self.source
    }

    /// Detect stopped delivery after `stale_after` without assuming the cause.
    /// A capture may be `Starting` until its first frame, or `Stalled` if no
    /// frame arrives in time (including after a device disappears).
    pub fn status(&self, stale_after: std::time::Duration) -> CameraCaptureStatus {
        if self.source.inner._factory.check_control_call().is_err() {
            return CameraCaptureStatus::ControlUnavailable;
        }
        let millis = stale_after.as_millis().min(u128::from(u64::MAX)) as u64;
        match ffi::camera_capture_status(self.native.as_ref().expect("validated camera"), millis) {
            0 => CameraCaptureStatus::Starting,
            1 => CameraCaptureStatus::Streaming,
            2 => CameraCaptureStatus::Stalled,
            3 => CameraCaptureStatus::Closed,
            _ => CameraCaptureStatus::Failed,
        }
    }

    /// Stop the device and end its video source. Reports a device stop failure.
    pub fn stop(&mut self) -> Result<(), PeerError> {
        self.source.inner._factory.check_control_call()?;
        let stopped = self.native.as_ref().is_some_and(ffi::close_camera);
        let source_stopped = self.source.close().is_ok();
        (stopped && source_stopped)
            .then_some(())
            .ok_or_else(|| PeerError {
                kind: PeerErrorKind::Operation,
                message: "failed to stop camera or end its video source".into(),
            })
    }
}

#[cfg(feature = "native")]
impl Drop for CameraCapture {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// A sequence-bound caller-fed video source.
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<pulsebeam_webrtc_sys::VideoSource>();
/// ```
///
/// ```compile_fail
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<pulsebeam_webrtc_sys::VideoSource>();
/// ```
pub struct VideoSource {
    inner: Rc<SourceInner>,
}

struct SourceInner {
    native: cxx::UniquePtr<ffi::NativeVideoSource>,
    _factory: Rc<FactoryInner>,
    // Input admission must not keep an attached or retired RTC graph alive.
    temporal_peers: RefCell<Vec<Weak<PeerInner>>>,
}

impl VideoSource {
    pub(crate) fn from_native(
        native: cxx::UniquePtr<ffi::NativeVideoSource>,
        factory: Rc<FactoryInner>,
    ) -> Self {
        Self {
            inner: Rc::new(SourceInner {
                native,
                _factory: factory,
                temporal_peers: RefCell::new(Vec::new()),
            }),
        }
    }

    pub(crate) fn admits_temporal_input(&self) -> bool {
        let mut allowed = true;
        self.inner.temporal_peers.borrow_mut().retain(|weak| {
            let Some(peer) = weak.upgrade().filter(|peer| !peer.closed.get()) else {
                return false;
            };
            let mut attached = false;
            for sender in peer.sender_snapshot() {
                let matches = sender.track().is_some_and(|track| {
                    track
                        .inner
                        ._source
                        .as_ref()
                        .is_some_and(|source| Rc::ptr_eq(source, &self.inner))
                });
                if matches {
                    attached = true;
                    allowed &= sender.has_negotiated_dependency_descriptor();
                }
            }
            attached
        });
        allowed
    }

    pub fn state(&self) -> VideoSourceState {
        VideoSourceState::from_native(ffi::video_source_state(self.native()))
    }

    pub fn push_frame(&self, frame: &VideoFrame) -> Result<(), CodecError> {
        if self.state() == VideoSourceState::Ended {
            return Err(CodecError::Released);
        }
        let native = frame.to_native();
        ffi::video_source_push_frame(
            self.native(),
            native.as_ref().ok_or(CodecError::InvalidFrame)?,
        )
        .then_some(())
        .ok_or(CodecError::Released)
    }

    pub fn close(&mut self) -> Result<(), CodecError> {
        ffi::close_video_source(self.native())
            .then_some(())
            .ok_or(CodecError::Released)
    }

    pub(crate) fn uses_controlled_execution(&self) -> bool {
        self.inner._factory.uses_controlled_execution()
    }

    pub(crate) fn belongs_to(&self, factory: &Rc<FactoryInner>) -> bool {
        Rc::ptr_eq(&self.inner._factory, factory)
    }

    pub(crate) fn native(&self) -> &ffi::NativeVideoSource {
        self.inner.native.as_ref().expect("validated video source")
    }
}

/// A sequence-bound local or remote video track.
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<pulsebeam_webrtc_sys::VideoTrack>();
/// ```
///
/// ```compile_fail
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<pulsebeam_webrtc_sys::VideoTrack>();
/// ```
#[derive(Clone)]
pub struct VideoTrack {
    inner: Rc<TrackInner>,
}

/// Provenance assigned only by the crate's direct encoded-input adapter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DirectEncodedVideo {
    H264,
    H264L1T3,
    H264Simulcast,
    H264SimulcastL1T3,
    Vp8,
    Vp9,
    Av1,
    H265,
}

impl DirectEncodedVideo {
    pub(crate) fn temporal(self) -> bool {
        matches!(self, Self::H264L1T3 | Self::H264SimulcastL1T3)
    }
    pub(crate) fn simulcast(self) -> bool {
        matches!(self, Self::H264Simulcast | Self::H264SimulcastL1T3)
    }
}

struct TrackInner {
    native: cxx::UniquePtr<ffi::NativeVideoTrack>,
    _factory: Option<Rc<FactoryInner>>,
    _peer: Option<Rc<PeerInner>>,
    _source: Option<Rc<SourceInner>>,
    encoded_codec: Cell<Option<DirectEncodedVideo>>,
}

impl VideoTrack {
    pub(crate) fn local(
        native: cxx::UniquePtr<ffi::NativeVideoTrack>,
        factory: Rc<FactoryInner>,
        source: &VideoSource,
    ) -> Self {
        Self {
            inner: Rc::new(TrackInner {
                native,
                _factory: Some(factory),
                _peer: None,
                _source: Some(source.inner.clone()),
                encoded_codec: Cell::new(None),
            }),
        }
    }

    fn remote(native: cxx::UniquePtr<ffi::NativeVideoTrack>, peer: Rc<PeerInner>) -> Self {
        Self {
            inner: Rc::new(TrackInner {
                native,
                _factory: None,
                _peer: Some(peer),
                _source: None,
                encoded_codec: Cell::new(None),
            }),
        }
    }

    pub fn id(&self) -> String {
        ffi::video_track_id(self.native())
    }

    pub fn kind(&self) -> String {
        ffi::video_track_kind(self.native())
    }
    fn origin_factory(&self) -> &Rc<FactoryInner> {
        self.inner
            ._factory
            .as_ref()
            .unwrap_or_else(|| &self.inner._peer.as_ref().expect("track origin")._factory)
    }

    pub fn enabled(&self) -> bool {
        ffi::video_track_enabled(self.native())
    }

    pub fn set_enabled(&self, enabled: bool) -> bool {
        ffi::video_track_set_enabled(self.native(), enabled)
    }

    pub fn state(&self) -> VideoTrackState {
        match ffi::video_track_state(self.native()) {
            0 => VideoTrackState::Live,
            1 => VideoTrackState::Ended,
            value => unreachable!("native adapter returned invalid video track state {value}"),
        }
    }

    pub fn attach_sink(&self) -> Result<VideoSink, PeerError> {
        self.attach_sink_impl(None)
    }

    /// Observe actual decoded callbacks synchronously before polling retention
    /// loss. This installs no additional sink or native sink wants. It is not
    /// presentation feedback. Callback panics are exposed by the returned sink.
    pub fn attach_sink_with_observer(
        &self,
        observer: impl crate::DecodedVideoFrameObserver,
    ) -> Result<VideoSink, PeerError> {
        let observer =
            crate::decoded_video_observer::RustDecodedVideoObserver::new(Box::new(observer));
        self.attach_sink_impl(Some(observer))
    }

    fn attach_sink_impl(
        &self,
        observer: Option<(
            Box<crate::decoded_video_observer::RustDecodedVideoObserver>,
            crate::decoded_video_observer::ObserverStatus,
        )>,
    ) -> Result<VideoSink, PeerError> {
        if self
            .inner
            ._peer
            .as_ref()
            .is_some_and(|peer| peer._factory.encoded_video_receive_only())
        {
            return Err(PeerError {
                kind: PeerErrorKind::UnsupportedOperation,
                message: "factory only receives encoded video; decoded sinks are unavailable"
                    .into(),
            });
        }
        let factory = self.origin_factory().native();
        let (native, observer_status) = if let Some((observer, status)) = observer {
            (
                ffi::video_track_attach_observed_sink(self.native(), factory, observer),
                Some(status),
            )
        } else {
            (ffi::video_track_attach_sink(self.native(), factory), None)
        };
        if native.is_null() {
            return Err(native_error("failed to attach video sink"));
        }
        Ok(VideoSink {
            native,
            observer_status,
            _track: self.inner.clone(),
        })
    }

    pub(crate) fn mark_direct_encoded(&self, codec: DirectEncodedVideo) {
        self.inner.encoded_codec.set(Some(codec));
    }

    pub(crate) fn register_encoded_sender(&self, peer: &Rc<PeerInner>) {
        if !self.is_direct_l1t3() {
            return;
        }
        if let Some(source) = &self.inner._source {
            let mut peers = source.temporal_peers.borrow_mut();
            peers.retain(|weak| weak.upgrade().is_some_and(|peer| !peer.closed.get()));
            let weak = Rc::downgrade(peer);
            if !peers.iter().any(|existing| existing.ptr_eq(&weak)) {
                peers.push(weak);
            }
        }
    }

    fn validate_direct_encoding_count(&self, count: usize) -> Result<(), PeerError> {
        let supported = if self.is_direct_simulcast() {
            count == 3
        } else {
            count <= 1
        };
        if !supported {
            return Err(PeerError {
                kind: PeerErrorKind::UnsupportedParameter,
                message: "encoded input does not match the sender's encoding layout".into(),
            });
        }
        Ok(())
    }

    pub(crate) fn is_direct_encoded(&self) -> bool {
        self.inner.encoded_codec.get().is_some()
    }

    pub(crate) fn is_direct_l1t3(&self) -> bool {
        self.inner
            .encoded_codec
            .get()
            .is_some_and(DirectEncodedVideo::temporal)
    }

    pub(crate) fn is_direct_simulcast(&self) -> bool {
        self.inner
            .encoded_codec
            .get()
            .is_some_and(DirectEncodedVideo::simulcast)
    }

    pub(crate) fn is_local_to(&self, factory: &Rc<FactoryInner>) -> bool {
        self.inner
            ._factory
            .as_ref()
            .is_some_and(|owner| Rc::ptr_eq(owner, factory))
    }

    pub(crate) fn native(&self) -> &ffi::NativeVideoTrack {
        self.inner.native.as_ref().expect("validated video track")
    }
}

/// Owned CPU frame with its recipient and wire track identity. Diagnostic
/// observation timing follows the controlled world, without advancing it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReceivedVideoFrame {
    pub peer_id: Option<u64>,
    pub track_id: String,
    pub observed_at: Option<std::time::Duration>,
    pub frame: VideoFrame,
}

fn poll_raw_video_frame(native: &ffi::NativeVideoSink) -> Option<VideoFrame> {
    VideoFrame::from_native(ffi::video_sink_take_frame(native).as_ref()?).ok()
}
/// A sequence-bound caller-polled video sink.
///
/// At most four frames and 16 MiB of I420 data are retained. When full, the
/// oldest frames are discarded; frames larger than the budget are discarded.
/// Observe cumulative intentional loss with [`Self::dropped_frames`].
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<pulsebeam_webrtc_sys::VideoSink>();
/// ```
///
/// ```compile_fail
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<pulsebeam_webrtc_sys::VideoSink>();
/// ```
pub struct VideoSink {
    observer_status: Option<crate::decoded_video_observer::ObserverStatus>,
    // Detach before releasing the exact SDK target and originating factory.
    native: cxx::UniquePtr<ffi::NativeVideoSink>,
    _track: Rc<TrackInner>,
}
impl VideoSink {
    /// True after a synchronous decoded observer panicked and was retired.
    /// Polling queue loss is separate and remains available as dropped_frames.
    pub fn observer_failed(&self) -> bool {
        self.observer_status
            .as_ref()
            .is_some_and(|status| status.failed())
    }

    fn native(&self) -> &ffi::NativeVideoSink {
        self.native.as_ref().expect("validated video sink")
    }
    pub fn dropped_frames(&self) -> u64 {
        ffi::video_sink_dropped_frames(self.native())
    }
    pub fn close(&mut self) -> Result<(), PeerError> {
        ffi::close_video_sink(self.native())
            .then_some(())
            .ok_or_else(|| native_error("failed to detach video sink"))
    }
    pub fn try_next_received_frame(&self) -> Option<ReceivedVideoFrame> {
        self.try_next_frame().map(|frame| ReceivedVideoFrame {
            peer_id: self
                ._track
                ._peer
                .as_ref()
                .and_then(|peer| peer.controlled_id),
            track_id: ffi::video_track_id(
                self._track.native.as_ref().expect("validated video track"),
            ),
            observed_at: self
                ._track
                ._peer
                .as_ref()
                .and_then(|peer| peer.controlled_time()),
            frame,
        })
    }
    pub fn try_next_frame(&self) -> Option<VideoFrame> {
        if self
            ._track
            ._peer
            .as_ref()
            .is_some_and(|peer| peer.closed.get())
        {
            return None;
        }
        if ffi::video_track_state(self._track.native.as_ref().expect("validated video track")) == 1
        {
            return None;
        }
        poll_raw_video_frame(self.native())
    }
}

/// A sequence-bound RTP sender.
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<pulsebeam_webrtc_sys::RtpSender>();
/// ```
///
/// ```compile_fail
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<pulsebeam_webrtc_sys::RtpSender>();
/// ```
pub struct RtpSender {
    native: cxx::UniquePtr<ffi::NativeRtpSender>,
    pub(crate) peer: Rc<PeerInner>,
}

/// Full owning native sender-operation errors, distinct from binding failures.
#[derive(Debug)]
pub enum RtpSenderOperationError {
    Binding(PeerError),
    Native(crate::RtcError),
}
impl From<PeerError> for RtpSenderOperationError {
    fn from(error: PeerError) -> Self {
        Self::Binding(error)
    }
}
impl std::fmt::Display for RtpSenderOperationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Binding(error) => std::fmt::Display::fmt(error, f),
            Self::Native(error) => write!(f, "native RTP sender operation failed: {error:?}"),
        }
    }
}
impl std::error::Error for RtpSenderOperationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Binding(error) => Some(error),
            Self::Native(error) => Some(error),
        }
    }
}

/// Exact pinned native media-type alternatives, including non-RTP categories.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i32)]
pub enum MediaType {
    Audio = 0,
    Video = 1,
    Data = 2,
    Unsupported = 3,
    Any = 4,
    Other(i32),
}

impl MediaType {
    pub(crate) fn from_native(value: i32) -> Self {
        match value {
            0 => Self::Audio,
            1 => Self::Video,
            2 => Self::Data,
            3 => Self::Unsupported,
            4 => Self::Any,
            value => Self::Other(value),
        }
    }
    pub(crate) fn to_native(self) -> i32 {
        match self {
            Self::Audio => 0,
            Self::Video => 1,
            Self::Data => 2,
            Self::Unsupported => 3,
            Self::Any => 4,
            Self::Other(value) => value,
        }
    }

    /// Forward native conversion for Audio/Video/Data. Unsupported and Any
    /// enter a native assertion branch and are explicitly rejected as `None`.
    pub fn native_name(self) -> Option<String> {
        let mut name = String::new();
        ffi::media_type_to_string(self.to_native(), &mut name).then_some(name)
    }
    /// SDK AbslStringify, with the same native conversion safety boundary.
    pub fn native_string(self) -> Option<String> {
        let mut valid = false;
        let text = ffi::rtp_media_type_string(self.to_native(), &mut valid);
        valid.then_some(text)
    }
}
impl crate::PeerConnection {
    pub fn transceivers(&self) -> Result<Vec<RtpTransceiver>, PeerError> {
        if self.inner.closed.get() {
            return Err(PeerError {
                kind: PeerErrorKind::Closed,
                message: "peer is closed".into(),
            });
        }
        Ok(self.inner.transceiver_snapshot().collect())
    }
}
impl PeerInner {
    fn transceiver_snapshot(self: &Rc<Self>) -> impl Iterator<Item = RtpTransceiver> {
        let list = ffi::peer_transceivers(self.native());
        (0..ffi::transceiver_list_len(&list)).map(move |index| {
            RtpTransceiver::from_native(ffi::transceiver_list_at(&list, index), self.clone())
        })
    }
    pub(crate) fn sender_snapshot(self: &Rc<Self>) -> impl Iterator<Item = RtpSender> {
        self.transceiver_snapshot()
            .map(|transceiver| transceiver.sender())
    }
}

impl RtpSender {
    /// Complete native initial encoding values, copied through the signaling
    /// proxy. Their SDK fields/optionality and comparison are not a partial DTO.
    pub fn init_send_encodings(&self) -> Vec<crate::RtpEncodingParameters> {
        let list = ffi::rtp_sender_initial_encodings(self.native());
        let list = list.as_ref().unwrap();
        (0..ffi::rtp_encoding_list_len(list))
            .map(|index| {
                crate::RtpEncodingParameters::from_native(ffi::rtp_encoding_list_get(list, index))
            })
            .collect()
    }

    /// Primary native SSRC; zero preserves the native not-yet-determined value.
    pub fn ssrc(&self) -> u32 {
        ffi::rtp_sender_ssrc(self.native())
    }

    pub fn media_type(&self) -> MediaType {
        MediaType::from_native(ffi::rtp_sender_media_type(self.native()))
    }

    pub(crate) fn resource_key(&self) -> usize {
        ffi::rtp_sender_identity(self.native())
    }

    /// Actual SDK interface identity, independent of a track/protocol ID.
    pub fn same_resource(&self, other: &Self) -> bool {
        ffi::rtp_sender_same_resource(self.native(), other.native())
    }

    pub fn id(&self) -> String {
        ffi::rtp_sender_id(self.native())
    }
    pub fn id_bytes(&self) -> Vec<u8> {
        ffi::rtp_sender_id_bytes(self.native())
    }

    pub fn track(&self) -> Option<VideoTrack> {
        let native = ffi::rtp_sender_track(self.native());
        if native.is_null() {
            return None;
        }
        self.peer
            .sender_tracks
            .borrow()
            .get(&self.resource_key())
            .map(|lease| lease.track.clone())
            .or_else(|| Some(VideoTrack::remote(native, self.peer.clone())))
    }

    fn validate_video_replacement(&self, track: &VideoTrack) -> Result<(), PeerError> {
        if !track.is_local_to(&self.peer._factory) || track.state() != VideoTrackState::Live {
            return Err(PeerError {
                kind: PeerErrorKind::InvalidParameter,
                message: "sender replacement requires a live track from the same factory".into(),
            });
        }
        if track.is_direct_encoded() {
            track.validate_direct_encoding_count(ffi::rtp_parameters_encodings_len(
                self.get_parameters().native(),
            ))?;
        }
        Ok(())
    }

    /// Replace or detach this sender's local video track without replacing the
    /// sender or its negotiated transceiver. Only tracks from the same factory
    /// are accepted. Renegotiate if the remote track identity must change.
    pub fn set_track(&self, track: Option<&VideoTrack>) -> Result<(), PeerError> {
        if self.peer.closed.get() {
            return Err(PeerError {
                kind: PeerErrorKind::Closed,
                message: "peer is closed".into(),
            });
        }
        if let Some(track) = track {
            self.validate_video_replacement(track)?;
        }
        let accepted = match track {
            Some(track) => ffi::rtp_sender_set_video_track(self.native(), track.native()),
            None => ffi::rtp_sender_clear_track(self.native()),
        };
        if !accepted {
            return Err(PeerError {
                kind: PeerErrorKind::InvalidState,
                message: "sender rejected the video track change".into(),
            });
        }
        let mut retained = self.peer.sender_tracks.borrow_mut();
        match track {
            Some(track) => {
                retained.insert(
                    self.resource_key(),
                    crate::peer::SenderTrackLease::new(self, track.clone()),
                );
            }
            None => {
                retained.remove(&self.resource_key());
            }
        }
        drop(retained);
        if let Some(track) = track {
            track.register_encoded_sender(&self.peer);
        }
        Ok(())
    }

    /// Invoke the actual SDK GenerateKeyFrame with full RID byte strings and
    /// owning native errors. Audio preserves native UnsupportedOperation;
    /// stopped/unconfigured video preserves the SDK's successful no-op before
    /// RID validation. Success is not proof that an encoder produced a frame.
    pub fn generate_keyframe(&self, rids: &[Vec<u8>]) -> Result<(), RtpSenderOperationError> {
        let rids: Vec<_> = rids
            .iter()
            .map(|rid| ffi::FfiRtpByteString { bytes: rid.clone() })
            .collect();
        let native = ffi::rtp_sender_generate_keyframe(self.native(), self.peer.native(), &rids);
        if native.is_null() {
            return Err(PeerError {
                kind: PeerErrorKind::InvalidState,
                message: "sender peer is unavailable".into(),
            }
            .into());
        }
        let error = crate::RtcError::from_native(native);
        if error.is_ok() {
            Ok(())
        } else {
            Err(RtpSenderOperationError::Native(error))
        }
    }

    pub(crate) fn has_negotiated_dependency_descriptor(&self) -> bool {
        ffi::rtp_sender_sends_dependency_descriptor(self.native())
    }

    /// Complete owned SDK GetParameters snapshot, via the signaling proxy.
    /// Every call starts a new SDK transaction and invalidates previous snapshots
    /// for SetParameters. Children retain no sender/factory origin.
    pub fn get_parameters(&self) -> crate::RtpParameters {
        crate::RtpParameters::from_native(ffi::rtp_sender_parameters_value(self.native()))
    }

    fn admit_parameter_value(&self, parameters: &crate::RtpParameters) -> Result<(), PeerError> {
        let fail = |kind, message: &str| PeerError {
            kind,
            message: message.into(),
        };
        if self.peer.closed.get() {
            return Err(fail(PeerErrorKind::Closed, "peer is closed"));
        }
        if let Some(track) = self.track().filter(|track| track.is_direct_encoded()) {
            let encodings = parameters.encodings();
            let simulcast = track.is_direct_simulcast();
            let temporal = track.is_direct_l1t3();
            track.validate_direct_encoding_count(encodings.len())?;
            for encoding in encodings {
                let mode = encoding.scalability_mode_bytes();
                if mode
                    .as_deref()
                    .is_some_and(|mode| !(temporal && mode == b"L1T3"))
                    || (!simulcast
                        && (encoding.scale_resolution_down_to().is_some()
                            || encoding
                                .scale_resolution_down_by()
                                .is_some_and(|scale| scale != 1.0)))
                    || encoding
                        .num_temporal_layers()
                        .is_some_and(|layers| layers != if temporal { 3 } else { 1 })
                {
                    return Err(fail(
                        PeerErrorKind::UnsupportedParameter,
                        "parameters are unsupported by the direct encoded source profile",
                    ));
                }
                if mode.as_deref() == Some(b"L1T3") && !self.has_negotiated_dependency_descriptor()
                {
                    return Err(fail(
                        PeerErrorKind::UnsupportedParameter,
                        "direct L1T3 requires negotiated native dependency descriptors",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn set_parameters(&self, parameters: &crate::RtpParameters) -> Result<(), PeerError> {
        self.admit_parameter_value(parameters)?;
        let mut error_type = 0;
        let mut message = String::new();
        ffi::rtp_sender_set_parameters(
            self.native(),
            parameters.native(),
            &mut error_type,
            &mut message,
        )
        .then_some(())
        .ok_or_else(|| PeerError {
            kind: error_kind(error_type),
            message,
        })
    }
    pub(crate) fn native(&self) -> &ffi::NativeRtpSender {
        self.native.as_ref().expect("validated RTP sender")
    }
}

/// A sequence-bound RTP receiver.
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<pulsebeam_webrtc_sys::RtpReceiver>();
/// ```
///
/// ```compile_fail
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<pulsebeam_webrtc_sys::RtpReceiver>();
/// ```
pub struct RtpReceiver {
    native: cxx::UniquePtr<ffi::NativeRtpReceiver>,
    pub(crate) peer: Rc<PeerInner>,
}

impl fmt::Debug for RtpReceiver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RtpReceiver")
            .field("id", &self.id())
            .finish()
    }
}

/// A binding lifecycle failure or an unsafe receiver-delay consumption.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RtpReceiverOperationError {
    Binding(PeerError),
    /// Native jitter-delay conversion CHECKs when the cached delay is NaN.
    UnsafeDelayNaN,
}
impl fmt::Display for RtpReceiverOperationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Binding(error) => error.fmt(f),
            Self::UnsafeDelayNaN => {
                f.write_str("native jitter-buffer delay conversion cannot consume NaN")
            }
        }
    }
}
impl std::error::Error for RtpReceiverOperationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Binding(error) => Some(error),
            Self::UnsafeDelayNaN => None,
        }
    }
}
impl From<PeerError> for RtpReceiverOperationError {
    fn from(error: PeerError) -> Self {
        Self::Binding(error)
    }
}

impl RtpReceiver {
    pub fn same_resource(&self, other: &Self) -> bool {
        ffi::rtp_receiver_same_resource(self.native(), other.native())
    }

    /// Sets the native minimum playout delay in seconds. None restores the
    /// native default; Some(0.0) remains an explicit zero. The SDK performs its
    /// own saturation and 0..=10000-ms clamping, including for infinities and
    /// negative values. Only NaN, which triggers a native CHECK, is rejected
    /// before it can be cached for later stream start.
    pub fn set_jitter_buffer_minimum_delay(
        &self,
        seconds: Option<f64>,
    ) -> Result<(), RtpReceiverOperationError> {
        ffi::rtp_receiver_set_jitter_buffer_minimum_delay(
            self.native(),
            seconds.is_some(),
            seconds.unwrap_or(0.0),
        )
        .then_some(())
        .ok_or(RtpReceiverOperationError::UnsafeDelayNaN)
    }

    pub(crate) fn from_native(
        native: cxx::UniquePtr<ffi::NativeRtpReceiver>,
        peer: Rc<PeerInner>,
    ) -> Self {
        Self { native, peer }
    }

    pub fn id(&self) -> String {
        ffi::rtp_receiver_id(self.native())
    }
    pub fn id_bytes(&self) -> Vec<u8> {
        ffi::rtp_receiver_id_bytes(self.native())
    }

    pub fn media_type(&self) -> MediaType {
        MediaType::from_native(ffi::rtp_receiver_media_type(self.native()))
    }

    pub fn track(&self) -> Option<VideoTrack> {
        let native = ffi::rtp_receiver_track(self.native());
        (!native.is_null()).then(|| VideoTrack::remote(native, self.peer.clone()))
    }

    /// Owning native audio track, distinct from the video-only `track` view.
    pub fn audio_track(&self) -> Option<crate::AudioTrack> {
        let native = ffi::rtp_receiver_audio_track(self.peer.native(), self.native());
        (!native.is_null()).then(|| crate::AudioTrack::received(native, self.peer.clone()))
    }

    /// Attach a bounded decoded PCM sink to a receiver on this peer.
    /// Only one audio sink may be active; close it before selecting either mode
    /// again. Closing an encoded sink restores the native decoder first.
    pub fn attach_audio_sink(&self) -> Result<crate::AudioSink, PeerError> {
        if self.peer.closed.get() {
            return Err(PeerError {
                kind: PeerErrorKind::Closed,
                message: "peer is closed".into(),
            });
        }
        let native = ffi::rtp_receiver_attach_audio_sink(self.peer.native(), self.native());
        if native.is_null() {
            return Err(PeerError {
                kind: PeerErrorKind::InvalidState,
                message: "receiver is foreign, ended, not audio, or already has an audio sink"
                    .into(),
            });
        }
        Ok(crate::AudioSink::from_native(
            native,
            self.peer.clone(),
            self.id(),
        ))
    }

    /// Receive encoded Opus without decoding. Select this instead of a decoded
    /// audio sink before media arrives. Only one audio sink may be active.
    /// Closing permits reattachment or an explicit mode change, but restores
    /// native decoding in the interval. For opaque packets, stop reception
    /// before closing and resume only after attaching another encoded sink.
    pub fn attach_encoded_audio_sink(&self) -> Result<crate::EncodedAudioSink, PeerError> {
        if self.peer.closed.get() {
            return Err(PeerError {
                kind: PeerErrorKind::Closed,
                message: "peer is closed".into(),
            });
        }
        let native = ffi::rtp_receiver_attach_encoded_audio_sink(self.peer.native(), self.native());
        if native.is_null() {
            return Err(PeerError {
                kind: PeerErrorKind::InvalidState,
                message:
                    "receiver is foreign, not negotiated for Opus, or already has an audio sink"
                        .into(),
            });
        }
        Ok(crate::EncodedAudioSink::from_native(
            native,
            self.peer.clone(),
        ))
    }

    /// Request a fresh remote video keyframe through the negotiated receiver.
    /// Success means the request was submitted, not that the sender delivered
    /// a frame. A foreign, ended or non-video receiver is rejected.
    pub fn request_keyframe(&self) -> Result<(), PeerError> {
        if self.peer.closed.get() {
            return Err(PeerError {
                kind: PeerErrorKind::Closed,
                message: "peer is closed".into(),
            });
        }
        ffi::rtp_receiver_request_keyframe(self.peer.native(), self.native())
            .then_some(())
            .ok_or_else(|| PeerError {
                kind: PeerErrorKind::InvalidState,
                message: "receiver is foreign, ended or not a remote video receiver".into(),
            })
    }

    /// Consume depacketized encoded video before decoding. Only one sink can
    /// ever be attached to each receiver during a peer's lifetime. Closing
    /// the sink restores pass-through decoding; it cannot be reattached.
    pub fn attach_encoded_sink(&self) -> Result<EncodedVideoSink, PeerError> {
        self.attach_encoded_sink_with_ordering(false, None)
    }

    /// Observe encoded video after native reference finding and frame-buffer
    /// ordering. Original frames continue to the configured decoder; this sink
    /// does not suppress decoding or manufacture decoded pixels. A decoder
    /// accepting the negotiated format is required. The same receiver-lifetime
    /// attachment limit applies across both encoded sink modes.
    pub fn attach_ordered_encoded_sink(&self) -> Result<EncodedVideoSink, PeerError> {
        self.attach_encoded_sink_with_ordering(true, None)
    }

    /// Observe native ordered encoded callbacks before independent polling
    /// retention. The configured decoder still receives the original frames.
    pub fn attach_ordered_encoded_sink_with_observer(
        &self,
        observer: impl crate::EncodedVideoFrameObserver,
    ) -> Result<EncodedVideoSink, PeerError> {
        let observer =
            crate::encoded_video_observer::RustEncodedVideoObserver::new(Box::new(observer));
        self.attach_encoded_sink_with_ordering(true, Some(observer))
    }

    fn attach_encoded_sink_with_ordering(
        &self,
        ordered: bool,
        observer: Option<(
            Box<crate::encoded_video_observer::RustEncodedVideoObserver>,
            crate::encoded_video_observer::ObserverStatus,
        )>,
    ) -> Result<EncodedVideoSink, PeerError> {
        if self.peer.closed.get() {
            return Err(PeerError {
                kind: PeerErrorKind::Closed,
                message: "peer is closed".into(),
            });
        }
        let (native, observer_status) = if let Some((observer, status)) = observer {
            (
                ffi::rtp_receiver_attach_observed_encoded_video_sink(
                    self.peer.native(),
                    self.native(),
                    observer,
                ),
                Some(status),
            )
        } else {
            (
                ffi::rtp_receiver_attach_encoded_video_sink(
                    self.peer.native(),
                    self.native(),
                    ordered,
                ),
                None,
            )
        };
        if native.is_null() {
            return Err(PeerError {
                kind: PeerErrorKind::InvalidState,
                message: "receiver is foreign or already has an encoded sink".into(),
            });
        }
        Ok(EncodedVideoSink {
            native,
            observer_status,
            _peer: self.peer.clone(),
        })
    }

    pub(crate) fn native(&self) -> &ffi::NativeRtpReceiver {
        self.native.as_ref().expect("validated RTP receiver")
    }
}

/// An encoded access unit after RTP reassembly. Ordered observation is released
/// at native decode scheduling; raw interception precedes reference finding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncodedReceivedVideoFrame {
    pub data: Vec<u8>,
    pub mime_type: String,
    pub rtp_timestamp: u32,
    pub ssrc: u32,
    pub payload_type: u8,
    pub key_frame: bool,
    pub rid: Option<String>,
    /// Remote capture clock microseconds, when the absolute capture-time
    /// header extension provides it. Not a local wall-clock timestamp.
    /// Native infinity sentinels are preserved as i64::MIN/i64::MAX.
    pub capture_time_us: Option<i64>,
    /// Local receive clock microseconds when supplied by upstream.
    /// Native infinity sentinels are preserved as i64::MIN/i64::MAX.
    pub receive_time_us: Option<i64>,
    /// Dependency descriptor frame id, if present for this access unit.
    pub frame_id: Option<i64>,
    pub spatial_index: Option<i32>,
    pub temporal_index: Option<i32>,
    pub dependencies: Vec<i64>,
    pub decode_target_indications: Vec<DecodeTargetIndication>,
}
/// Decode target indication from the negotiated dependency descriptor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeTargetIndication {
    NotPresent,
    Discardable,
    Switch,
    Required,
}

/// A bounded receive-only queue, exclusive to one receiver. A full queue
/// discards the oldest frame. A frame too large for the 4 MiB cap is dropped.
/// Raw interception suppresses decoding; ordered observation leaves it active.
pub struct EncodedVideoSink {
    native: cxx::UniquePtr<ffi::NativeEncodedVideoSink>,
    observer_status: Option<crate::encoded_video_observer::ObserverStatus>,
    _peer: Rc<PeerInner>,
}

impl EncodedReceivedVideoFrame {
    pub(crate) fn from_native(frame: ffi::FfiEncodedVideoFrame) -> Option<Self> {
        frame.available.then_some(Self {
            data: frame.data,
            mime_type: frame.mime_type,
            rtp_timestamp: frame.rtp_timestamp,
            ssrc: frame.ssrc,
            payload_type: frame.payload_type,
            key_frame: frame.key_frame,
            rid: frame.has_rid.then_some(frame.rid),
            capture_time_us: frame.has_capture_time.then_some(frame.capture_time_us),
            receive_time_us: frame.has_receive_time.then_some(frame.receive_time_us),
            frame_id: frame.has_frame_id.then_some(frame.frame_id),
            spatial_index: frame.has_frame_id.then_some(frame.spatial_index),
            temporal_index: frame.has_frame_id.then_some(frame.temporal_index),
            dependencies: frame.dependencies,
            decode_target_indications: frame
                .decode_target_indications
                .into_iter()
                .map(|value| match value {
                    0 => DecodeTargetIndication::NotPresent,
                    1 => DecodeTargetIndication::Discardable,
                    2 => DecodeTargetIndication::Switch,
                    3 => DecodeTargetIndication::Required,
                    _ => unreachable!("upstream emitted invalid decode target indication"),
                })
                .collect(),
        })
    }
}

impl EncodedVideoSink {
    pub fn try_next_frame(&self) -> Option<EncodedReceivedVideoFrame> {
        EncodedReceivedVideoFrame::from_native(ffi::encoded_video_sink_take_frame(
            self.native.as_ref().expect("validated sink"),
        ))
    }

    /// True after a synchronous encoded observer panicked and was retired.
    pub fn observer_failed(&self) -> bool {
        self.observer_status
            .as_ref()
            .is_some_and(|status| status.failed())
    }

    /// Saturating count of dropped access units, including oversize frames.
    pub fn dropped_frames(&self) -> u64 {
        ffi::encoded_video_sink_dropped_frames(self.native.as_ref().expect("validated sink"))
    }

    pub fn close(&mut self) {
        ffi::close_encoded_video_sink(self.native.as_ref().expect("validated sink"));
    }
}

/// A sequence-bound RTP transceiver.
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<pulsebeam_webrtc_sys::RtpTransceiver>();
/// ```
///
/// ```compile_fail
/// fn assert_sync<T: Sync>() {}
/// assert_sync::<pulsebeam_webrtc_sys::RtpTransceiver>();
/// ```
pub struct RtpTransceiver {
    native: cxx::UniquePtr<ffi::NativeRtpTransceiver>,
    peer: Rc<PeerInner>,
}

impl fmt::Debug for RtpTransceiver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RtpTransceiver")
            .field("direction", &self.direction_value())
            .field("current_direction", &self.current_direction_value())
            .field("stopped", &self.stopped())
            .finish()
    }
}

impl RtpTransceiver {
    pub fn same_resource(&self, other: &Self) -> bool {
        ffi::rtp_transceiver_same_resource(self.native(), other.native())
    }

    pub(crate) fn from_native(
        native: cxx::UniquePtr<ffi::NativeRtpTransceiver>,
        peer: Rc<PeerInner>,
    ) -> Self {
        Self { native, peer }
    }

    pub fn sender(&self) -> RtpSender {
        RtpSender {
            native: ffi::rtp_transceiver_sender(self.native()),
            peer: self.peer.clone(),
        }
    }

    pub fn receiver(&self) -> RtpReceiver {
        RtpReceiver::from_native(
            ffi::rtp_transceiver_receiver(self.native()),
            self.peer.clone(),
        )
    }

    pub fn media_type(&self) -> MediaType {
        MediaType::from_native(ffi::rtp_transceiver_media_type(self.native()))
    }

    pub fn stopping(&self) -> bool {
        ffi::rtp_transceiver_stopping(self.native())
    }

    pub fn receptive(&self) -> bool {
        ffi::rtp_transceiver_receptive(self.native())
    }

    /// Public SDK Chromium-oriented fired-direction metadata, without
    /// conflating absence with any raw signed enum value.
    pub fn fired_direction(&self) -> Option<crate::RtpTransceiverDirectionValue> {
        let mut raw = 0;
        ffi::rtp_transceiver_fired_direction(self.native(), &mut raw)
            .then(|| crate::RtpTransceiverDirectionValue::from_raw(raw))
    }

    /// Full signed SDK direction metadata, including Stopped and unknown values.
    /// This does not change the closed legacy set_direction consumer contract.
    pub fn direction_value(&self) -> crate::RtpTransceiverDirectionValue {
        crate::RtpTransceiverDirectionValue::from_raw(ffi::rtp_transceiver_direction_value(
            self.native(),
        ))
    }

    /// Exact SDK optional current direction. Native absence is separate from
    /// every raw enum value, including -1; no narrowed integer sentinel is used.
    pub fn current_direction_value(&self) -> Option<crate::RtpTransceiverDirectionValue> {
        let mut raw = 0;
        ffi::rtp_transceiver_current_direction_value(self.native(), &mut raw)
            .then(|| crate::RtpTransceiverDirectionValue::from_raw(raw))
    }

    /// Call SDK SetDirectionWithError with full known enum values and retain
    /// its owning error. Stopped is forwarded for native policy rejection.
    /// Unknown raw directions remain metadata, but are rejected here because
    /// later native offer codec selection CHECKs after the SDK accepts them.
    pub fn set_direction_value(
        &self,
        direction: crate::RtpTransceiverDirectionValue,
    ) -> Result<(), crate::RtpTransceiverOperationError> {
        self.check_capability_peer_open()
            .map_err(crate::RtpTransceiverOperationError::Binding)?;
        let mut safe = false;
        let native =
            ffi::rtp_transceiver_set_direction_value(self.native(), direction.raw(), &mut safe);
        if !safe {
            return Err(crate::RtpTransceiverOperationError::UnsafeDirection(
                direction.raw(),
            ));
        }
        Self::capability_install_result(native)
    }
    /// The public synchronous SDK stop operation, preserving native RTCError
    /// and idempotent already-stopping behavior. This is not StopInternal.
    pub fn stop_standard(&self) -> Result<(), crate::RtpTransceiverOperationError> {
        self.check_capability_peer_open()
            .map_err(crate::RtpTransceiverOperationError::Binding)?;
        Self::capability_install_result(ffi::rtp_transceiver_stop_standard(self.native()))
    }

    /// Legacy four-state convenience direction.
    pub fn direction(&self) -> RtpTransceiverDirection {
        direction(ffi::rtp_transceiver_direction(self.native()))
    }

    /// Legacy narrowed direction metadata. Use current_direction_value for the
    /// complete native enum and explicit optional presence.
    pub fn current_direction(&self) -> Option<RtpTransceiverDirection> {
        u8::try_from(ffi::rtp_transceiver_current_direction(self.native()))
            .ok()
            .map(direction)
    }

    pub fn stopped(&self) -> bool {
        ffi::rtp_transceiver_stopped(self.native())
    }

    /// Pass complete codec values to the SDK, including all inherited metadata.
    /// Empty clears the override. SDK validation and deduplication are retained;
    /// this does not substitute sender-factory capabilities by name/parameters.
    /// SDK failures retain their complete owning RTCError.
    pub fn set_rtp_codec_preferences<'a>(
        &self,
        codecs: impl IntoIterator<Item = &'a crate::RtpCodecCapability>,
    ) -> Result<(), crate::RtpCapabilityInstallError> {
        self.check_capability_peer_open()
            .map_err(crate::RtpCapabilityInstallError::Binding)?;
        let values: Vec<_> = codecs
            .into_iter()
            .map(crate::RtpCodecCapability::as_ref)
            .collect();
        Self::capability_install_result(ffi::rtp_transceiver_set_codec_preferences_value(
            self.native(),
            &values,
        ))
    }

    fn capability_install_result(
        native: cxx::UniquePtr<ffi::NativeRtcError>,
    ) -> Result<(), crate::RtpCapabilityInstallError> {
        let error = crate::RtcError::from_native(native);
        if error.is_ok() {
            Ok(())
        } else {
            Err(crate::RtpCapabilityInstallError::Native(error))
        }
    }

    fn check_capability_peer_open(&self) -> Result<(), PeerError> {
        if self.peer.closed.get() {
            Err(PeerError {
                kind: PeerErrorKind::Closed,
                message: "peer is closed".into(),
            })
        } else {
            Ok(())
        }
    }

    /// Legacy configured extension DTO for the next SDP negotiation.
    pub fn header_extensions_to_negotiate(
        &self,
    ) -> Result<Vec<RtpHeaderExtensionCapability>, PeerError> {
        self.header_extensions(false)
    }

    /// Native negotiated extension snapshot. Entries marked `Stopped` are not
    /// negotiated. Before negotiation the native snapshot may contain stopped
    /// entries rather than an empty vector.
    pub fn negotiated_header_extensions(
        &self,
    ) -> Result<Vec<RtpHeaderExtensionCapability>, PeerError> {
        self.header_extensions(true)
    }

    fn header_extensions(
        &self,
        negotiated: bool,
    ) -> Result<Vec<RtpHeaderExtensionCapability>, PeerError> {
        if self.peer.closed.get() {
            return Err(PeerError {
                kind: PeerErrorKind::Closed,
                message: "peer is closed".into(),
            });
        }
        ffi::rtp_transceiver_header_extensions(self.native(), negotiated)
            .into_iter()
            .map(|value| {
                let direction = match value.direction {
                    0 => RtpHeaderExtensionDirection::SendReceive,
                    1 => RtpHeaderExtensionDirection::SendOnly,
                    2 => RtpHeaderExtensionDirection::ReceiveOnly,
                    3 => RtpHeaderExtensionDirection::Inactive,
                    4 => RtpHeaderExtensionDirection::Stopped,
                    _ => {
                        return Err(PeerError {
                            kind: PeerErrorKind::Internal,
                            message: "unknown native extension direction".into(),
                        });
                    }
                };
                Ok(RtpHeaderExtensionCapability {
                    uri: value.uri,
                    preferred_id: (value.preferred_id >= 0).then_some(value.preferred_id),
                    preferred_encrypt: value.preferred_encrypt,
                    direction,
                })
            })
            .collect()
    }

    /// Apply directions to the full ordered snapshot returned by
    /// [`Self::header_extensions_to_negotiate`]. Native validation checks the
    /// list and mandatory extensions. IDs and encryption remain native-owned.
    /// This changes the next negotiation, not already negotiated transport.
    pub fn set_header_extensions_to_negotiate(
        &self,
        extensions: &[RtpHeaderExtensionCapability],
    ) -> Result<(), PeerError> {
        if self.peer.closed.get() {
            return Err(PeerError {
                kind: PeerErrorKind::Closed,
                message: "peer is closed".into(),
            });
        }
        let extensions: Vec<_> = extensions
            .iter()
            .map(|value| ffi::FfiRtpHeaderExtension {
                uri: value.uri.clone(),
                preferred_id: value.preferred_id.unwrap_or(-1),
                preferred_encrypt: value.preferred_encrypt,
                direction: value.direction as u8,
            })
            .collect();
        let mut kind = 0;
        let mut error = String::new();
        if ffi::rtp_transceiver_set_header_extensions(
            self.native(),
            &extensions,
            &mut kind,
            &mut error,
        ) {
            Ok(())
        } else {
            Err(PeerError {
                kind: error_kind(kind),
                message: error,
            })
        }
    }

    /// The negotiated media ID, absent before negotiation or after rollback.
    pub fn mid(&self) -> Option<String> {
        let mut mid = String::new();
        ffi::rtp_transceiver_mid(self.native(), &mut mid).then_some(mid)
    }

    /// CNAME from this transceiver's currently applied native local description.
    /// RID-only SDP may omit it. This does not start a GetParameters transaction.
    pub fn applied_local_cname_bytes(&self) -> Option<Vec<u8>> {
        if self.peer.closed.get() {
            return None;
        }
        let mut cname = Vec::new();
        ffi::peer_rtp_transceiver_applied_local_cname(self.peer.native(), self.native(), &mut cname)
            .then_some(cname)
    }

    /// Start standard transceiver stopping; negotiate again to complete it.
    pub fn stop(&self) -> Result<(), PeerError> {
        if self.peer.closed.get() {
            return Err(PeerError {
                kind: PeerErrorKind::Closed,
                message: "peer is closed".into(),
            });
        }
        let mut error_type = 0;
        let mut message = String::new();
        ffi::rtp_transceiver_stop(self.native(), &mut error_type, &mut message)
            .then_some(())
            .ok_or_else(|| PeerError {
                kind: error_kind(error_type),
                message,
            })
    }

    pub fn set_direction(&self, direction: RtpTransceiverDirection) -> Result<(), PeerError> {
        let mut error_type = 0;
        let mut message = String::new();
        ffi::rtp_transceiver_set_direction(
            self.native(),
            direction as u8,
            &mut error_type,
            &mut message,
        )
        .then_some(())
        .ok_or_else(|| PeerError {
            kind: error_kind(error_type),
            message,
        })
    }

    fn native(&self) -> &ffi::NativeRtpTransceiver {
        self.native.as_ref().expect("validated RTP transceiver")
    }
}

fn direction(value: u8) -> RtpTransceiverDirection {
    match value {
        0 => RtpTransceiverDirection::SendReceive,
        1 => RtpTransceiverDirection::SendOnly,
        2 => RtpTransceiverDirection::ReceiveOnly,
        3 => RtpTransceiverDirection::Inactive,
        _ => unreachable!("native adapter returned an invalid RTP direction"),
    }
}

fn native_error(message: &str) -> PeerError {
    PeerError {
        kind: crate::PeerErrorKind::NativeConstruction,
        message: message.into(),
    }
}

#[cfg(test)]
mod allocation_tests {
    use crate::ffi;

    #[test]
    fn raw_source_preflight_matches_the_pinned_i420_allocator_int_bound() {
        let limit = i32::MAX as u32;
        // Exercise the actual helper called before I420Buffer::Create, without
        // allocating multi-gigabyte fixtures or entering a native CHECK.
        for (width, height) in [
            (0, 1),
            (1, 0),
            (1, 1),
            (2, 2),
            (3, 3),
            (17, 9),
            (1, limit / 2),
            (1, limit / 2 + 1),
            (limit / 2, 1),
            (limit / 2 + 1, 1),
            (2, limit / 3),
            (2, limit / 3 + 1),
            (limit / 3, 2),
            (limit / 3 + 1, 2),
            (65536, 65536),
            (limit, 1),
            (1, limit),
            (limit, limit),
            (limit + 1, 1),
            (u32::MAX, u32::MAX),
        ] {
            let (w, h) = (u128::from(width), u128::from(height));
            let size = w * h + 2 * w.div_ceil(2) * h.div_ceil(2);
            let expected = if width != 0
                && height != 0
                && width <= limit
                && height <= limit
                && size <= u128::from(limit)
            {
                size as usize
            } else {
                0
            };
            assert_eq!(
                ffi::video_source_i420_allocation_size(width, height),
                expected,
                "{width}x{height}"
            );
        }
        assert_eq!(
            ffi::video_source_i420_allocation_size(1, limit / 2),
            limit as usize
        );
        assert_eq!(
            ffi::video_source_i420_allocation_size(2, limit / 3),
            limit as usize - 1
        );
    }
}
