use std::num::{NonZeroU16, NonZeroU64};

use pulsebeam_proto::{
    native_lite::{
        Direction, ExtensionForm, InvalidProfile, MAX_RTP_PROFILES, PayloadFormat, RtpProfile,
        WebResourceBootstrap,
    },
    state as wire,
};
use pulsebeam_rtc::{MediaDirection, RtpTemplate};

pub(crate) fn resolve_media(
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
        Some(Action::Publication(value)) if value.data_delivery.is_none() => (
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

pub(crate) fn resolve_bytes(
    profile: &RtpProfile,
    intent: &wire::ControlIntent,
    attachment: Option<&wire::WebByteInstance>,
    installed: Option<&wire::SctpDataV1Parameters>,
) -> Result<wire::ResourceSpec, wire::FailureCode> {
    use wire::{
        FailureCode::InvalidConfiguration as Invalid, control_intent::Action,
        resource_spec::Declaration,
    };
    let action = intent.action.as_ref().ok_or(Invalid)?;
    let (direction, delivery, settings) = match action {
        Action::Publication(value) => {
            (Direction::ClientToEdge, value.data_delivery, value.settings)
        }
        Action::Subscription(value) => {
            (Direction::EdgeToClient, value.data_delivery, value.settings)
        }
        Action::Retire(_) | Action::Selector(_) => return Err(Invalid),
    };
    if !profile.same_envelope(&RtpProfile::sctp_byte_record(profile.id, direction)) {
        return Err(Invalid);
    }
    let delivery = delivery.ok_or(Invalid)?;
    let mode = match wire::DataDelivery::try_from(delivery).map_err(|_| Invalid)? {
        wire::DataDelivery::Latest => wire::DataV1Delivery::Latest,
        wire::DataDelivery::Lossy => wire::DataV1Delivery::Unreliable,
        wire::DataDelivery::Ordered => wire::DataV1Delivery::Reliable,
        _ => return Err(Invalid),
    };
    let parameters = match (attachment, installed) {
        (Some(instance), None) => wire::SctpDataV1Parameters {
            stream_id: Some(instance.stream_id),
            channel_incarnation: u64::from(instance.primary),
            delivery: mode.into(),
            packet_format: pulsebeam_proto::data_endpoint::FABRIC_PACKET,
            rtp_ssrc: instance.primary,
        },
        (None, Some(current)) if current.delivery == i32::from(mode) => *current,
        _ => return Err(Invalid),
    };
    let binding = Some(wire::TrackBinding {
        transport: Some(wire::track_binding::Transport::SctpDataV1(parameters)),
    });
    let declaration = match action {
        Action::Publication(publication) => Declaration::Publication(wire::PublicationSpec {
            track_id: publication.name.clone(),
            kind: Some(wire::publication_spec::Kind::Data(wire::DataPublication {
                delivery,
                binding,
                capture_clock: None,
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

pub(crate) fn bootstrap(
    connection: crate::entity::ConnectionId,
    templates: Vec<RtpTemplate>,
) -> Result<WebResourceBootstrap, InvalidProfile> {
    let [_, _, _, _, _, _, _, _, a, b, c, d, e, f, g, h] = *connection.as_bytes();
    let generation =
        NonZeroU64::new(u64::from_be_bytes([a, b, c, d, e, f, g, h])).ok_or(InvalidProfile)?;
    let media_packet_bytes = u16::try_from(pulsebeam_core::fabric::MAX_WAN_RTP_BYTES)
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
        let kind = if parameters.name == "opus" {
            "audio"
        } else {
            "video"
        };
        let mut profile = RtpProfile {
            id: 1,
            direction,
            format: PayloadFormat::Media {
                codec: wire::CodecFormat {
                    mime_type: format!("{kind}/{}", parameters.name),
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
    for direction in [Direction::ClientToEdge, Direction::EdgeToClient] {
        if profiles.len() == MAX_RTP_PROFILES {
            return Err(InvalidProfile);
        }
        let id = u32::try_from(profiles.len().saturating_add(1)).map_err(|_| InvalidProfile)?;
        profiles.push(RtpProfile::sctp_byte_record(id, direction));
    }
    let bootstrap = WebResourceBootstrap {
        generation,
        media_packet_bytes,
        profiles,
    };
    bootstrap.applied_profiles()?;
    Ok(bootstrap)
}
