use std::num::NonZeroU64;

use pulsebeam_proto::{
    native_lite::{
        CCFB, Direction, DirectionalCapabilities, ExtensionForm, InvalidProfile, PayloadFormat,
        ProfileTable, RtpProfile,
    },
    state::{self as wire, validation},
};
use pulsebeam_rtc::{PacketFeedbackKind, RtpCapabilities, RtpCodecCapability};

pub(in crate::control) const CONTROL_PT: u8 = 126;
pub(in crate::control) const CONTROL_RTX_PT: u8 = 127;
pub(in crate::control) const MID_EXTENSION_ID: u8 = 1;

pub(crate) fn select(
    offer: &DirectionalCapabilities,
) -> Result<(ProfileTable, RtpCapabilities), InvalidProfile> {
    offer.validate()?;
    let edge = super::capabilities();
    let mut profiles = Vec::new();
    let mut rtc = RtpCapabilities {
        codecs: Vec::new(),
        extensions: Default::default(),
        feedback: PacketFeedbackKind::Rfc8888,
        limits: Default::default(),
    };
    for direction in [Direction::ClientToEdge, Direction::EdgeToClient] {
        let offered = offer.get(direction);
        let extension_form = [ExtensionForm::Mixed, ExtensionForm::OneByte]
            .into_iter()
            .find(|form| offered.extension_forms.contains(form))
            .ok_or(InvalidProfile)?;
        let rtcp_mode = [wire::RtcpMode::ReducedSize, wire::RtcpMode::Compound]
            .into_iter()
            .find(|mode| {
                offered
                    .rtp
                    .rtcp_modes
                    .iter()
                    .any(|value| value == mode.as_str())
            })
            .ok_or(InvalidProfile)?;
        let mid = wire::RtpHeaderExtensionType::RtpHeaderExtensionMid.as_str();
        if !offered.rtp.header_extensions.iter().any(|uri| uri == mid) {
            return Err(InvalidProfile);
        }
        let header_extensions: Vec<_> = edge
            .header_extensions
            .iter()
            .enumerate()
            .filter(|(_, uri)| {
                uri.as_str()
                    != wire::RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01.as_str()
                    && offered.rtp.header_extensions.contains(uri)
            })
            .map(|(index, uri)| {
                Ok(wire::RtpHeaderExtensionParameters {
                    id: u32::from(MID_EXTENSION_ID)
                        .checked_add(u32::try_from(index).map_err(|_| InvalidProfile)?)
                        .ok_or(InvalidProfile)?,
                    uri: uri.clone(),
                })
            })
            .collect::<Result<_, InvalidProfile>>()?;
        rtc.extensions.extend(
            header_extensions
                .iter()
                .map(|extension| extension.uri.clone()),
        );
        let mut payload_types = 96..CONTROL_PT;
        for supported in &edge.codecs {
            let Some(format) = &supported.format else {
                continue;
            };
            let Some(codec) = offered.rtp.codecs.iter().find(|codec| {
                codec.feedback.iter().any(|value| value == CCFB)
                    && codec
                        .format
                        .as_ref()
                        .is_some_and(|value| validation::formats_equivalent(value, format))
            }) else {
                continue;
            };
            let mut parameters = super::codec_parameters(format).map_err(|_| InvalidProfile)?;
            let repair = supported.rtx_supported
                && codec.rtx_supported
                && codec
                    .feedback
                    .iter()
                    .any(|value| value == wire::RtcpFeedback::Nack.as_str());
            parameters.feedback.insert(CCFB.into());
            for feedback in &supported.feedback {
                if matches!(
                    wire::RtcpFeedback::try_from(feedback.as_str()),
                    Ok(wire::RtcpFeedback::NackPli | wire::RtcpFeedback::CcmFir)
                ) && codec.feedback.contains(feedback)
                    || repair && feedback == wire::RtcpFeedback::Nack.as_str()
                {
                    parameters.feedback.insert(feedback.clone());
                }
            }
            let payload_type = payload_types.next().ok_or(InvalidProfile)?;
            let rtx_payload_type = repair
                .then(|| payload_types.next().ok_or(InvalidProfile))
                .transpose()?;
            profiles.push(RtpProfile {
                id: u32::try_from(profiles.len().saturating_add(1)).map_err(|_| InvalidProfile)?,
                direction,
                format: PayloadFormat::Media {
                    codec: format.clone(),
                },
                payload_type,
                rtx_payload_type,
                header_extensions: header_extensions.clone(),
                extension_form,
                rtcp_mode,
                feedback: parameters.feedback.iter().cloned().collect(),
            });
            rtc.codecs.push(RtpCodecCapability { parameters, repair });
        }
    }
    Ok((ProfileTable::new(profiles)?, rtc))
}

