use std::num::{NonZeroU16, NonZeroU64};

use pulsebeam_proto::{
    native::{
        Direction, ExtensionForm, InvalidProfile, MAX_RTP_PROFILES, PayloadFormat, RtpProfile,
        WebResourceBootstrap,
    },
    state as wire,
};
use pulsebeam_rtc::{MediaDirection, RtpTemplate};

pub(in crate::client) fn attach(
    profile: &pulsebeam_proto::native::RtpProfile,
    budget: std::num::NonZeroUsize,
    intent: &wire::ControlIntent,
    attachment: Option<&wire::resource_request::Attachment>,
    installed: Option<&wire::track_binding::Transport>,
) -> Result<wire::ResourceSpec, wire::FailureCode> {
    use wire::{
        FailureCode::InvalidConfiguration as Invalid, resource_request::Attachment,
        track_binding::Transport,
    };
    match (attachment, installed) {
        (Some(Attachment::Sctp(attached)), None) => {
            resolve_sctp(profile, budget, intent, Some(attached), None)
        }
        (Some(Attachment::Web(attached)), None) => {
            resolve_media(profile, intent, Some(attached), None)
        }
        (None, Some(Transport::Sctp(installed))) => {
            resolve_sctp(profile, budget, intent, None, Some(installed))
        }
        (None, Some(Transport::Rtp(installed))) => {
            resolve_media(profile, intent, None, Some(installed))
        }
        _ => Err(Invalid),
    }
}

fn resolve_media(
    profile: &RtpProfile,
    intent: &wire::ControlIntent,
    attached: Option<&wire::WebRtpInstance>,
    installed: Option<&wire::RtpParameters>,
) -> Result<wire::ResourceSpec, wire::FailureCode> {
    use wire::{
        FailureCode::InvalidConfiguration as Invalid, control_intent::Action,
        publication_spec::Kind, resource_spec::Declaration, track_binding::Transport,
    };
    let rebuilt;
    let instance = match (attached, installed) {
        (Some(instance), None) => instance,
        (None, Some(current)) => {
            rebuilt = wire::WebRtpInstance::try_from(current).map_err(|_| Invalid)?;
            &rebuilt
        }
        _ => return Err(Invalid),
    };
    let parameters = profile.attach_web_media(instance).map_err(|_| Invalid)?;
    if installed.is_some_and(|current| current != &parameters) {
        return Err(Invalid);
    }
    let PayloadFormat::Media { codec } = &profile.format else {
        return Err(Invalid);
    };
    if codec.mime_type == "video/vp9"
        && matches!(intent.action, Some(Action::Publication(_)))
        && parameters
            .encodings
            .iter()
            .any(|encoding| encoding.scalability_mode.is_none())
    {
        return Err(wire::FailureCode::Unsupported);
    }
    let audio = wire::validation::validate_format(codec).map_err(|_| Invalid)?;
    let binding = Some(wire::TrackBinding {
        transport: Some(Transport::Rtp(parameters)),
    });
    let (settings, declaration) = match intent.action.as_ref() {
        Some(Action::Publication(value)) if value.opaque.is_none() => (
            value.settings,
            Declaration::Publication(wire::PublicationSpec {
                track_id: value.name.clone(),
                kind: Some(if audio {
                    Kind::Audio(wire::AudioPublication { binding })
                } else {
                    Kind::Video(wire::VideoPublication { binding })
                }),
            }),
        ),
        Some(Action::Subscription(value)) => (
            value.settings,
            Declaration::Subscription(wire::SubscriptionSpec {
                publication_id: value.publication_id.clone(),
                kind: if audio {
                    wire::TrackKind::Audio
                } else {
                    wire::TrackKind::Video
                }
                .into(),
                binding,
                source_room: value.room.clone(),
            }),
        ),
        _ => return Err(Invalid),
    };
    Ok(wire::ResourceSpec {
        settings,
        declaration: Some(declaration),
    })
}

fn resolve_sctp(
    profile: &RtpProfile,
    budget: std::num::NonZeroUsize,
    intent: &wire::ControlIntent,
    attachment: Option<&wire::SctpRtpInstance>,
    installed: Option<&wire::SctpRtpParameters>,
) -> Result<wire::ResourceSpec, wire::FailureCode> {
    use wire::{
        FailureCode::InvalidConfiguration as Invalid, control_intent::Action,
        resource_spec::Declaration,
    };
    let action = intent.action.as_ref().ok_or(Invalid)?;
    let (direction, settings) = match action {
        Action::Publication(value) => (Direction::ClientToEdge, value.settings),
        Action::Subscription(value) => (Direction::EdgeToClient, value.settings),
        Action::Retire(_) | Action::Selector(_) => return Err(Invalid),
    };
    let PayloadFormat::Opaque { clock_rate } = profile.format else {
        return Err(Invalid);
    };
    if profile.direction != direction {
        return Err(Invalid);
    }
    let clock_rate = u32::from(clock_rate);
    let instance = match (attachment, installed) {
        (Some(instance), None) => *instance,
        (None, Some(binding)) if binding.clock_rate == clock_rate => {
            binding.instance.ok_or(Invalid)?
        }
        _ => return Err(Invalid),
    };
    let parameters = instance.install(
        clock_rate,
        u16::try_from(budget.get()).map_err(|_| Invalid)?,
    );
    parameters.rtp_scope().ok_or(Invalid)?;
    if installed.is_some_and(|old| *old != parameters) {
        return Err(Invalid);
    }
    let binding = Some(parameters.track_binding());
    let declaration = match action {
        Action::Publication(publication) => Declaration::Publication(wire::PublicationSpec {
            track_id: publication.name.clone(),
            kind: Some(wire::publication_spec::Kind::Data(wire::DataPublication {
                opaque: publication.opaque,
                binding,
            })),
        }),
        Action::Subscription(subscription) => Declaration::Subscription(wire::SubscriptionSpec {
            publication_id: subscription.publication_id.clone(),
            source_room: subscription.room.clone(),
            kind: wire::TrackKind::Data.into(),
            binding,
        }),
        Action::Retire(_) | Action::Selector(_) => return Err(Invalid),
    };
    Ok(wire::ResourceSpec {
        settings,
        declaration: Some(declaration),
    })
}

