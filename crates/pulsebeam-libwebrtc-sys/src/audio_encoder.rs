//! Owning native audio encoder products. No mutable native view escapes.

fn control_result(valid: bool) -> Result<(), AudioEncoderError> {
    if valid {
        Ok(())
    } else {
        Err(AudioEncoderError::InvalidControl)
    }
}

use crate::{Environment, ffi};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioEncoderError {
    /// Encode consumes exactly one 10 ms interleaved PCM block.
    InvalidSamples,
    /// The selected native encoder violated its owning output contract.
    NativeInvariant,
    /// A control would enter unsafe native arithmetic or an aborting codec path.
    InvalidControl,
    /// The product's actual environment lacks the required durable clock proof.
    UnsafeClock,
    /// The selected pinned encoder has no native implementation of this control.
    UnsupportedControl,
}
impl std::fmt::Display for AudioEncoderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidSamples => "audio encoder requires one exact 10 ms PCM block",
            Self::NativeInvariant => "native audio encoder violated its output contract",
            Self::InvalidControl => "audio encoder control violates native preconditions",
            Self::UnsafeClock => "audio encoder requires a bounded nondecreasing native clock",
            Self::UnsupportedControl => {
                "selected native audio encoder does not support this control"
            }
        })
    }
}
impl std::error::Error for AudioEncoderError {}

struct AudioEncoderInner {
    native: cxx::UniquePtr<ffi::NativeAudioEncoder>,
    // Native environment ownership alone does not retain Rust randomness leases.
    _environment: Environment,
}
// SAFETY: native getters and mutations share one product mutex; storage and
// environment remain owned until the last handle is dropped.
unsafe impl Send for AudioEncoderInner {}
// SAFETY: no encoder, buffer or mutable environment reference escapes.
unsafe impl Sync for AudioEncoderInner {}

/// A live owning encoder. Clones name the same serialized native product.
#[derive(Clone)]
pub struct AudioEncoder(Arc<AudioEncoderInner>);
impl AudioEncoder {
    pub(crate) fn from_native(
        native: cxx::UniquePtr<ffi::NativeAudioEncoder>,
        environment: Environment,
    ) -> Self {
        assert!(!native.is_null());
        Self(Arc::new(AudioEncoderInner {
            native,
            _environment: environment,
        }))
    }
    fn native(&self) -> &ffi::NativeAudioEncoder {
        self.0.native.as_ref().expect("validated audio encoder")
    }
    pub fn sample_rate_hz(&self) -> i32 {
        ffi::audio_encoder_info(self.native()).sample_rate_hz
    }
    pub fn channels(&self) -> usize {
        ffi::audio_encoder_info(self.native()).num_channels
    }
    pub fn rtp_timestamp_rate_hz(&self) -> i32 {
        ffi::audio_encoder_info(self.native()).rtp_timestamp_rate_hz
    }
    pub fn frames_in_next_packet(&self) -> usize {
        ffi::audio_encoder_info(self.native()).next_packet_frames
    }
    pub fn maximum_frames_in_packet(&self) -> usize {
        ffi::audio_encoder_info(self.native()).maximum_packet_frames
    }
    pub fn target_bitrate_bps(&self) -> i32 {
        ffi::audio_encoder_info(self.native()).target_bitrate_bps
    }
    pub fn dtx(&self) -> bool {
        ffi::audio_encoder_info(self.native()).dtx
    }
    /// Consume one interleaved 10 ms block. Empty output while accumulating a
    /// longer packet is successful; timestamp and metadata are not synthesized.
    pub fn encode(
        &self,
        rtp_timestamp: u32,
        audio: &[i16],
    ) -> Result<crate::AudioEncoderOutput, AudioEncoderError> {
        let result = ffi::audio_encoder_encode(self.native(), rtp_timestamp, audio);
        match result.status {
            1 => return Err(AudioEncoderError::InvalidSamples),
            0 => {}
            _ => return Err(AudioEncoderError::NativeInvariant),
        }
        Ok(crate::AudioEncoderOutput {
            bytes: result.bytes,
            info: crate::AudioEncodedInfo {
                primary: crate::AudioEncodedInfoLeaf::from_native(result.primary),
                redundant: result
                    .redundant
                    .into_iter()
                    .map(crate::AudioEncodedInfoLeaf::from_native)
                    .collect(),
            },
        })
    }
    pub fn reset(&self) {
        ffi::audio_encoder_reset(self.native());
    }
    pub fn set_dtx(&self, enable: bool) -> bool {
        ffi::audio_encoder_set_dtx(self.native(), enable)
    }
    pub fn set_target_bitrate(&self, bitrate_bps: i32) -> Result<(), AudioEncoderError> {
        control_result(ffi::audio_encoder_set_target_bitrate(
            self.native(),
            bitrate_bps,
        ))
    }
    pub fn on_received_target_audio_bitrate(
        &self,
        bitrate_bps: i32,
    ) -> Result<(), AudioEncoderError> {
        control_result(ffi::audio_encoder_on_target_bitrate(
            self.native(),
            bitrate_bps,
        ))
    }
    /// Ordinary Opus requires a finite fraction in 0..=1 and a retaining
    /// nondecreasing clock whose complete range fits native timestamp subtraction.
    pub fn on_received_uplink_packet_loss_fraction(
        &self,
        fraction: f32,
    ) -> Result<(), AudioEncoderError> {
        match ffi::audio_encoder_on_packet_loss(self.native(), fraction) {
            0 => Ok(()),
            1 => Err(AudioEncoderError::InvalidControl),
            2 => Err(AudioEncoderError::UnsafeClock),
            _ => Err(AudioEncoderError::NativeInvariant),
        }
    }
}
