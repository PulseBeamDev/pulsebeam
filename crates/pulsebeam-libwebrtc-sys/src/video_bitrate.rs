use crate::{VideoScalabilityMode, ffi};

/// Native codec identity, distinct from an SDP codec name or format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoCodecType {
    Generic,
    Vp8,
    Vp9,
    Av1,
    H264,
    H265,
    Native(i32),
}
impl VideoCodecType {
    pub(crate) fn from_native(value: i32) -> Self {
        match value {
            0 => Self::Generic,
            1 => Self::Vp8,
            2 => Self::Vp9,
            3 => Self::Av1,
            4 => Self::H264,
            5 => Self::H265,
            other => Self::Native(other),
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoCodecMode {
    Realtime,
    Screensharing,
    Native(i32),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoEncoderComplexity {
    Low,
    Normal,
    High,
    Higher,
    Max,
    Native(i32),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoInterLayerPrediction {
    Off,
    On,
    OnKeyPicture,
    Native(i32),
}

/// All native SimulcastStream/SpatialLayer fields. Rates remain in native kbps;
/// signed dimensions and fractional frame rates are not normalized.
#[derive(Clone, Debug, PartialEq)]
pub struct VideoCodecLayer {
    pub width: i32,
    pub height: i32,
    pub max_framerate: f32,
    pub temporal_layers: u8,
    pub max_bitrate_kbps: u32,
    pub target_bitrate_kbps: u32,
    pub min_bitrate_kbps: u32,
    pub qp_max: u32,
    pub active: bool,
    pub format: Option<crate::SdpVideoFormat>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VideoCodecSpecificConfiguration {
    Vp8 {
        temporal_layers: u8,
        denoising: bool,
        automatic_resize: bool,
        key_frame_interval: i32,
    },
    Vp9 {
        temporal_layers: u8,
        denoising: bool,
        key_frame_interval: i32,
        adaptive_qp: bool,
        automatic_resize: bool,
        spatial_layers: u8,
        flexible_mode: bool,
        inter_layer_prediction: VideoInterLayerPrediction,
    },
    H264 {
        key_frame_interval: i32,
        temporal_layers: u8,
    },
    Av1 {
        automatic_resize: bool,
    },
}

/// Complete owned snapshot of the pinned VideoCodec creation input. This is
/// not VideoEncoderSettings and does not convert kbps to lossy u32 bps.
/// Layer vectors include every native array slot, including inactive entries;
/// number_of_simulcast_streams separately preserves the native count.
#[derive(Clone, Debug, PartialEq)]
pub struct VideoCodecConfiguration {
    pub codec_type: VideoCodecType,
    pub width: u16,
    pub height: u16,
    pub start_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub min_bitrate_kbps: u32,
    pub max_framerate: u32,
    pub active: bool,
    pub qp_max: u32,
    pub number_of_simulcast_streams: u8,
    pub simulcast_streams: Vec<VideoCodecLayer>,
    pub spatial_layers: Vec<VideoCodecLayer>,
    pub mode: VideoCodecMode,
    pub expect_encode_from_texture: bool,
    pub timing_delay_ms: i64,
    pub timing_outlier_ratio_percent: u16,
    pub legacy_conference_mode: bool,
    pub scalability_mode: Option<VideoScalabilityMode>,
    pub complexity: VideoEncoderComplexity,
    pub frame_drop_enabled: bool,
    pub codec_specific: Option<VideoCodecSpecificConfiguration>,
}

fn layer(value: ffi::FfiVideoBitrateCodecLayer) -> VideoCodecLayer {
    VideoCodecLayer {
        width: value.width,
        height: value.height,
        max_framerate: value.max_framerate,
        temporal_layers: value.temporal_layers,
        max_bitrate_kbps: value.max_bitrate_kbps,
        target_bitrate_kbps: value.target_bitrate_kbps,
        min_bitrate_kbps: value.min_bitrate_kbps,
        qp_max: value.qp_max,
        active: value.active,
        format: (!value.format.is_null()).then(|| crate::SdpVideoFormat::from_native(value.format)),
    }
}
impl VideoCodecConfiguration {
    pub(crate) fn native(&self) -> ffi::FfiVideoBitrateCodec {
        fn layer(v: &VideoCodecLayer) -> ffi::FfiVideoBitrateCodecLayer {
            ffi::FfiVideoBitrateCodecLayer {
                width: v.width,
                height: v.height,
                max_framerate: v.max_framerate,
                temporal_layers: v.temporal_layers,
                max_bitrate_kbps: v.max_bitrate_kbps,
                target_bitrate_kbps: v.target_bitrate_kbps,
                min_bitrate_kbps: v.min_bitrate_kbps,
                qp_max: v.qp_max,
                active: v.active,
                format: v.format.as_ref().map_or_else(cxx::UniquePtr::null, |f| {
                    ffi::sdp_video_format_clone(f.native())
                }),
            }
        }
        let mut v = ffi::FfiVideoBitrateCodec {
            codec_type: match self.codec_type {
                VideoCodecType::Generic => 0,
                VideoCodecType::Vp8 => 1,
                VideoCodecType::Vp9 => 2,
                VideoCodecType::Av1 => 3,
                VideoCodecType::H264 => 4,
                VideoCodecType::H265 => 5,
                VideoCodecType::Native(v) => v,
            },
            width: self.width,
            height: self.height,
            start_bitrate_kbps: self.start_bitrate_kbps,
            max_bitrate_kbps: self.max_bitrate_kbps,
            min_bitrate_kbps: self.min_bitrate_kbps,
            max_framerate: self.max_framerate,
            active: self.active,
            qp_max: self.qp_max,
            number_of_simulcast_streams: self.number_of_simulcast_streams,
            simulcast_streams: self.simulcast_streams.iter().map(layer).collect(),
            spatial_layers: self.spatial_layers.iter().map(layer).collect(),
            mode: match self.mode {
                VideoCodecMode::Realtime => 0,
                VideoCodecMode::Screensharing => 1,
                VideoCodecMode::Native(v) => v,
            },
            expect_encode_from_texture: self.expect_encode_from_texture,
            timing_delay_ms: self.timing_delay_ms,
            timing_outlier_ratio_percent: self.timing_outlier_ratio_percent,
            legacy_conference_mode: self.legacy_conference_mode,
            scalability_mode: self
                .scalability_mode
                .as_ref()
                .map_or_else(String::new, |v| v.as_str().to_owned()),
            complexity: match self.complexity {
                VideoEncoderComplexity::Low => -1,
                VideoEncoderComplexity::Normal => 0,
                VideoEncoderComplexity::High => 1,
                VideoEncoderComplexity::Higher => 2,
                VideoEncoderComplexity::Max => 3,
                VideoEncoderComplexity::Native(v) => v,
            },
            frame_drop_enabled: self.frame_drop_enabled,
            ..Default::default()
        };
        match self.codec_specific {
            Some(VideoCodecSpecificConfiguration::Vp8 {
                temporal_layers,
                denoising,
                automatic_resize,
                key_frame_interval,
            }) => {
                v.temporal_layers = temporal_layers;
                v.denoising = denoising;
                v.automatic_resize = automatic_resize;
                v.key_frame_interval = key_frame_interval;
            }
            Some(VideoCodecSpecificConfiguration::Vp9 {
                temporal_layers,
                denoising,
                key_frame_interval,
                adaptive_qp,
                automatic_resize,
                spatial_layers,
                flexible_mode,
                inter_layer_prediction,
            }) => {
                v.temporal_layers = temporal_layers;
                v.denoising = denoising;
                v.key_frame_interval = key_frame_interval;
                v.adaptive_qp = adaptive_qp;
                v.automatic_resize = automatic_resize;
                v.specific_spatial_layers = spatial_layers;
                v.flexible_mode = flexible_mode;
                v.inter_layer_prediction = match inter_layer_prediction {
                    VideoInterLayerPrediction::Off => 0,
                    VideoInterLayerPrediction::On => 1,
                    VideoInterLayerPrediction::OnKeyPicture => 2,
                    VideoInterLayerPrediction::Native(v) => v,
                };
            }
            Some(VideoCodecSpecificConfiguration::H264 {
                key_frame_interval,
                temporal_layers,
            }) => {
                v.key_frame_interval = key_frame_interval;
                v.temporal_layers = temporal_layers;
            }
            Some(VideoCodecSpecificConfiguration::Av1 { automatic_resize }) => {
                v.automatic_resize = automatic_resize
            }
            None => {}
        }
        v
    }
    pub(crate) fn from_native(value: ffi::FfiVideoBitrateCodec) -> Self {
        let codec_type = VideoCodecType::from_native(value.codec_type);
        let codec_specific = match codec_type {
            VideoCodecType::Vp8 => Some(VideoCodecSpecificConfiguration::Vp8 {
                temporal_layers: value.temporal_layers,
                denoising: value.denoising,
                automatic_resize: value.automatic_resize,
                key_frame_interval: value.key_frame_interval,
            }),
            VideoCodecType::Vp9 => Some(VideoCodecSpecificConfiguration::Vp9 {
                temporal_layers: value.temporal_layers,
                denoising: value.denoising,
                key_frame_interval: value.key_frame_interval,
                adaptive_qp: value.adaptive_qp,
                automatic_resize: value.automatic_resize,
                spatial_layers: value.specific_spatial_layers,
                flexible_mode: value.flexible_mode,
                inter_layer_prediction: match value.inter_layer_prediction {
                    0 => VideoInterLayerPrediction::Off,
                    1 => VideoInterLayerPrediction::On,
                    2 => VideoInterLayerPrediction::OnKeyPicture,
                    other => VideoInterLayerPrediction::Native(other),
                },
            }),
            VideoCodecType::H264 => Some(VideoCodecSpecificConfiguration::H264 {
                key_frame_interval: value.key_frame_interval,
                temporal_layers: value.temporal_layers,
            }),
            VideoCodecType::Av1 => Some(VideoCodecSpecificConfiguration::Av1 {
                automatic_resize: value.automatic_resize,
            }),
            _ => None,
        };
        Self {
            codec_type,
            width: value.width,
            height: value.height,
            start_bitrate_kbps: value.start_bitrate_kbps,
            max_bitrate_kbps: value.max_bitrate_kbps,
            min_bitrate_kbps: value.min_bitrate_kbps,
            max_framerate: value.max_framerate,
            active: value.active,
            qp_max: value.qp_max,
            number_of_simulcast_streams: value.number_of_simulcast_streams,
            simulcast_streams: value.simulcast_streams.into_iter().map(layer).collect(),
            spatial_layers: value.spatial_layers.into_iter().map(layer).collect(),
            mode: match value.mode {
                0 => VideoCodecMode::Realtime,
                1 => VideoCodecMode::Screensharing,
                other => VideoCodecMode::Native(other),
            },
            expect_encode_from_texture: value.expect_encode_from_texture,
            timing_delay_ms: value.timing_delay_ms,
            timing_outlier_ratio_percent: value.timing_outlier_ratio_percent,
            legacy_conference_mode: value.legacy_conference_mode,
            scalability_mode: (!value.scalability_mode.is_empty())
                .then(|| VideoScalabilityMode::from_native(value.scalability_mode)),
            complexity: match value.complexity {
                -1 => VideoEncoderComplexity::Low,
                0 => VideoEncoderComplexity::Normal,
                1 => VideoEncoderComplexity::High,
                2 => VideoEncoderComplexity::Higher,
                3 => VideoEncoderComplexity::Max,
                other => VideoEncoderComplexity::Native(other),
            },
            frame_drop_enabled: value.frame_drop_enabled,
            codec_specific,
        }
    }
}

/// Per-layer, noncumulative native allocation. None is unset; Some(0) explicitly
/// disables a layer. The sum must fit u32, as required by native SetBitrate.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VideoBitrateAllocation {
    pub layer_bitrates_bps: [[Option<u32>; 4]; 5],
    pub bandwidth_limited: bool,
}
impl VideoBitrateAllocation {
    pub(crate) fn from_native(value: ffi::FfiVideoBitrateAllocation) -> Self {
        Self {
            layer_bitrates_bps: std::array::from_fn(|s| {
                std::array::from_fn(|t| {
                    value.has_layer_bitrate[s][t].then_some(value.layer_bitrates_bps[s][t])
                })
            }),
            bandwidth_limited: value.bandwidth_limited,
        }
    }
    pub fn sum_bps(&self) -> Option<u32> {
        self.layer_bitrates_bps
            .iter()
            .flatten()
            .try_fold(0_u32, |sum, rate| sum.checked_add(rate.unwrap_or(0)))
    }
    pub(crate) fn native(self) -> Option<ffi::FfiVideoBitrateAllocation> {
        self.sum_bps()?;
        Some(ffi::FfiVideoBitrateAllocation {
            layer_bitrates_bps: self
                .layer_bitrates_bps
                .map(|row| row.map(|rate| rate.unwrap_or(0))),
            has_layer_bitrate: self
                .layer_bitrates_bps
                .map(|row| row.map(|rate| rate.is_some())),
            bandwidth_limited: self.bandwidth_limited,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codec_snapshot_does_not_normalize_inactive_slots_signed_fields_or_kbps() {
        let mut input = ffi::FfiVideoBitrateCodec {
            codec_type: 2,
            width: u16::MAX,
            height: 7,
            start_bitrate_kbps: u32::MAX,
            mode: 1,
            complexity: -1,
            timing_delay_ms: -17,
            timing_outlier_ratio_percent: u16::MAX,
            number_of_simulcast_streams: 0,
            temporal_layers: 4,
            denoising: true,
            automatic_resize: true,
            key_frame_interval: -101,
            adaptive_qp: true,
            specific_spatial_layers: 5,
            flexible_mode: true,
            inter_layer_prediction: 2,
            frame_drop_enabled: true,
            legacy_conference_mode: true,
            ..Default::default()
        };
        input
            .simulcast_streams
            .push(ffi::FfiVideoBitrateCodecLayer {
                width: -9,
                height: -8,
                max_framerate: 29.5,
                temporal_layers: 3,
                max_bitrate_kbps: u32::MAX,
                target_bitrate_kbps: 123,
                min_bitrate_kbps: 17,
                qp_max: 63,
                active: false,
                format: crate::SdpVideoFormat::with_parameters(
                    "custom-mixed-codec",
                    &std::collections::BTreeMap::from([(b"arbitrary".to_vec(), b"value".to_vec())]),
                )
                .native,
            });
        let output = VideoCodecConfiguration::from_native(input);
        assert_eq!(output.start_bitrate_kbps, u32::MAX);
        assert_eq!(output.width, u16::MAX);
        assert_eq!(output.timing_delay_ms, -17);
        assert_eq!(output.timing_outlier_ratio_percent, u16::MAX);
        assert_eq!(output.number_of_simulcast_streams, 0);
        assert_eq!(output.simulcast_streams.len(), 1);
        let layer = &output.simulcast_streams[0];
        assert_eq!(
            (layer.width, layer.height, layer.max_framerate),
            (-9, -8, 29.5)
        );
        assert_eq!(layer.max_bitrate_kbps, u32::MAX);
        assert!(!layer.active);
        let format = layer.format.as_ref().unwrap().fields();
        assert_eq!(format.name, b"custom-mixed-codec");
        assert_eq!(format.parameters[b"arbitrary".as_slice()], b"value");
        assert_eq!(
            output.codec_specific,
            Some(VideoCodecSpecificConfiguration::Vp9 {
                temporal_layers: 4,
                denoising: true,
                key_frame_interval: -101,
                adaptive_qp: true,
                automatic_resize: true,
                spatial_layers: 5,
                flexible_mode: true,
                inter_layer_prediction: VideoInterLayerPrediction::OnKeyPicture,
            })
        );
    }
}
