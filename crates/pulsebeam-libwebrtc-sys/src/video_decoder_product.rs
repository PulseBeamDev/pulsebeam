//! Caller-sequence owning products returned by the actual selected SDK factory.
use crate::{Environment, SdpVideoFormat, VideoDecoderFactoryHandle, ffi};
use std::{fmt, marker::PhantomData, rc::Rc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoDecoderCreationError {
    /// Stock decoder creation, configuration or callback registration failed.
    NativeNotCreated,
    /// Unsupported-format logging would fatally name unknown scalability metadata.
    UnsafeNativeFormatFormatting,
}
impl fmt::Display for VideoDecoderCreationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for VideoDecoderCreationError {}

/// Move-only, caller-sequence SDK decoder. Creation, methods and final release
/// stay on the construction thread. This is not an actor-importable local handle.
/// The creation environment and factory outlive the decoder and its callbacks.
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<pulsebeam_webrtc_sys::OwnedVideoDecoder>();
/// ```
pub struct OwnedVideoDecoder {
    // Drop native product before the selected factory registration.
    native: cxx::UniquePtr<ffi::NativeVideoDecoderProduct>,
    _factory: VideoDecoderFactoryHandle,
    _caller: PhantomData<Rc<()>>,
}
impl fmt::Debug for OwnedVideoDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedVideoDecoder").finish_non_exhaustive()
    }
}
impl VideoDecoderFactoryHandle {
    /// Call the selected SDK Create with the exact owned format/environment.
    /// A null result is not converted to stock selection or a failed sentinel.
    pub fn create_decoder(
        &self,
        environment: &Environment,
        format: &SdpVideoFormat,
    ) -> Result<OwnedVideoDecoder, VideoDecoderCreationError> {
        let mut status = 0;
        let native = ffi::video_decoder_create_product(
            self.native(),
            environment.native(),
            Box::new(environment.clone()),
            format.native(),
            &mut status,
        );
        match status {
            1 => return Err(VideoDecoderCreationError::UnsafeNativeFormatFormatting),
            0 => {}
            _ => unreachable!("closed decoder creation admission status"),
        }
        if native.is_null() {
            return Err(VideoDecoderCreationError::NativeNotCreated);
        }
        Ok(OwnedVideoDecoder {
            native,
            _factory: self.clone(),
            _caller: PhantomData,
        })
    }
}
impl OwnedVideoDecoder {
    /// One complete access unit for a synchronous stock software decoder.
    pub fn decode(
        &mut self,
        data: &[u8],
        timestamp: u32,
        keyframe: bool,
    ) -> Result<(crate::RawVideoFrame, i32), crate::CodecError> {
        let mut status = 0;
        let frame = ffi::video_decoder_product_decode(
            self.native.pin_mut(),
            data,
            timestamp,
            keyframe,
            &mut status,
        );
        if frame.is_null() || status < 0 {
            return Err(crate::CodecError::InvalidFrame);
        }
        Ok((crate::RawVideoFrame::from_decoded_native(frame), status))
    }
    pub fn release(mut self) -> i32 {
        ffi::video_decoder_product_release(self.native.pin_mut())
    }
}