pub(crate) fn media_capabilities(table: &ProfileTable) -> wire::RtpCapabilities {
    let mut codecs: Vec<wire::RtpCodecCapability> = Vec::new();
    let mut header_extensions = std::collections::BTreeSet::new();
    let mut rtcp_modes = std::collections::BTreeSet::new();
    for profile in table.iter() {
        let Some(mut selected) = profile.media_capability() else {
            continue;
        };
        if let Some(codec) = codecs
            .iter_mut()
            .find(|codec| codec.format == selected.format)
        {
            selected
                .feedback
                .retain(|feedback| !codec.feedback.contains(feedback));
            codec.feedback.extend(selected.feedback);
            codec.rtx_supported |= selected.rtx_supported;
        } else {
            codecs.push(selected);
        }
        header_extensions.extend(
            profile
                .header_extensions
                .iter()
                .map(|extension| extension.uri.clone()),
        );
        rtcp_modes.insert(profile.rtcp_mode.as_str().to_owned());
    }
    wire::RtpCapabilities {
        codecs,
        header_extensions: header_extensions.into_iter().collect(),
        rtcp_modes: rtcp_modes.into_iter().collect(),
    }
}

pub(crate) fn resolve_media(
    table: &ProfileTable,
    intent: &wire::ControlIntent,
    instance: &wire::LiteRtpInstance,
) -> Result<(wire::ResourceSpec, NonZeroU64), wire::FailureCode> {
    use wire::{
        FailureCode::InvalidConfiguration as Invalid, control_intent::Action,
        resource_spec::Declaration,
    };
    let (direction, id, settings) = match intent.action.as_ref() {
        Some(Action::Publication(value)) => {
            (Direction::ClientToEdge, value.profile_id, &value.settings)
        }
        Some(Action::Subscription(value)) => {
            (Direction::EdgeToClient, value.profile_id, &value.settings)
        }
        _ => return Err(Invalid),
    };
    let profile = table.get(id, direction).ok_or(Invalid)?;
    let PayloadFormat::Media { codec } = &profile.format else {
        return Err(Invalid);
    };
    if profile.rtx_payload_type.is_some() != instance.repair.is_some()
        || instance.mid == pulsebeam_rtc::CONTROL_MID
    {
        return Err(Invalid);
    }
    let audio = validation::validate_format(codec).map_err(|_| Invalid)?;
    let binding = wire::TrackBinding {
        transport: Some(wire::track_binding::Transport::Rtp(wire::RtpParameters {
            mid: instance.mid.clone(),
            codec: Some(wire::RtpCodecParameters {
                payload_type: Some(u32::from(profile.payload_type)),
                rtx_payload_type: profile.rtx_payload_type.map(u32::from),
                feedback: profile.feedback.clone(),
                format: Some(codec.clone()),
            }),
            header_extensions: profile.header_extensions.clone(),
            encodings: vec![wire::RtpEncodingParameters {
                ssrc: Some(instance.primary),
                rtx_ssrc: instance.repair,
                ..Default::default()
            }],
            rtcp: Some(wire::RtcpParameters {
                cname: instance.cname.clone(),
                reduced_size: profile.rtcp_mode == wire::RtcpMode::ReducedSize,
            }),
            extmap_allow_mixed: Some(profile.extension_form == ExtensionForm::Mixed),
        })),
    };
    let declaration = match intent.action.as_ref() {
        Some(Action::Publication(value)) => Declaration::Publication(wire::PublicationSpec {
            track_id: value.name.clone(),
            kind: Some(if audio {
                wire::publication_spec::Kind::Audio(wire::AudioPublication {
                    binding: Some(binding),
                })
            } else {
                wire::publication_spec::Kind::Video(wire::VideoPublication {
                    binding: Some(binding),
                })
            }),
        }),
        Some(Action::Subscription(value)) => Declaration::Subscription(wire::SubscriptionSpec {
            publication_id: value.publication_id.clone(),
            kind: if audio {
                wire::TrackKind::Audio
            } else {
                wire::TrackKind::Video
            }
            .into(),
            binding: Some(binding),
            source_room: value.room.clone(),
        }),
        _ => return Err(Invalid),
    };
    Ok((
        wire::ResourceSpec {
            settings: *settings,
            declaration: Some(declaration),
        },
        NonZeroU64::new(intent.resource).ok_or(Invalid)?,
    ))
}
