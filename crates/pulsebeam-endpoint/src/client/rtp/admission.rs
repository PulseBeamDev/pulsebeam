pub mod policy;
#[cfg(test)]
use crate::client::rtp::capabilities;
#[cfg(any(test, feature = "test-utils"))]
use crate::client::rtp::transport_capabilities;
use crate::client::rtp::{codec_parameters, extension_uri, feedback_name};
use pulsebeam_proto::state::{self as wire, validation};
#[cfg(any(test, feature = "test-utils"))]
use pulsebeam_rtc::RtpConfigurationPatch;
use pulsebeam_rtc::{RtpCodecParameters, RtpConfigurationError};
#[cfg(any(test, feature = "test-utils"))]
pub fn initialize(
    connection: &mut pulsebeam_rtc::RtcConnection,
    capabilities: &wire::RtpCapabilities,
) -> Result<(), RtpConfigurationError> {
    connection.set_rtp_capabilities(transport_capabilities(capabilities)?)?;
    connection.update_rtp(RtpConfigurationPatch::default())
}

#[derive(Clone, Copy)]
pub struct Admission<'a> {
    pub capabilities: &'a wire::RtpCapabilities,
    pub compiler: Option<&'a pulsebeam_rtc::RtpBindingCompiler>,
}

impl<'a> Admission<'a> {
    #[cfg(any(test, feature = "test-utils"))]
    pub fn fixture(capabilities: &'a wire::RtpCapabilities) -> Self {
        Self {
            capabilities,
            compiler: None,
        }
    }

    fn compile(
        self,
        binding: pulsebeam_rtc::RtpBinding,
    ) -> Result<pulsebeam_rtc::CompiledRtpBinding, wire::FailureCode> {
        if let Some(compiler) = self.compiler {
            return compiler.compile(binding).map_err(failure_code);
        }
        #[cfg(any(test, feature = "test-utils"))]
        {
            pulsebeam_rtc::RtpBindingCompiler::new(
                transport_capabilities(self.capabilities).map_err(failure_code)?,
            )
            .and_then(|compiler| compiler.compile(binding))
            .map_err(failure_code)
        }
        #[cfg(not(any(test, feature = "test-utils")))]
        Err(wire::FailureCode::InternalFailure)
    }
}

fn deferred_native_video_mode(mime: &str, mode: wire::RtpScalabilityMode) -> bool {
    use wire::RtpScalabilityMode::*;
    matches!(mime, "video/av1" | "video/vp9")
        && matches!(mode, L2t3KeyShift | L3t2KeyShift | L3t3KeyShift)
        || mime == "video/av1" && matches!(mode, S3t1 | S3t1h | S3t2 | S3t2h | S3t3 | S3t3h)
}

pub fn publication_binding(
    parameters: &wire::RtpParameters,
    kind: wire::TrackKind,
    capabilities: &wire::RtpCapabilities,
) -> Result<pulsebeam_rtc::RtpBinding, wire::FailureCode> {
    binding(parameters, kind, capabilities, true)
}

pub fn receiving_binding(
    parameters: &wire::RtpParameters,
    kind: wire::TrackKind,
    capabilities: &wire::RtpCapabilities,
) -> Result<pulsebeam_rtc::RtpBinding, wire::FailureCode> {
    binding(parameters, kind, capabilities, false)
}

