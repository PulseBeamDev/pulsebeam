//! Caller-sequence owning products returned by the actual selected SDK factory.
use crate::{Environment, VideoCodecFormat, VideoDecoderFactoryHandle, ffi};
use std::{fmt, marker::PhantomData, rc::Rc};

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
        format: &VideoCodecFormat,
    ) -> Result<OwnedVideoDecoder, crate::CodecError> {
        let native = ffi::video_decoder_create_product(
            self.native(),
            environment.native(),
            Box::new(environment.clone()),
            &crate::codec::to_ffi_format(format),
        );
        if native.is_null() {
            return Err(crate::CodecError::ConstructionFailed);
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
    ) -> Result<(crate::VideoFrame, i32), crate::CodecError> {
        let mut status = 0;
        let frame = ffi::video_decoder_product_decode(
            self.native.pin_mut(),
            data,
            timestamp,
            keyframe,
            &mut status,
        );
        if status < 0 {
            return Err(crate::CodecError::InvalidFrame);
        }
        let picture = frame.as_ref().ok_or(crate::CodecError::InvalidFrame)?;
        Ok((crate::VideoFrame::from_native(picture)?, status))
    }
    pub fn release(mut self) -> i32 {
        ffi::video_decoder_product_release(self.native.pin_mut())
    }
}
