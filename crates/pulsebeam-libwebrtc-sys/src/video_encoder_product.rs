//! Caller-sequence products returned by the actual selected native factory.
use crate::{Environment, SdpVideoFormat, VideoEncoderFactoryHandle, ffi};
use std::{fmt, marker::PhantomData, rc::Rc};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoEncoderCreationError {
    /// The encoder could not be created or its callback could not be installed.
    NativeNotCreated,
}
impl fmt::Display for VideoEncoderCreationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for VideoEncoderCreationError {}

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
        format: &SdpVideoFormat,
        observe: impl Fn(crate::EncodedPicture<'_>) + Send + Sync + 'static,
    ) -> Result<OwnedVideoEncoder, VideoEncoderCreationError> {
        let native = ffi::video_encoder_create_product(
            self.native(),
            environment.native(),
            Box::new(environment.clone()),
            format.native(),
            Box::new(crate::RustEncodedImageSink::new(observe)),
        );
        if native.is_null() {
            return Err(VideoEncoderCreationError::NativeNotCreated);
        }
        Ok(OwnedVideoEncoder {
            native,
            _factory: self.clone(),
            _caller: PhantomData,
        })
    }
}
impl OwnedVideoEncoder {
    pub fn initialize(
        &mut self,
        codec: &crate::OwnedVideoCodec,
        settings: crate::VideoEncoderSettingsValue,
    ) -> i32 {
        ffi::video_encoder_product_initialize(
            self.native.pin_mut(),
            codec.native(),
            settings.native(),
        )
    }
    pub fn encode(&mut self, frame: &crate::RawVideoFrame, keyframe: bool) -> i32 {
        ffi::video_encoder_product_encode(self.native.pin_mut(), frame.native(), keyframe)
    }
    pub fn set_rates(&mut self, rates: &crate::OwnedVideoRateControl) {
        ffi::video_encoder_product_rates(self.native.pin_mut(), rates.native());
    }
    pub fn release(mut self) -> i32 {
        ffi::video_encoder_product_release(self.native.pin_mut())
    }
}
