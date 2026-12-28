use super::*;
use crate::driver::frames::{FrameReader, FrameState};

#[derive(Clone, Debug, PartialEq)]
pub struct VideoFrame {
    pub track: crate::WebRtcReceiverInfo,
    pub metadata: crate::FrameMetadata,
    pub frame: crate::I420Frame,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioFrame {
    pub track: crate::WebRtcReceiverInfo,
    pub metadata: crate::FrameMetadata,
    pub sample_rate_hz: u32,
    pub channels: u8,
    pub samples: Vec<i16>,
}

pub struct VideoFrames {
    runtime: FrameReader,
}

impl VideoFrames {
    pub(super) fn admitted(
        room: crate::RoomRef,
        admission: agent_core::AdmittedMedia,
    ) -> Result<Self, WebRtcError> {
        Ok(Self {
            runtime: FrameReader::admitted(room, admission)?,
        })
    }

    pub(super) fn new(
        subscription: RuntimeSubscription,
        observer: agent_core::observer::VideoSubscriptionStateObserver,
    ) -> Result<Self, WebRtcError> {
        Ok(Self {
            runtime: FrameReader::new(subscription, FrameState::Video(observer))?,
        })
    }
}

impl VideoFrames {
    pub async fn next(&self) -> Result<Option<VideoFrame>, WebRtcError> {
        let Some(frame) = self.runtime.next().await? else {
            return Ok(None);
        };
        let crate::OutputFrame::I420 { frame: pixels } = frame.frame else {
            return Err(WebRtcError::operation(
                core_ffi::ErrorCode::Unsupported,
                "Decoded video frames are unavailable",
            ));
        };
        Ok(Some(VideoFrame {
            track: frame.track,
            metadata: frame.metadata,
            frame: pixels,
        }))
    }

    pub fn close(&self) {
        self.runtime.close();
    }
}

pub struct AudioFrames {
    runtime: FrameReader,
}

impl AudioFrames {
    pub(super) fn admitted(
        room: crate::RoomRef,
        admission: agent_core::AdmittedMedia,
    ) -> Result<Self, WebRtcError> {
        Ok(Self {
            runtime: FrameReader::admitted(room, admission)?,
        })
    }

    pub(super) fn new(
        subscription: RuntimeSubscription,
        observer: agent_core::observer::AudioSubscriptionStateObserver,
    ) -> Result<Self, WebRtcError> {
        Ok(Self {
            runtime: FrameReader::new(subscription, FrameState::Audio(observer))?,
        })
    }
}

impl AudioFrames {
    pub async fn next(&self) -> Result<Option<AudioFrame>, WebRtcError> {
        let Some(frame) = self.runtime.next().await? else {
            return Ok(None);
        };
        let crate::OutputFrame::Pcm {
            sample_rate_hz,
            channels,
            samples,
        } = frame.frame
        else {
            return Err(WebRtcError::operation(
                core_ffi::ErrorCode::Unsupported,
                "Decoded audio frames are unavailable",
            ));
        };
        Ok(Some(AudioFrame {
            track: frame.track,
            metadata: frame.metadata,
            sample_rate_hz,
            channels,
            samples,
        }))
    }

    pub fn close(&self) {
        self.runtime.close();
    }
}
