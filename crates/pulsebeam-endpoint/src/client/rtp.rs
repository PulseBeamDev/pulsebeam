pub mod admission;
use std::collections::BTreeSet;

use pulsebeam_proto::state::{self as wire, validation};
use pulsebeam_rtc::{
    PacketFeedbackKind, RtpCapabilities, RtpCodecParameters, RtpConfigurationError,
    RtpConfigurationLimits,
};

use wire::STOCK_AV1_PARAMETERS;

pub fn is_stock_av1(codec: &RtpCodecParameters) -> bool {
    codec.name.as_deref() == Some("av1")
        && codec.clock_rate == 90_000
        && codec.channels.is_none()
        && codec.fmtp.len() == STOCK_AV1_PARAMETERS.len()
        && STOCK_AV1_PARAMETERS.iter().all(|&(name, value)| {
            codec
                .fmtp
                .get(name)
                .is_some_and(|parameter| parameter == value)
        })
}

pub fn negotiated_profile(codec: &RtpCodecParameters) -> Option<pulsebeam_core::fabric::Profile> {
    let profile = codec.profile()?;
    if matches!(profile, pulsebeam_rtc::CodecProfile::Av1 { .. }) && !is_stock_av1(codec) {
        return None;
    }
    packet_profile(profile)
}

pub fn packet_profile(
    codec: pulsebeam_rtc::CodecProfile,
) -> Option<pulsebeam_core::fabric::Profile> {
    use pulsebeam_core::fabric::Profile;
    use pulsebeam_rtc::CodecProfile;
    match codec {
        CodecProfile::Opus => Some(Profile::Opus),
        CodecProfile::Opaque => Some(Profile::Opaque),
        CodecProfile::H264 {
            packetization_mode: 1,
            ..
        } => Some(Profile::H264),
        CodecProfile::Vp8 => Some(Profile::Vp8),
        CodecProfile::Vp9 { profile_id: 0 } => Some(Profile::Vp9),
        CodecProfile::Av1 {
            profile: 0..=2,
            level_idx: 0..=23,
            tier: 0..=1,
        } => Some(Profile::Av1),
        _ => None,
    }
}

pub fn capabilities() -> wire::RtpCapabilities {
    capabilities_with_opus(wire::CodecFormat::stock_opus())
}

pub(super) fn capabilities_with_opus(opus: wire::CodecFormat) -> wire::RtpCapabilities {
    use wire::RtpScalabilityMode::{L1t1, L1t3};
    let feedback = wire::RtcpFeedback::TransportCc.as_str();
    let mut h264 = video_capability("video/h264", feedback, [L1t1, L1t3]);
    h264.feedback
        .push(wire::RtcpFeedback::CcmFir.as_str().into());
    wire::RtpCapabilities {
        codecs: vec![
            wire::RtpCodecCapability {
                format: Some(opus),
                feedback: vec![wire::RtcpFeedback::TransportCc.as_str().into()],
                rtx_supported: false,
                scalability_modes: vec![],
            },
            h264,
            stock_av1_capability(feedback),
            video_capability("video/vp9", feedback, spatial_dd_modes()),
            // Level 4.0 is a separate directional opt-in. Do not raise the
            // stock level 3.1 envelope or infer it from a publication.
            wire::RtpCodecCapability {
                format: Some(wire::CodecFormat::from(wire::codec_format::Codec::H264(
                    wire::H264Parameters {
                        profile_level_id: Some(0x42e028),
                        level_asymmetry_allowed: Some(true),
                    },
                ))),
                ..video_capability("video/h264", feedback, [L1t1])
            },
        ],
        header_extensions: vec![
            wire::RtpHeaderExtensionType::RtpHeaderExtensionMid
                .as_str()
                .into(),
            wire::RtpHeaderExtensionType::RtpHeaderExtensionRid
                .as_str()
                .into(),
            wire::RtpHeaderExtensionType::RtpHeaderExtensionRepairedRid
                .as_str()
                .into(),
            wire::RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01
                .as_str()
                .into(),
            wire::RtpHeaderExtensionType::RtpHeaderExtensionAudioLevel
                .as_str()
                .into(),
            wire::RtpHeaderExtensionType::RtpHeaderExtensionDependencyDescriptor
                .as_str()
                .into(),
            wire::RtpHeaderExtensionType::RtpHeaderExtensionWebRtcDependencyDescriptor.into(),
            wire::RtpHeaderExtensionType::RtpHeaderExtensionAbsoluteCaptureTime.into(),
            wire::RtpHeaderExtensionType::RtpHeaderExtensionVideoLayersAllocation
                .as_str()
                .into(),
        ],
        rtcp_modes: vec![
            wire::RtcpMode::Compound.as_str().into(),
            wire::RtcpMode::ReducedSize.as_str().into(),
        ],
    }
}

