//! Owning decoder settings for the stock codec fixtures.
use crate::ffi;
use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoDecoderSettingsFields {
    pub buffer_pool_size: Option<i32>,
    pub max_render_width: i32,
    pub max_render_height: i32,
    pub number_of_cores: i32,
    /// Native enum value, including unnamed values within the C++ enum range.
    pub codec_type: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoDecoderSettingsValueError {
    /// A reached SDK DCHECK rejects non-positive cores in this artifact.
    CoreAssertion,
    /// The cast would be outside the non-fixed C++ enum's value range.
    CodecTypeNotRepresentable,
}
impl fmt::Display for VideoDecoderSettingsValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for VideoDecoderSettingsValueError {}

pub struct OwnedVideoDecoderSettings {
    native: cxx::UniquePtr<ffi::NativeVideoDecoderSettings>,
}
// SAFETY: the SDK settings own only integer, enum, optional and resolution
// values. Reads/copies use shared access; assignment/setters require exclusivity.
unsafe impl Send for OwnedVideoDecoderSettings {}
unsafe impl Sync for OwnedVideoDecoderSettings {}
impl Default for OwnedVideoDecoderSettings {
    fn default() -> Self {
        Self {
            native: ffi::video_decoder_settings_new(),
        }
    }
}
impl Clone for OwnedVideoDecoderSettings {
    fn clone(&self) -> Self {
        Self {
            native: ffi::video_decoder_settings_clone(self.native()),
        }
    }
    fn clone_from(&mut self, source: &Self) {
        ffi::video_decoder_settings_assign(self.native.pin_mut(), source.native());
    }
}
impl fmt::Debug for OwnedVideoDecoderSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fields().fmt(f)
    }
}
impl OwnedVideoDecoderSettings {
    pub(crate) fn native(&self) -> &ffi::NativeVideoDecoderSettings {
        self.native.as_ref().unwrap()
    }
    pub fn fields(&self) -> VideoDecoderSettingsFields {
        let value = ffi::video_decoder_settings_fields(self.native());
        VideoDecoderSettingsFields {
            buffer_pool_size: value.has_buffer_pool_size.then_some(value.buffer_pool_size),
            max_render_width: value.width,
            max_render_height: value.height,
            number_of_cores: value.cores,
            codec_type: value.codec_type,
        }
    }
    /// Atomically invoke actual SDK setters. No resolution or pool-size policy
    /// is imposed on independent metadata. Product Configure admission is separate.
    pub fn set_fields(
        &mut self,
        value: VideoDecoderSettingsFields,
    ) -> Result<(), VideoDecoderSettingsValueError> {
        let result = ffi::video_decoder_settings_set_fields(
            self.native.pin_mut(),
            ffi::FfiOwnedVideoDecoderSettings {
                has_buffer_pool_size: value.buffer_pool_size.is_some(),
                buffer_pool_size: value.buffer_pool_size.unwrap_or(0),
                width: value.max_render_width,
                height: value.max_render_height,
                cores: value.number_of_cores,
                codec_type: value.codec_type,
            },
        );
        match result {
            0 => Ok(()),
            1 => Err(VideoDecoderSettingsValueError::CoreAssertion),
            2 => Err(VideoDecoderSettingsValueError::CodecTypeNotRepresentable),
            _ => unreachable!("closed native settings admission status"),
        }
    }
}
