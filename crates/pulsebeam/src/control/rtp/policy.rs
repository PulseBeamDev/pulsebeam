use super::{Admission, publication_binding, receiving_binding};
use crate::entity::TrackId;
use crate::media::{Mid, Rid};
use crate::participant::policy::{ReceiverRtpConfiguration, VideoPolicy};
use crate::track::Track;
use pulsebeam_endpoint::client::rtp::negotiated_profile;
use pulsebeam_proto::state::{self as wire, resource_spec};
use pulsebeam_rtc::MediaKind;

pub(crate) fn check_projection(
    facts: wire::DataTrack,
) -> Result<wire::DataTrack, wire::FailureCode> {
    if let Some(limit) = facts.portable_bytes
        && wire::channel_limit(limit)
            .and_then(|bytes| {
                pulsebeam_core::rtp_wire::channel::projected_payload_budget(
                    bytes,
                    facts.require_descriptor,
                    facts.require_capture_time.then_some(16),
                )
            })
            .is_none_or(|n| n == 0)
    {
        return Err(wire::FailureCode::Unsupported);
    }
    Ok(facts)
}

pub(crate) fn publication(
    spec: &wire::ResourceSpec,
    rtp: Admission<'_>,
    enabled: bool,
) -> Result<crate::control::native::RtpPublication, wire::FailureCode> {
    use crate::control::native::RtpPublication;
    use pulsebeam_endpoint::client::native::track_kind;
    use wire::FailureCode::Unsupported;
    let Some(resource_spec::Declaration::Publication(publication)) = &spec.declaration else {
        return Err(Unsupported);
    };
    let (kind, binding, options) = match publication.kind.as_ref().ok_or(Unsupported)? {
        wire::publication_spec::Kind::Audio(audio) => {
            (wire::TrackKind::Audio, &audio.binding, None)
        }
        wire::publication_spec::Kind::Video(video) => {
            (wire::TrackKind::Video, &video.binding, None)
        }
        wire::publication_spec::Kind::Data(data) => (
            wire::TrackKind::Data,
            &data.binding,
            Some(data.opaque.ok_or(wire::FailureCode::InvalidConfiguration)?),
        ),
    };
    let Some(wire::track_binding::Transport::Rtp(parameters)) = binding
        .as_ref()
        .and_then(|binding| binding.transport.as_ref())
    else {
        return Err(Unsupported);
    };
    let track_id =
        TrackId::new(&publication.track_id).map_err(|_| wire::FailureCode::InvalidConfiguration)?;
    let binding = publication_binding(parameters, kind, rtp.capabilities)?;
    // Layered RTC publication requires negotiated dependency metadata.
    let dependency_descriptor = parameters
        .header_extensions
        .iter()
        .any(|extension| pulsebeam_core::dd::URIS.contains(&extension.uri.as_str()));
    use pulsebeam_core::fabric::Profile;
    let profile =
        negotiated_profile(&binding.codec.parameters).ok_or(wire::FailureCode::Unsupported)?;
    let selected = publication_profile(profile, &parameters.encodings)?;
    // An assigned row is not evidence that the Native pairing qualified.
    if matches!(
        selected,
        crate::control::native::PublicationProfile::Pictures(_)
    ) || kind == wire::TrackKind::Audio
        && binding
            .encodings
            .first()
            .is_some_and(|encoding| encoding.rid.is_some())
        || parameters.encodings.iter().any(|encoding| {
            let mode = encoding.scalability_mode.as_deref();
            if profile == Profile::Vp9 && mode.is_some() {
                return !dependency_descriptor || !spatial_dd_mode(mode);
            }
            mode.is_some_and(|mode| {
                mode != wire::RtpScalabilityMode::L1t1.as_str()
                    && !(dependency_descriptor
                        && (profile == Profile::H264
                            && mode == wire::RtpScalabilityMode::L1t3.as_str()
                            || profile == Profile::Av1 && spatial_dd_mode(Some(mode))))
            })
        })
    {
        return Err(wire::FailureCode::Unsupported);
    }
    let opaque = options
        .map(|request| {
            let codec = parameters.codec.as_ref().ok_or(Unsupported)?;
            request
                .admit(
                    binding
                        .codec
                        .parameters
                        .clock_rate
                        .try_into()
                        .map_err(|_| Unsupported)?,
                    &parameters.header_extensions,
                    &codec.feedback,
                    pulsebeam_proto::native::OpaqueService::LowDelay,
                )
                .map_err(|_| Unsupported)
                .and_then(check_projection)
        })
        .transpose()?;
    let described = opaque.is_some_and(|data| data.require_descriptor)
        || kind == wire::TrackKind::Video
            && parameters.encodings.iter().any(|encoding| {
                encoding.require_descriptor
                    || encoding
                        .scalability_mode
                        .as_deref()
                        .is_some_and(|mode| mode != wire::RtpScalabilityMode::L1t1.as_str())
            });
    Ok(RtpPublication {
        track_id,
        kind: track_kind(kind as i32).ok_or(Unsupported)?,
        profile: selected,
        binding: rtp.compile(binding)?,
        format: parameters
            .codec
            .as_ref()
            .and_then(|codec| codec.media_format().cloned()),
        opaque,
        described,
        enabled,
    })
}