fn binding(
    parameters: &wire::RtpParameters,
    kind: wire::TrackKind,
    capabilities: &wire::RtpCapabilities,
    publication: bool,
) -> Result<pulsebeam_rtc::RtpBinding, wire::FailureCode> {
    use wire::FailureCode as Failure;
    validation::validate_rtp(parameters, kind, publication)
        .map_err(|_| Failure::InvalidConfiguration)?;
    let codec = parameters
        .codec
        .as_ref()
        .ok_or(Failure::InvalidConfiguration)?;
    let rtcp = parameters
        .rtcp
        .as_ref()
        .ok_or(Failure::InvalidConfiguration)?;
    let mode = if rtcp.reduced_size {
        wire::RtcpMode::ReducedSize
    } else {
        wire::RtcpMode::Compound
    };
    if !capabilities
        .rtcp_modes
        .iter()
        .any(|value| value == mode.as_str())
        || parameters
            .header_extensions
            .iter()
            .any(|extension| !capabilities.header_extensions.contains(&extension.uri))
    {
        return Err(Failure::Unsupported);
    }
    let selected = if let Some(wire::rtp_codec_parameters::Format::OpaqueClockRate(clock_rate)) =
        codec.format
    {
        RtpCodecParameters::opaque(clock_rate, codec.feedback.iter().cloned().collect())
    } else {
        let format = codec.media_format().ok_or(Failure::InvalidConfiguration)?;
        // The fixed RTC backend currently admits exact normalized format envelopes.
        // This is not directional source/decoder compatibility or an intersection.
        let capability = capabilities
            .codecs
            .iter()
            .find(|capability| {
                capability
                    .format
                    .as_ref()
                    .is_some_and(|supported| validation::formats_equivalent(format, supported))
            })
            .ok_or(Failure::Unsupported)?;
        if codec.rtx_payload_type.is_some() && !capability.rtx_supported
            || codec
                .feedback
                .iter()
                .any(|item| !capability.feedback.contains(item))
            || parameters.encodings.iter().any(|encoding| {
                encoding.scalability_mode.as_deref().is_some_and(|mode| {
                    match validation::negotiated_video_mode(format, capability, mode) {
                        Ok(mode) => {
                            publication
                                && deferred_native_video_mode(&format.mime_type, mode.mode())
                        }
                        Err(_) => true,
                    }
                })
            })
        {
            return Err(Failure::Unsupported);
        }
        let mut selected = codec_parameters(format).map_err(failure_code)?;
        selected.feedback = codec
            .feedback
            .iter()
            .map(|value| feedback_name(value).map(str::to_owned))
            .collect::<Result<_, _>>()
            .map_err(failure_code)?;
        selected
    };
    Ok(pulsebeam_rtc::RtpBinding {
        extmap_allow_mixed: parameters.extmap_allow_mixed,
        mid: parameters.mid.clone(),
        kind: match kind {
            wire::TrackKind::Audio => pulsebeam_rtc::MediaKind::Audio,
            wire::TrackKind::Video => pulsebeam_rtc::MediaKind::Video,
            wire::TrackKind::Data => pulsebeam_rtc::MediaKind::Data,
            _ => return Err(Failure::InvalidConfiguration),
        },
        codec: pulsebeam_rtc::RtpCodec {
            payload_type: u8::try_from(codec.payload_type.ok_or(Failure::InvalidConfiguration)?)
                .map_err(|_| Failure::InvalidConfiguration)?,
            repair_payload_type: codec
                .rtx_payload_type
                .map(u8::try_from)
                .transpose()
                .map_err(|_| Failure::InvalidConfiguration)?,
            parameters: selected,
        },
        rtcp: pulsebeam_rtc::RtcpParameters {
            cname: rtcp.cname.clone(),
            reduced_size: rtcp.reduced_size,
        },
        extensions: parameters
            .header_extensions
            .iter()
            .map(|extension| {
                Ok(pulsebeam_rtc::RtpExtensionMapping {
                    id: u8::try_from(extension.id).map_err(|_| Failure::InvalidConfiguration)?,
                    uri: extension_uri(&extension.uri)
                        .map_err(failure_code)?
                        .to_owned(),
                })
            })
            .collect::<Result<_, Failure>>()?,
        encodings: parameters
            .encodings
            .iter()
            .map(|encoding| {
                Ok(pulsebeam_rtc::RtpEncoding {
                    primary: encoding.ssrc.ok_or(Failure::InvalidConfiguration)?,
                    repair: encoding.rtx_ssrc,
                    rid: (!encoding.rid.is_empty()).then(|| encoding.rid.clone()),
                    active: false,
                })
            })
            .collect::<Result<_, Failure>>()?,
    })
}

