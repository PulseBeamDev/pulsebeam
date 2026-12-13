//! Owning callback implementations for actual selected native video products.
use crate::provider_panic::catch_provider as catch_unwind;
use crate::{RawVideoFrame, ffi};
use std::{
    fmt,
    panic::AssertUnwindSafe,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

/// Callback methods can run on SDK roles. Do not synchronously wait for or
/// reenter the owning decoder/actor. Frames are owning SDK value copies and
/// mutations are copied back to the actual native callback argument.
pub trait DecodedImageCallbackProvider: Send + Sync + 'static {
    fn decoded(&self, frame: &mut RawVideoFrame) -> i32;
    /// Native base default ignores this argument and calls the basic overload.
    fn decoded_with_time(&self, frame: &mut RawVideoFrame, _decode_time_ms: i64) -> i32 {
        self.decoded(frame)
    }
    /// Native base default forwards absent time as -1 to the int64 overload;
    /// this overload is void and does not invent a result for the SDK caller.
    fn decoded_with_metadata(
        &self,
        frame: &mut RawVideoFrame,
        decode_time_ms: Option<i32>,
        _qp: Option<u8>,
    ) {
        let _ = self.decoded_with_time(frame, decode_time_ms.map_or(-1, i64::from));
    }
}
/// Counter-only evidence, including bridge-owned final userdata destruction.
/// The observer never keeps callback userdata or a native decoder alive.
#[derive(Clone, Default)]
pub struct VideoCodecCallbackFailureObserver(Arc<AtomicU64>);
impl VideoCodecCallbackFailureObserver {
    pub fn callback_panics(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
    fn record(&self) {
        let _ = self
            .0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_add(1))
            });
    }
}
impl fmt::Debug for VideoCodecCallbackFailureObserver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoCodecCallbackFailureObserver")
            .field("callback_panics", &self.callback_panics())
            .finish()
    }
}
/// A real native DecodedImageCallback implementation with owning Rust userdata.
/// Installed products retain it independently of the caller's outer handle.
pub struct DecodedImageCallbackSink {
    native: cxx::UniquePtr<ffi::NativeDecodedImageSink>,
    failures: VideoCodecCallbackFailureObserver,
}
// SAFETY: shared immutable native implementation holds a Send+Sync provider.
// Every invocation owns its frame copy; no codec pointer or mutable frame alias
// is stored in this callback resource. Final userdata destruction is contained.
unsafe impl Send for DecodedImageCallbackSink {}
unsafe impl Sync for DecodedImageCallbackSink {}
impl Clone for DecodedImageCallbackSink {
    fn clone(&self) -> Self {
        Self {
            native: ffi::decoded_sink_clone(self.native()),
            failures: self.failures.clone(),
        }
    }
}
impl fmt::Debug for DecodedImageCallbackSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedImageCallbackSink")
            .field("failures", &self.failures)
            .finish_non_exhaustive()
    }
}
impl DecodedImageCallbackSink {
    pub fn new(provider: impl DecodedImageCallbackProvider) -> Self {
        Self::from_shared(Arc::new(provider))
    }
    pub fn from_shared(provider: Arc<dyn DecodedImageCallbackProvider>) -> Self {
        let failures = VideoCodecCallbackFailureObserver::default();
        Self {
            native: ffi::decoded_sink_new(Box::new(RustDecodedImageSink {
                provider: Some(provider),
                failures: failures.clone(),
                terminal: AtomicBool::new(false),
            })),
            failures,
        }
    }
    pub(crate) fn native(&self) -> &ffi::NativeDecodedImageSink {
        self.native.as_ref().expect("owning decoded callback sink")
    }
    pub fn same_resource(&self, other: &Self) -> bool {
        ffi::decoded_sink_same(self.native(), other.native())
    }
    pub fn failure_observer(&self) -> VideoCodecCallbackFailureObserver {
        self.failures.clone()
    }
    pub fn decoded(&self, frame: &mut RawVideoFrame) -> i32 {
        ffi::decoded_sink_frame(
            self.native(),
            frame.native.pin_mut(),
            0,
            0,
            false,
            0,
            false,
            0,
        )
    }
    pub fn decoded_with_time(&self, frame: &mut RawVideoFrame, decode_time_ms: i64) -> i32 {
        ffi::decoded_sink_frame(
            self.native(),
            frame.native.pin_mut(),
            1,
            decode_time_ms,
            false,
            0,
            false,
            0,
        )
    }
    pub fn decoded_with_metadata(
        &self,
        frame: &mut RawVideoFrame,
        decode_time_ms: Option<i32>,
        qp: Option<u8>,
    ) {
        let _ = ffi::decoded_sink_frame(
            self.native(),
            frame.native.pin_mut(),
            2,
            0,
            decode_time_ms.is_some(),
            decode_time_ms.unwrap_or(0),
            qp.is_some(),
            qp.unwrap_or(0),
        );
    }
}
/// The stock encoder owns the bytes only for this callback.
pub struct EncodedPicture<'a> {
    pub data: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub rtp_timestamp: u32,
    pub keyframe: bool,
    pub h264_temporal_index: Option<u8>,
    pub h264_base_layer_sync: bool,
}