fn publication_profile(
    profile: pulsebeam_core::fabric::Profile,
    encodings: &[wire::RtpEncodingParameters],
) -> Result<crate::control::native::PublicationProfile, wire::FailureCode> {
    use crate::control::native::PublicationProfile;
    use pulsebeam_core::fabric::Profile;
    use wire::FailureCode::Unsupported;
    match encodings.len() {
        1 => return Ok(PublicationProfile::Packets(profile)),
        2..=3 => {}
        _ => return Err(Unsupported),
    }
    if encodings.iter().any(|encoding| {
        encoding.require_descriptor
            || encoding
                .scalability_mode
                .as_deref()
                .is_some_and(|mode| mode != wire::RtpScalabilityMode::L1t1.as_str())
    }) {
        return Err(Unsupported);
    }
    let row = match profile {
        Profile::H264 => Profile::H264Independent,
        Profile::Av1 => Profile::Av1Independent,
        Profile::Vp8 | Profile::Vp9 => profile,
        _ => return Err(Unsupported),
    };
    Ok(PublicationProfile::Pictures(row))
}

fn spatial_dd_mode(mode: Option<&str>) -> bool {
    mode.is_some_and(|mode| {
        pulsebeam_endpoint::client::rtp::spatial_dd_modes().any(|spatial| mode == spatial.as_str())
    })
}

pub(crate) fn receiver(
    spec: &wire::ResourceSpec,
    source: &Track,
    rtp: Admission<'_>,
) -> Result<ReceiverRtpConfiguration, wire::FailureCode> {
    let Some(resource_spec::Declaration::Subscription(subscription)) = &spec.declaration else {
        return Err(wire::FailureCode::InvalidConfiguration);
    };
    let Some(wire::track_binding::Transport::Rtp(parameters)) = subscription
        .binding
        .as_ref()
        .and_then(|binding| binding.transport.as_ref())
    else {
        return Err(wire::FailureCode::Incompatible);
    };
    let kind = wire::TrackKind::try_from(subscription.kind)
        .map_err(|_| wire::FailureCode::InvalidConfiguration)?;
    let binding = receiving_binding(parameters, kind, rtp.capabilities)?;
    let profile =
        negotiated_profile(&binding.codec.parameters).ok_or(wire::FailureCode::Unsupported)?;
    let [encoding] = binding.encodings.as_slice() else {
        return Err(wire::FailureCode::InvalidConfiguration);
    };
    let primary = encoding.primary.into();
    let rid = encoding
        .rid
        .as_deref()
        .map(Rid::new)
        .transpose()
        .map_err(|_| wire::FailureCode::Unsupported)?;
    if matches!(source, Track::Audio(_))
        && (profile != pulsebeam_core::fabric::Profile::Opus || encoding.rid.is_some())
    {
        return Err(wire::FailureCode::Unsupported);
    }
    let format = parameters
        .codec
        .as_ref()
        .and_then(wire::RtpCodecParameters::media_format);
    let source_format = match source {
        Track::Audio(audio) if kind == wire::TrackKind::Audio => audio.format.as_ref(),
        Track::Video(video) if kind == wire::TrackKind::Video => video.format.as_ref(),
        Track::Data(data)
            if kind == wire::TrackKind::Data
                && data.facts.clock_rate == binding.codec.parameters.clock_rate
                && (!data.facts.require_capture_time
                    || parameters.header_extensions.iter().any(|ext| {
                        ext.uri
                            == wire::RtpHeaderExtensionType::RtpHeaderExtensionAbsoluteCaptureTime
                                .as_str()
                    })) =>
        {
            None
        }
        _ => return Err(wire::FailureCode::Unsupported),
    };
    if kind != wire::TrackKind::Data
        && source_format.zip(format).is_none_or(|(source, format)| {
            !wire::validation::rtp_receiver_compatible(source, format)
        })
    {
        return Err(wire::FailureCode::Incompatible);
    }
    let selected = source.described();
    if selected
        && (kind == wire::TrackKind::Video && encoding.repair.is_none()
            || !binding
                .extensions
                .iter()
                .any(|extension| pulsebeam_core::dd::URIS.contains(&extension.uri.as_str())))
    {
        return Err(wire::FailureCode::Incompatible);
    }
    let video = receiver_settings(binding.kind, spec, selected)?;
    if !selected && video.is_some_and(|options| options.exact_target.is_some()) {
        return Err(wire::FailureCode::Unsupported);
    }
    let require_exact_fid = !selected && profile == pulsebeam_core::fabric::Profile::Av1;
    if require_exact_fid
        && video.as_ref().is_some_and(|options| {
            options.height_ceiling.is_some()
                || options.minimum_height != 0
                || options.minimum_fps != 0
        })
    {
        return Err(wire::FailureCode::Unsupported);
    }
    let mid = Mid::new(&binding.mid).map_err(|_| wire::FailureCode::Unsupported)?;
    let kind = binding.kind;
    Ok(ReceiverRtpConfiguration {
        require_exact_fid,
        binding: rtp.compile(binding)?,
        mid,
        rid,
        primary,
        kind,
        video,
    })
}

