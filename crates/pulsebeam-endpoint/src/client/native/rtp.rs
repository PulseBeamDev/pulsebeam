use pulsebeam_proto::{
    native::{
        CCFB, Direction, DirectionalCapabilities, ExtensionForm, InvalidProfile, PayloadFormat,
        ProfileTable, RtpProfile,
    },
    state::{self as wire, validation},
};
use pulsebeam_rtc::{PacketFeedbackKind, RtpCapabilities, RtpCodecCapability};

pub const MID_EXTENSION_ID: u8 = 1;

pub fn select(
    offer: &DirectionalCapabilities,
) -> Result<(ProfileTable, RtpCapabilities), InvalidProfile> {
    offer.validate()?;
    use wire::RtpScalabilityMode::{L1t1, L1t3};
    let mut edge = crate::client::rtp::capabilities();
    edge.codecs.push(crate::client::rtp::video_capability(
        "video/vp8",
        CCFB,
        [L1t1, L1t3],
    ));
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
        let mut payload_types = pulsebeam_proto::native::ControlBinding::MEDIA_TYPES;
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
            let mut parameters =
                crate::client::rtp::codec_parameters(format).map_err(|_| InvalidProfile)?;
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
        for opaque in offered
            .opaque
            .iter()
            .filter(|profile| profile.feedback.iter().any(|item| item == CCFB))
        {
            let repair = opaque.rtx_supported
                && opaque
                    .feedback
                    .iter()
                    .any(|item| item == wire::RtcpFeedback::Nack.as_str());
            let mut feedback = std::collections::BTreeSet::from([CCFB.to_owned()]);
            if repair {
                feedback.insert(wire::RtcpFeedback::Nack.as_str().to_owned());
            }
            let pli = wire::RtcpFeedback::NackPli.as_str();
            if opaque.feedback.iter().any(|item| item == pli) {
                feedback.insert(pli.to_owned());
            }
            let parameters =
                pulsebeam_rtc::RtpCodecParameters::opaque(opaque.clock_rate.into(), feedback);
            let payload_type = payload_types.next().ok_or(InvalidProfile)?;
            let rtx_payload_type = repair
                .then(|| payload_types.next().ok_or(InvalidProfile))
                .transpose()?;
            profiles.push(RtpProfile {
                id: u32::try_from(profiles.len().saturating_add(1)).map_err(|_| InvalidProfile)?,
                direction,
                format: PayloadFormat::Opaque {
                    clock_rate: opaque.clock_rate,
                },
                payload_type,
                rtx_payload_type,
                header_extensions: header_extensions
                    .iter()
                    .filter(|extension| validation::opaque_extension(&extension.uri))
                    .cloned()
                    .collect(),
                extension_form,
                rtcp_mode,
                feedback: parameters.feedback.iter().cloned().collect(),
            });
            rtc.codecs.push(RtpCodecCapability { parameters, repair });
        }
    }
    Ok((ProfileTable::new(profiles)?, rtc))
}

#[test]
fn h264_levels_are_selected_independently_in_each_direction() {
    use pulsebeam_proto::native::DirectionCapabilities;

    let offer = |level: u32| {
        let mut codec = crate::client::rtp::video_capability("video/h264", CCFB, []);
        codec.format = Some(wire::CodecFormat::from(wire::codec_format::Codec::H264(
            wire::H264Parameters {
                profile_level_id: Some(0x42e000 | level),
                level_asymmetry_allowed: Some(true),
            },
        )));
        DirectionCapabilities {
            rtp: wire::RtpCapabilities {
                codecs: vec![codec],
                header_extensions: vec![wire::RtpHeaderExtensionType::RtpHeaderExtensionMid.into()],
                rtcp_modes: vec![wire::RtcpMode::ReducedSize.into()],
            },
            extension_forms: vec![ExtensionForm::Mixed],
            opaque: vec![],
        }
    };
    for (send, receive) in [(40, 31), (31, 40), (41, 31)] {
        let capabilities = DirectionalCapabilities {
            client_to_edge: offer(send),
            edge_to_client: offer(receive),
        };
        let (profiles, rtc) = select(&capabilities).unwrap();
        pulsebeam_rtc::RtpBindingCompiler::new(rtc).unwrap();
        for (direction, level) in [
            (Direction::ClientToEdge, send),
            (Direction::EdgeToClient, receive),
        ] {
            let mut selected = profiles.for_direction(direction);
            if level != 41 {
                let profile = selected.next().unwrap();
                let expected = capabilities.get(direction).rtp.codecs[0]
                    .format
                    .clone()
                    .unwrap();
                assert_eq!(profile.format, PayloadFormat::Media { codec: expected });
                assert!(profile.rtx_payload_type.is_some());
            }
            assert!(selected.next().is_none());
        }
    }
}

