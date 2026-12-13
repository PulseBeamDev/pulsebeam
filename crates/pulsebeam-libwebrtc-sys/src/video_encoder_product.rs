//! Caller-sequence products returned by the actual selected native factory.
use crate::{Environment, VideoCodecFormat, VideoEncoderFactoryHandle, ffi};
use std::{fmt, marker::PhantomData, rc::Rc};

/// Move-only native encoder on its construction sequence. Its actual creation
/// Environment, Rust leases and selected factory outlive native teardown.
/// This local product is not an actor-importable handle.
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<pulsebeam_webrtc_sys::OwnedVideoEncoder>();
/// ```
pub struct OwnedVideoEncoder {
    native: cxx::UniquePtr<ffi::NativeVideoEncoderProduct>,
    _factory: VideoEncoderFactoryHandle,
    _caller: PhantomData<Rc<()>>,
}
impl fmt::Debug for OwnedVideoEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedVideoEncoder").finish_non_exhaustive()
    }
}
impl VideoEncoderFactoryHandle {
    /// Capture encoder output without retaining a borrowed SDK image.
    pub fn create_encoder(
        &self,
        environment: &Environment,
        format: &VideoCodecFormat,
        encoding: crate::StockVideoEncoding,
        observe: impl Fn(crate::EncodedPicture<'_>) + Send + Sync + 'static,
    ) -> Result<OwnedVideoEncoder, crate::CodecError> {
        let native = ffi::video_encoder_create_product(
            self.native(),
            environment.native(),
            Box::new(environment.clone()),
            &crate::codec::to_ffi_format(format),
            encoding,
            Box::new(crate::RustEncodedImageSink::new(observe)),
        );
        if native.is_null() {
            return Err(crate::CodecError::ConstructionFailed);
        }
        Ok(OwnedVideoEncoder {
            native,
            _factory: self.clone(),
            _caller: PhantomData,
        })
    }
}
impl OwnedVideoEncoder {
    pub fn encode(
        &mut self,
        frame: &crate::VideoFrame,
        keyframe: bool,
    ) -> Result<i32, crate::CodecError> {
        let frame = frame.to_native()?;
        Ok(ffi::video_encoder_product_encode(
            self.native.pin_mut(),
            frame.as_ref().ok_or(crate::CodecError::InvalidFrame)?,
            keyframe,
        ))
    }
    pub fn release(mut self) -> i32 {
        ffi::video_encoder_product_release(self.native.pin_mut())
    }
}