pub(crate) fn receiver_settings(
    kind: MediaKind,
    spec: &wire::ResourceSpec,
    described: bool,
) -> Result<Option<VideoPolicy>, wire::FailureCode> {
    let receive = spec
        .settings
        .as_ref()
        .and_then(|settings| settings.receive.as_ref());
    let layered = kind == MediaKind::Video || kind == MediaKind::Data && described;
    if let Some(receive) = receive {
        match receive {
            wire::resource_settings::Receive::Audio(_) if kind == MediaKind::Audio => {}
            wire::resource_settings::Receive::Video(_) if layered => {}
            _ => return Err(wire::FailureCode::Unsupported),
        }
    }
    if !layered {
        return Ok(None);
    }
    let options = match receive {
        Some(wire::resource_settings::Receive::Video(video)) => *video,
        _ => wire::VideoReceiveOptions::default(),
    };
    let exact_target = options
        .decode_target
        .map(|index| {
            u8::try_from(index)
                .ok()
                .and_then(pulsebeam_core::dd::evidence::DecodeTarget::new)
                .ok_or(wire::FailureCode::InvalidConfiguration)
        })
        .transpose()?;
    Ok(Some(VideoPolicy {
        exact_target,
        height_ceiling: options.max_height,
        minimum_height: options.min_height.unwrap_or(0),
        minimum_fps: options.min_fps.unwrap_or(0),
        priority: options.priority.unwrap_or(1),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire::RtpHeaderExtensionType as Extension;

    #[test]
    fn mixed_opus_requires_the_receivers_own_binding() {
        let (_, mut source) = crate::track::test_utils::make_audio_track(
            crate::entity::fixture_participant_id(),
            crate::entity::ConnectionId::new(),
            Mid::new("source").unwrap(),
        );
        let Track::Audio(audio) = &mut source else {
            panic!()
        };
        audio.format = Some(wire::CodecFormat::stereo_opus());
        let capabilities = pulsebeam_endpoint::client::rtp::capabilities();
        let admit = |format: wire::CodecFormat| {
            let parameters = wire::RtpParameters {
                mid: "voice".into(),
                codec: Some(wire::RtpCodecParameters {
                    payload_type: Some(111),
                    format: Some(format.into()),
                    feedback: vec![wire::RtcpFeedback::TransportCc.into()],
                    ..Default::default()
                }),
                header_extensions: [
                    Extension::RtpHeaderExtensionMid,
                    Extension::RtpHeaderExtensionTransportCcDraft01,
                ]
                .into_iter()
                .zip(1..)
                .map(|(ext, id)| wire::RtpHeaderExtensionParameters {
                    uri: ext.into(),
                    id,
                })
                .collect(),
                encodings: vec![wire::RtpEncodingParameters {
                    ssrc: Some(42),
                    ..Default::default()
                }],
                rtcp: Some(wire::RtcpParameters {
                    cname: "viewer".into(),
                    reduced_size: true,
                }),
                ..Default::default()
            };
            let spec = wire::ResourceSpec {
                declaration: Some(resource_spec::Declaration::Subscription(
                    wire::SubscriptionSpec {
                        kind: wire::TrackKind::Audio.into(),
                        binding: Some(wire::TrackBinding {
                            transport: Some(wire::track_binding::Transport::Rtp(parameters)),
                        }),
                        ..Default::default()
                    },
                )),
                settings: None,
            };
            receiver(&spec, &source, Admission::fixture(&capabilities))
        };
        let stock = wire::CodecFormat::stock_opus();
        let accepted = admit(stock.clone()).unwrap();
        assert_eq!(
            accepted.binding.description().codec.parameters.fmtp,
            stock.parameter_map()
        );
        assert!(matches!(
            admit(wire::CodecFormat::stereo_opus()),
            Err(wire::FailureCode::Unsupported)
        ));
    }

    #[test]
    fn opaque_admission_uses_installed_facts_and_not_clock_or_label() {
        use pulsebeam_endpoint::client::native::rtp as native;
        use pulsebeam_proto::native::{
            CCFB, Direction, DirectionCapabilities, DirectionalCapabilities, ExtensionForm,
            OpaqueCapability, OpaqueClock,
        };
        let direction = DirectionCapabilities {
            rtp: wire::RtpCapabilities {
                codecs: vec![],
                header_extensions: vec![
                    Extension::RtpHeaderExtensionMid.into(),
                    Extension::RtpHeaderExtensionAbsoluteCaptureTime.into(),
                    Extension::RtpHeaderExtensionWebRtcDependencyDescriptor.into(),
                ],
                rtcp_modes: vec![wire::RtcpMode::ReducedSize.into()],
            },
            extension_forms: vec![ExtensionForm::Mixed],
            opaque: [OpaqueClock::Khz48, OpaqueClock::Khz90]
                .map(|clock_rate| OpaqueCapability {
                    clock_rate,
                    feedback: vec![CCFB.into(), wire::RtcpFeedback::NackPli.into()],
                    rtx_supported: false,
                })
                .into(),
        };
        let (profiles, rtc) = native::select(&DirectionalCapabilities {
            client_to_edge: direction.clone(),
            edge_to_client: direction,
        })
        .unwrap();
        let compiler = pulsebeam_rtc::RtpBindingCompiler::new(rtc).unwrap();
        let capabilities = native::media_capabilities(&profiles);
        let admission = Admission {
            compiler: Some(&compiler),
            capabilities: &capabilities,
        };
        let instance = wire::NativeRtpInstance {
            primary: 19,
            mid: "data".into(),
            cname: "sender".into(),
            ..Default::default()
        };
        let profiles: Vec<_> = profiles.for_direction(Direction::ClientToEdge).collect();
        assert_eq!(profiles.len(), 2);
        for (profile, rate) in profiles.into_iter().zip([48_000, 90_000]) {
            let declare = |options| wire::ControlIntent {
                resource: 1,
                revision: 1,
                action: Some(wire::control_intent::Action::Publication(
                    wire::ControlPublication {
                        name: "camera".into(),
                        profile_id: profile.id,
                        settings: Some(wire::ResourceSettings {
                            enabled: Some(true),
                            receive: None,
                        }),
                        opaque: Some(options),
                        binding_id: None,
                    },
                )),
            };
            let prepare = |profile, options| {
                publication(
                    &native::resolve_media(profile, &declare(options), &instance).unwrap(),
                    admission,
                    true,
                )
            };
            let normal = prepare(profile, wire::OpaqueOptions::default()).unwrap();
            assert_eq!(normal.kind, crate::entity::TrackKind::Data);
            let facts = normal.opaque.unwrap();
            assert_eq!(facts.clock_rate, rate);
            assert!(
                !normal.described
                    && !facts.low_delay
                    && !facts.refreshable
                    && facts.topic_delivery.is_none()
            );
            let described = wire::OpaqueOptions {
                portable_bytes: None,
                low_delay: true,
                require_descriptor: true,
                require_capture_time: true,
                refreshable: true,
                topic_delivery: None,
            };
            let mut missing = profile.clone();
            missing.feedback.retain(|f| f == CCFB);
            assert!(prepare(&missing, described).is_err());
            let admitted = prepare(profile, described).unwrap();
            let facts = admitted.opaque.unwrap();
            assert!(
                admitted.described
                    && facts.low_delay
                    && facts.require_capture_time
                    && facts.refreshable
            );
            let spec = wire::ResourceSpec {
                declaration: None,
                settings: Some(wire::ResourceSettings {
                    enabled: Some(true),
                    receive: Some(wire::resource_settings::Receive::Video(
                        wire::VideoReceiveOptions {
                            decode_target: Some(2),
                            max_height: Some(360),
                            ..Default::default()
                        },
                    )),
                }),
            };
            assert!(receiver_settings(MediaKind::Data, &spec, normal.described).is_err());
            let settings = receiver_settings(MediaKind::Data, &spec, admitted.described)
                .unwrap()
                .unwrap();
            assert_eq!(settings.exact_target.unwrap().index(), 2);
            assert_eq!(settings.height_ceiling, Some(360));
        }
    }

    #[test]
    fn independent_rows_resolve_separately_from_the_profile_gate() {
        use crate::control::native::PublicationProfile::{Packets, Pictures};
        use pulsebeam_core::fabric::Profile;
        use wire::FailureCode::Unsupported;
        let mut encodings = Vec::new();
        let encoding = |ssrc| wire::RtpEncodingParameters {
            ssrc: Some(ssrc),
            ..Default::default()
        };
        assert_eq!(
            publication_profile(Profile::H264, &encodings),
            Err(Unsupported)
        );
        encodings.push(encoding(101));
        assert_eq!(
            publication_profile(Profile::H264, &encodings),
            Ok(Packets(Profile::H264))
        );
        assert_eq!(
            publication_profile(Profile::Av1, &encodings),
            Ok(Packets(Profile::Av1))
        );
        for ssrc in [99, 100] {
            encodings.push(encoding(ssrc));
            for (format, row) in [
                (Profile::H264, Profile::H264Independent),
                (Profile::Av1, Profile::Av1Independent),
                (Profile::Vp8, Profile::Vp8),
                (Profile::Vp9, Profile::Vp9),
            ] {
                assert_eq!(publication_profile(format, &encodings), Ok(Pictures(row)));
                assert!(row.payload_types().is_err());
            }
            assert_eq!(
                publication_profile(Profile::Opus, &encodings),
                Err(Unsupported)
            );
        }
        encodings[2].require_descriptor = true;
        assert_eq!(
            publication_profile(Profile::H264, &encodings),
            Err(Unsupported)
        );
        encodings[2].require_descriptor = false;
        encodings.push(encoding(102));
        assert_eq!(
            publication_profile(Profile::H264, &encodings),
            Err(Unsupported)
        );
    }

    #[test]
    fn h264_rejects_multiple_encodings_even_with_dd() {
        let capabilities = pulsebeam_endpoint::client::rtp::capabilities();
        let publish = |encodings: usize, dd: bool| {
            let mut extensions = vec![
                Extension::RtpHeaderExtensionMid,
                Extension::RtpHeaderExtensionTransportCcDraft01,
                Extension::RtpHeaderExtensionRid,
            ];
            if dd {
                extensions.push(Extension::RtpHeaderExtensionDependencyDescriptor);
            }
            let rtp = wire::RtpParameters {
                mid: "camera".into(),
                extmap_allow_mixed: None,
                codec: Some(wire::RtpCodecParameters {
                    payload_type: Some(96),
                    rtx_payload_type: None,
                    format: capabilities.codecs[1].format.clone().map(Into::into),
                    feedback: vec![wire::RtcpFeedback::TransportCc.into()],
                }),
                header_extensions: extensions
                    .into_iter()
                    .zip(1..)
                    .map(|(extension, id)| wire::RtpHeaderExtensionParameters {
                        id,
                        uri: extension.into(),
                    })
                    .collect(),
                encodings: (1..=u32::try_from(encodings).unwrap())
                    .map(|ssrc| wire::RtpEncodingParameters {
                        ssrc: Some(ssrc),
                        rid: format!("v{ssrc}"),
                        ..Default::default()
                    })
                    .collect(),
                rtcp: Some(wire::RtcpParameters {
                    cname: "camera".into(),
                    reduced_size: true,
                }),
            };
            let spec = wire::ResourceSpec {
                settings: None,
                declaration: Some(resource_spec::Declaration::Publication(
                    wire::PublicationSpec {
                        track_id: "camera".into(),
                        kind: Some(wire::publication_spec::Kind::Video(
                            wire::VideoPublication {
                                binding: Some(wire::TrackBinding {
                                    transport: Some(wire::track_binding::Transport::Rtp(rtp)),
                                }),
                            },
                        )),
                    },
                )),
            };
            publication(&spec, Admission::fixture(&capabilities), true).map(|plan| plan.binding)
        };
        assert_eq!(publish(1, false).unwrap().description().encodings.len(), 1);
        assert_eq!(publish(1, true).unwrap().description().encodings.len(), 1);
        for dd in [false, true] {
            assert_eq!(publish(2, dd).unwrap_err(), wire::FailureCode::Unsupported);
        }
    }
}