pub fn bootstrap(
    connection: pulsebeam_core::identity::ConnectionId,
    templates: Vec<RtpTemplate>,
    channel_limit: usize,
) -> Result<WebResourceBootstrap, InvalidProfile> {
    let [_, _, _, _, _, _, _, _, a, b, c, d, e, f, g, h] = *connection.as_bytes();
    let generation =
        NonZeroU64::new(u64::from_be_bytes([a, b, c, d, e, f, g, h])).ok_or(InvalidProfile)?;
    let media_packet_bytes = u16::try_from(pulsebeam_core::fabric::MAX_GCM_RTP_BYTES)
        .ok()
        .and_then(NonZeroU16::new)
        .ok_or(InvalidProfile)?;
    let mut profiles: Vec<RtpProfile> = Vec::new();
    for template in templates {
        let direction = match template.direction {
            MediaDirection::ReceiveOnly => Direction::ClientToEdge,
            MediaDirection::SendOnly => Direction::EdgeToClient,
            _ => return Err(InvalidProfile),
        };
        let mut extensions = template.extensions;
        extensions.sort_unstable_by_key(|extension| extension.id);
        let extension_form = if template.allow_mixed_extensions {
            ExtensionForm::Mixed
        } else if extensions.iter().any(|extension| extension.id > 14) {
            ExtensionForm::TwoByte
        } else {
            ExtensionForm::OneByte
        };
        let codec = template.codec;
        let parameters = codec.parameters;
        let name = parameters.name.ok_or(InvalidProfile)?;
        let kind = if name == "opus" { "audio" } else { "video" };
        let mut profile = RtpProfile {
            id: 1,
            direction,
            format: PayloadFormat::Media {
                codec: wire::CodecFormat {
                    mime_type: format!("{kind}/{name}"),
                    clock_rate: parameters.clock_rate,
                    channels: parameters.channels.map(u32::from),
                    parameters: parameters
                        .fmtp
                        .into_iter()
                        .map(|(name, value)| wire::CodecParameter { name, value })
                        .collect(),
                },
            },
            payload_type: codec.payload_type,
            rtx_payload_type: codec.repair_payload_type,
            header_extensions: extensions
                .into_iter()
                .map(|extension| wire::RtpHeaderExtensionParameters {
                    uri: extension.uri,
                    id: u32::from(extension.id),
                })
                .collect(),
            extension_form,
            rtcp_mode: if template.reduced_size_rtcp {
                wire::RtcpMode::ReducedSize
            } else {
                wire::RtcpMode::Compound
            },
            feedback: parameters.feedback.into_iter().collect(),
        };
        if profiles.iter().any(|prior| prior.same_envelope(&profile)) {
            continue;
        }
        if profiles.len() == MAX_RTP_PROFILES {
            return Err(InvalidProfile);
        }
        profile.id = u32::try_from(profiles.len().saturating_add(1)).map_err(|_| InvalidProfile)?;
        profiles.push(profile);
    }
    profiles.extend(RtpProfile::sctp_templates(profiles.len())?);
    let bootstrap = WebResourceBootstrap {
        generation,
        media_packet_bytes,
        sctp_packet_bytes: NonZeroU16::new(
            u16::try_from(channel_limit)
                .unwrap_or(u16::MAX)
                .min(pulsebeam_proto::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES),
        )
        .ok_or(InvalidProfile)?,
        profiles,
    };
    bootstrap.applied_profiles()?;
    Ok(bootstrap)
}

use crate::client::rtp::{
    capabilities, capabilities_with_opus, stock_av1_capability, transport_capabilities,
};
pub fn bootstrap_capabilities(offer: &pulsebeam_rtc::ValidatedOffer) -> wire::RtpCapabilities {
    let av1 = av1_rfc8888_capabilities();
    if transport_capabilities(&av1).is_ok_and(|caps| caps.matches_single_video_rfc8888_offer(offer))
    {
        av1
    } else {
        // Select one exact Opus envelope for both Web directions. The
        // stereo preference is not interchangeable with stock minptime.
        if let Some(fmtp) = offer.audio_template_fmtp() {
            let stereo = wire::CodecFormat::stereo_opus();
            if fmtp == stereo.parameter_map() {
                return capabilities_with_opus(stereo);
            }
        }
        capabilities()
    }
}

fn av1_rfc8888_capabilities() -> wire::RtpCapabilities {
    wire::RtpCapabilities {
        codecs: vec![stock_av1_capability("ack ccfb")],
        header_extensions: vec![
            wire::RtpHeaderExtensionType::RtpHeaderExtensionMid.into(),
            wire::RtpHeaderExtensionType::RtpHeaderExtensionDependencyDescriptor.into(),
            wire::RtpHeaderExtensionType::RtpHeaderExtensionWebRtcDependencyDescriptor.into(),
            wire::RtpHeaderExtensionType::RtpHeaderExtensionAbsoluteCaptureTime.into(),
        ],
        rtcp_modes: capabilities().rtcp_modes,
    }
}
