use crate::ffi;
use crate::provider_panic::catch_provider as catch_unwind;
use std::{
    panic::AssertUnwindSafe,
    sync::atomic::{AtomicBool, Ordering},
};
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