type PictureObserver = dyn Fn(EncodedPicture<'_>) + Send + Sync;

pub(crate) struct RustEncodedImageSink {
    observer: Option<Box<PictureObserver>>,
    terminal: AtomicBool,
}

impl RustEncodedImageSink {
    pub(crate) fn new(observer: impl Fn(EncodedPicture<'_>) + Send + Sync + 'static) -> Self {
        Self {
            observer: Some(Box::new(observer)),
            terminal: AtomicBool::new(false),
        }
    }
}

impl Drop for RustEncodedImageSink {
    fn drop(&mut self) {
        let _ = catch_unwind(AssertUnwindSafe(|| drop(self.observer.take())));
    }
}

pub(crate) fn encoded_sink_provider_frame(
    sink: &RustEncodedImageSink,
    data: &[u8],
    picture: ffi::FfiEncodedPicture,
) -> bool {
    if sink.terminal.load(Ordering::Acquire) {
        return false;
    }
    let observed = catch_unwind(AssertUnwindSafe(|| {
        sink.observer.as_deref().expect("live encoded observer")(EncodedPicture {
            data,
            width: picture.width,
            height: picture.height,
            rtp_timestamp: picture.rtp_timestamp,
            keyframe: picture.keyframe,
            h264_temporal_index: (picture.h264_temporal_index != u8::MAX)
                .then_some(picture.h264_temporal_index),
            h264_base_layer_sync: picture.h264_base_layer_sync,
        });
    }));
    if observed.is_err() {
        sink.terminal.store(true, Ordering::Release);
    }
    observed.is_ok()
}
pub(crate) struct RustDecodedImageSink {
    provider: Option<Arc<dyn DecodedImageCallbackProvider>>,
    failures: VideoCodecCallbackFailureObserver,
    terminal: AtomicBool,
}
impl Drop for RustDecodedImageSink {
    fn drop(&mut self) {
        if catch_unwind(AssertUnwindSafe(|| drop(self.provider.take()))).is_err() {
            self.failures.record();
        }
    }
}
#[allow(
    clippy::too_many_arguments,
    reason = "Preserve the existing native boundary parameter contract."
)]
pub(crate) fn decoded_sink_provider_invoke(
    provider: &RustDecodedImageSink,
    native: cxx::UniquePtr<ffi::NativeRawVideoFrame>,
    overload: u8,
    time_ms: i64,
    has_time: bool,
    optional_time: i32,
    has_qp: bool,
    qp: u8,
    status: &mut i32,
) -> cxx::UniquePtr<ffi::NativeRawVideoFrame> {
    *status = -1; // WEBRTC_VIDEO_CODEC_ERROR, never cached caller success.
    if native.is_null() {
        return native;
    }
    let mut frame = RawVideoFrame::from_decoded_native(native);
    if !provider.terminal.load(Ordering::Acquire) {
        match catch_unwind(AssertUnwindSafe(|| {
            let callback = provider
                .provider
                .as_deref()
                .expect("live decoded sink provider");
            match overload {
                0 => callback.decoded(&mut frame),
                1 => callback.decoded_with_time(&mut frame, time_ms),
                2 => {
                    callback.decoded_with_metadata(
                        &mut frame,
                        has_time.then_some(optional_time),
                        has_qp.then_some(qp),
                    );
                    0
                }
                _ => -4, // WEBRTC_VIDEO_CODEC_ERR_PARAMETER; closed native overload.
            }
        })) {
            Ok(value) => *status = value,
            Err(()) => {
                provider.terminal.store(true, Ordering::Release);
                provider.failures.record();
            }
        }
    }
    frame.into_native()
}
