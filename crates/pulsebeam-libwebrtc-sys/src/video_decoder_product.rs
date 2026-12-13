//! Caller-sequence owning products returned by the actual selected SDK factory.
use crate::{Environment, SdpVideoFormat, VideoDecoderFactoryHandle, ffi};
use std::{fmt, marker::PhantomData, rc::Rc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoDecoderCreationError {
    /// The actual selected SDK Create returned null. No fallback was selected.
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
            Box::new(crate::video_factory_values::RustVideoFactoryEnvironment(
                environment.clone(),
            )),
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
    /// Complete exact SDK configuration and its actual boolean result.
    pub fn configure(&mut self, settings: &crate::OwnedVideoDecoderSettings) -> bool {
        ffi::video_decoder_product_configure(self.native.pin_mut(), settings.native())
    }
    /// Actual native registration result, including explicit null. The product
    /// retains the installed callback independently of this caller handle.
    pub fn register_callback(&mut self, callback: Option<&crate::DecodedImageCallbackSink>) -> i32 {
        let pointer = callback.map_or(std::ptr::null(), |value| value.native() as *const _);
        // SAFETY: the optional pointer is borrowed for this synchronous call;
        // native registration retains its own owning copy before returning.
        unsafe { ffi::video_decoder_product_register_callback(self.native.pin_mut(), pointer) }
    }
    /// Complete owning EncodedImage and exact native integer result. Native
    /// parse failures remain native statuses; unsafe storage is a bridge error.
    pub fn decode(
        &mut self,
        frame: &crate::EncodedImage,
        render_time_ms: i64,
    ) -> Result<i32, crate::CodecError> {
        let mut valid = false;
        let status = ffi::video_decoder_product_decode(
            self.native.pin_mut(),
            frame.native(),
            render_time_ms,
            &mut valid,
        );
        if valid {
            Ok(status)
        } else {
            Err(crate::CodecError::InvalidFrame)
        }
    }
    /// Actual SDK Release status. Calls are forwarded, not cached or normalized;
    /// final destruction retains normal selected SDK destructor behavior.
    pub fn release(&mut self) -> i32 {
        ffi::video_decoder_product_release(self.native.pin_mut())
    }
}