pub(super) fn video_capability(
    mime: &str,
    packet_feedback: &str,
    modes: impl IntoIterator<Item = wire::RtpScalabilityMode>,
) -> wire::RtpCodecCapability {
    wire::RtpCodecCapability {
        format: wire::CodecFormat::stock(mime),
        feedback: vec![
            packet_feedback.into(),
            wire::RtcpFeedback::Nack.as_str().into(),
            wire::RtcpFeedback::NackPli.as_str().into(),
        ],
        rtx_supported: true,
        scalability_modes: modes.into_iter().map(|mode| mode.as_str().into()).collect(),
    }
}

pub fn spatial_dd_modes() -> std::array::IntoIter<wire::RtpScalabilityMode, 2> {
    use wire::RtpScalabilityMode::{L2t1, L3t1};
    [L2t1, L3t1].into_iter()
}

pub(super) fn stock_av1_capability(feedback: &str) -> wire::RtpCodecCapability {
    video_capability(
        "video/av1",
        feedback,
        std::iter::once(wire::RtpScalabilityMode::L1t1).chain(spatial_dd_modes()),
    )
}

pub fn transport_capabilities(
    capabilities: &wire::RtpCapabilities,
) -> Result<RtpCapabilities, RtpConfigurationError> {
    validation::validate_capabilities(capabilities).map_err(|_| RtpConfigurationError::Invalid)?;
    let codecs = capabilities
        .codecs
        .iter()
        .map(|capability| {
            let mut codec = codec_parameters(
                capability
                    .format
                    .as_ref()
                    .ok_or(RtpConfigurationError::Invalid)?,
            )?;
            codec.feedback = capability
                .feedback
                .iter()
                .map(|feedback| feedback_name(feedback).map(str::to_owned))
                .collect::<Result<_, _>>()?;
            Ok(pulsebeam_rtc::RtpCodecCapability {
                parameters: codec,
                repair: capability.rtx_supported,
            })
        })
        .collect::<Result<_, RtpConfigurationError>>()?;
    let extensions = capabilities
        .header_extensions
        .iter()
        .map(|extension| extension_uri(extension).map(str::to_owned))
        .collect::<Result<_, _>>()?;
    let codecs: Vec<pulsebeam_rtc::RtpCodecCapability> = codecs;
    let feedback = if !codecs.is_empty()
        && codecs.iter().all(|codec| {
            codec.parameters.feedback.contains("ack ccfb")
                && !codec.parameters.feedback.contains("transport-cc")
        }) {
        PacketFeedbackKind::Rfc8888
    } else {
        PacketFeedbackKind::TransportWide
    };
    Ok(RtpCapabilities {
        codecs,
        extensions,
        feedback,
        limits: RtpConfigurationLimits::default(),
    })
}

pub fn codec_parameters(
    format: &wire::CodecFormat,
) -> Result<RtpCodecParameters, RtpConfigurationError> {
    let parameters =
        wire::sdp::codec_parameters(format).map_err(|_| RtpConfigurationError::Invalid)?;
    Ok(RtpCodecParameters {
        name: Some(parameters.name),
        clock_rate: parameters.clock_rate,
        channels: parameters.channels,
        fmtp: parameters.fmtp,
        feedback: BTreeSet::new(),
    })
}

pub fn feedback_name(value: &str) -> Result<&str, RtpConfigurationError> {
    wire::sdp::feedback_name(value).map_err(|_| RtpConfigurationError::Invalid)
}

pub fn extension_uri(value: &str) -> Result<&str, RtpConfigurationError> {
    wire::sdp::extension_uri(value).map_err(|_| RtpConfigurationError::Invalid)
}