pub fn media_capabilities(table: &ProfileTable) -> wire::RtpCapabilities {
    let mut codecs: Vec<wire::RtpCodecCapability> = Vec::new();
    let mut header_extensions = std::collections::BTreeSet::new();
    let mut rtcp_modes = std::collections::BTreeSet::new();
    for profile in table.iter() {
        header_extensions.extend(
            profile
                .header_extensions
                .iter()
                .map(|extension| extension.uri.clone()),
        );
        rtcp_modes.insert(profile.rtcp_mode.as_str().to_owned());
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
    }
    wire::RtpCapabilities {
        codecs,
        header_extensions: header_extensions.into_iter().collect(),
        rtcp_modes: rtcp_modes.into_iter().collect(),
    }
}

fn native_instance(parameters: &wire::RtpParameters) -> Option<wire::NativeRtpInstance> {
    let [encoding] = parameters.encodings.as_slice() else {
        return None;
    };
    Some(wire::NativeRtpInstance {
        require_descriptor: encoding.require_descriptor,
        mid: parameters.mid.clone(),
        primary: encoding.ssrc?,
        repair: encoding.rtx_ssrc,
        cname: parameters.rtcp.as_ref()?.cname.clone(),
    })
}

pub(in crate::client) fn attach(
    profile: &RtpProfile,
    intent: &wire::ControlIntent,
    attachment: Option<&wire::resource_request::Attachment>,
    installed: Option<&wire::track_binding::Transport>,
) -> Result<wire::ResourceSpec, wire::FailureCode> {
    use wire::{
        FailureCode::InvalidConfiguration as Invalid, resource_request::Attachment,
        track_binding::Transport,
    };
    match (attachment, installed) {
        (Some(Attachment::Native(cold)), None) => resolve_media(profile, intent, cold),
        (None, Some(Transport::Rtp(parameters))) => resolve_media(
            profile,
            intent,
            &native_instance(parameters).ok_or(Invalid)?,
        ),
        _ => Err(Invalid),
    }
}

pub fn resolve_media(
    profile: &RtpProfile,
    intent: &wire::ControlIntent,
    instance: &wire::NativeRtpInstance,
) -> Result<wire::ResourceSpec, wire::FailureCode> {
    use wire::{
        FailureCode::InvalidConfiguration as Invalid, control_intent::Action,
        resource_spec::Declaration,
    };
    let settings = match intent.action.as_ref() {
        Some(Action::Publication(value)) => value.settings,
        Some(Action::Subscription(value)) => value.settings,
        _ => return Err(Invalid),
    };
    if instance.mid == pulsebeam_rtc::CONTROL_MID {
        return Err(Invalid);
    }
    let (kind, codec) = match &profile.format {
        PayloadFormat::Media { codec } => {
            let audio = validation::validate_format(codec).map_err(|_| Invalid)?;
            (
                if audio {
                    wire::TrackKind::Audio
                } else {
                    wire::TrackKind::Video
                },
                codec.clone().into(),
            )
        }
        PayloadFormat::Opaque { clock_rate } => (
            wire::TrackKind::Data,
            wire::rtp_codec_parameters::Format::OpaqueClockRate((*clock_rate).into()),
        ),
    };
    let binding = wire::TrackBinding {
        transport: Some(wire::track_binding::Transport::Rtp(wire::RtpParameters {
            mid: instance.mid.clone(),
            codec: Some(wire::RtpCodecParameters {
                payload_type: Some(u32::from(profile.payload_type)),
                rtx_payload_type: profile.rtx_payload_type.map(u32::from),
                feedback: profile.feedback.clone(),
                format: Some(codec),
            }),
            header_extensions: profile.header_extensions.clone(),
            encodings: vec![wire::RtpEncodingParameters {
                ssrc: Some(instance.primary),
                rtx_ssrc: instance.repair,
                require_descriptor: instance.require_descriptor,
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
            kind: Some(match (kind, value.opaque) {
                (wire::TrackKind::Audio, None) => {
                    wire::publication_spec::Kind::Audio(wire::AudioPublication {
                        binding: Some(binding),
                    })
                }
                (wire::TrackKind::Video, None) => {
                    wire::publication_spec::Kind::Video(wire::VideoPublication {
                        binding: Some(binding),
                    })
                }
                (wire::TrackKind::Data, Some(opaque)) => {
                    wire::publication_spec::Kind::Data(wire::DataPublication {
                        opaque: Some(opaque),
                        binding: Some(binding),
                    })
                }
                _ => return Err(Invalid),
            }),
        }),
        Some(Action::Subscription(value)) => Declaration::Subscription(wire::SubscriptionSpec {
            publication_id: value.publication_id.clone(),
            kind: kind.into(),
            binding: Some(binding),
            source_room: value.room.clone(),
        }),
        _ => return Err(Invalid),
    };
    Ok(wire::ResourceSpec {
        settings,
        declaration: Some(declaration),
    })
}