pub fn failure_code(error: RtpConfigurationError) -> wire::FailureCode {
    crate::client::policy::ExecutionFailureKind::from(error).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_mode_requires_the_selected_format_and_advertised_intersection() {
        let mut capabilities = capabilities();
        let mut rtp = wire::RtpParameters {
            mid: "camera".into(),
            codec: Some(wire::RtpCodecParameters {
                payload_type: Some(96),
                feedback: vec![wire::RtcpFeedback::TransportCc.into()],
                format: Some(wire::CodecFormat::stock_h264().into()),
                ..Default::default()
            }),
            header_extensions: vec![wire::RtpHeaderExtensionParameters {
                uri: wire::RtpHeaderExtensionType::RtpHeaderExtensionMid.into(),
                id: 1,
            }],
            encodings: vec![wire::RtpEncodingParameters {
                ssrc: Some(42),
                ..Default::default()
            }],
            rtcp: Some(wire::RtcpParameters {
                cname: "source".into(),
                reduced_size: false,
            }),
            ..Default::default()
        };
        assert!(publication_binding(&rtp, wire::TrackKind::Video, &capabilities).is_ok());
        rtp.encodings[0].scalability_mode = Some("L1T3".into());
        assert!(publication_binding(&rtp, wire::TrackKind::Video, &capabilities).is_ok());
        rtp.encodings[0].scalability_mode = Some("L1T2".into());
        assert!(publication_binding(&rtp, wire::TrackKind::Video, &capabilities).is_err());
        for capability in &mut capabilities.codecs {
            if capability.format.as_ref() == Some(&wire::CodecFormat::stock_h264()) {
                capability.scalability_modes.push("S3T3h".into());
            }
        }
        rtp.encodings[0].scalability_mode = Some("S3T3h".into());
        assert!(publication_binding(&rtp, wire::TrackKind::Video, &capabilities).is_err());
    }

    #[test]
    fn native_publication_rejects_deferred_modes_without_redefining_negotiation() {
        let mut capabilities = wire::RtpCapabilities {
            codecs: ["video/av1", "video/vp9"]
                .into_iter()
                .map(|mime| wire::RtpCodecCapability {
                    format: wire::CodecFormat::stock(mime),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let mid = wire::RtpHeaderExtensionType::RtpHeaderExtensionMid.as_str();
        capabilities.header_extensions.push(mid.into());
        capabilities
            .rtcp_modes
            .push(wire::RtcpMode::Compound.into());
        for mime in ["video/av1", "video/vp9"] {
            let capability = capabilities
                .codecs
                .iter_mut()
                .find(|codec| {
                    codec
                        .format
                        .as_ref()
                        .is_some_and(|format| format.mime_type == mime)
                })
                .unwrap();
            let format = capability.format.clone().unwrap();
            let shifted = ["L2T3_KEY_SHIFT", "L3T2_KEY_SHIFT", "L3T3_KEY_SHIFT"];
            let s3 = ["S3T1", "S3T1h", "S3T2", "S3T2h", "S3T3", "S3T3h"];
            let cases = ["L1T1", "L2T2_KEY_SHIFT"]
                .into_iter()
                .map(|mode| (mode, true))
                .chain(shifted.into_iter().map(|mode| (mode, false)))
                .chain(s3.into_iter().map(|mode| (mode, mime == "video/vp9")))
                .collect::<Vec<_>>();
            capability.scalability_modes = cases.iter().map(|(mode, _)| (*mode).into()).collect();
            for (mode, admitted) in cases {
                let rtp = wire::RtpParameters {
                    mid: "camera".into(),
                    header_extensions: vec![wire::RtpHeaderExtensionParameters {
                        uri: mid.into(),
                        id: 1,
                    }],
                    codec: Some(wire::RtpCodecParameters {
                        payload_type: Some(96),
                        format: Some(format.clone().into()),
                        ..Default::default()
                    }),
                    encodings: vec![wire::RtpEncodingParameters {
                        ssrc: Some(42),
                        scalability_mode: Some(mode.into()),
                        ..Default::default()
                    }],
                    rtcp: Some(wire::RtcpParameters {
                        cname: "source".into(),
                        reduced_size: false,
                    }),
                    ..Default::default()
                };
                assert!(
                    receiving_binding(&rtp, wire::TrackKind::Video, &capabilities).is_ok(),
                    "{mime} {mode} must remain negotiable"
                );
                let result = publication_binding(&rtp, wire::TrackKind::Video, &capabilities);
                if admitted {
                    assert!(result.is_ok(), "{mime} {mode}: {result:?}");
                } else {
                    assert_eq!(
                        result.unwrap_err(),
                        wire::FailureCode::Unsupported,
                        "{mime} {mode}"
                    );
                }
            }
        }
    }
}
