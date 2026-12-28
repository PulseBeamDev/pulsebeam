#![allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::unwrap_used
)]

use crate::state::*;
use alloc::{string::String, vec};
use prost::Message;
use validation::ValidationError;

fn publication() -> ResourceSpec {
    ResourceSpec {
        settings: Some(ResourceSettings {
            enabled: Some(false),
            receive: None,
        }),
        declaration: Some(resource_spec::Declaration::Publication(PublicationSpec {
            track_id: String::from("cursor"),
            kind: Some(publication_spec::Kind::Data(DataPublication {
                opaque: Some(crate::state::OpaqueOptions::topic(DataDelivery::Lossy)),
                binding: Some(
                    SctpRtpInstance {
                        stream_id: 2,
                        primary: 1,
                        rtcp_sender: 99,
                    }
                    .install(90_000, 1058)
                    .track_binding(),
                ),
            })),
        })),
    }
}

#[test]
fn sctp_coordinates_are_independent_of_topic_delivery() {
    fn specification(parameters: SctpRtpInstance, delivery: DataDelivery) -> ResourceSpec {
        let mut spec = publication();
        let Some(resource_spec::Declaration::Publication(publication)) = spec.declaration.as_mut()
        else {
            panic!("publication fixture")
        };
        let Some(publication_spec::Kind::Data(data)) = publication.kind.as_mut() else {
            panic!("DATA fixture")
        };
        data.opaque = Some(crate::state::OpaqueOptions::topic(delivery));
        data.binding = Some(parameters.install(90_000, 1058).track_binding());
        spec
    }
    let fmt = SctpRtpInstance {
        stream_id: 7,
        primary: 3,
        rtcp_sender: 99,
    };
    let requested = specification(fmt, DataDelivery::Lossy);
    assert_eq!(
        fmt.install(90_000, 1058).rtp_scope(),
        Some(crate::data_endpoint::SctpRtpScope {
            stream_id: 7,
            ssrc: core::num::NonZeroU32::new(3).unwrap(),
            rtcp_sender: core::num::NonZeroU32::new(99).unwrap(),
            payload_type: 110,
            plaintext_bytes: 1_058,
        })
    );
    assert_eq!(validation::validate_spec(&requested), Ok(()));
    let bytes = requested.encode_to_vec();
    assert_eq!(ResourceSpec::decode(bytes.as_slice()).unwrap(), requested);
    assert_ne!(bytes, publication().encode_to_vec());
    for rejected in [
        SctpRtpInstance {
            rtcp_sender: 0,
            ..fmt
        },
        SctpRtpInstance {
            rtcp_sender: fmt.primary,
            ..fmt
        },
        SctpRtpInstance { primary: 0, ..fmt },
        SctpRtpInstance {
            stream_id: 1,
            ..fmt
        },
        SctpRtpInstance {
            stream_id: 65535,
            ..fmt
        },
        SctpRtpInstance {
            stream_id: 0,
            ..fmt
        },
    ] {
        assert_eq!(
            validation::validate_spec(&specification(rejected, DataDelivery::Lossy)),
            Err(ValidationError::Binding)
        );
    }
    assert_eq!(
        validation::validate_spec(&specification(fmt, DataDelivery::Ordered)),
        Ok(())
    );
}

#[test]
fn data_binding_requires_a_negotiated_transport() {
    let spec = &mut publication();
    let Some(resource_spec::Declaration::Publication(publication)) = spec.declaration.as_mut()
    else {
        panic!("publication fixture")
    };
    let Some(publication_spec::Kind::Data(data)) = publication.kind.as_mut() else {
        panic!("DATA fixture")
    };
    let active = data.binding.replace(TrackBinding::default());
    assert_eq!(
        validation::validate_spec(spec),
        Err(ValidationError::Binding)
    );
    let Some(resource_spec::Declaration::Publication(publication)) = spec.declaration.as_mut()
    else {
        panic!("publication fixture")
    };
    let Some(publication_spec::Kind::Data(data)) = publication.kind.as_mut() else {
        panic!("DATA fixture")
    };
    data.binding = active;
    assert_eq!(validation::validate_spec(spec), Ok(()));
}

fn rtp() -> RtpParameters {
    RtpParameters {
        extmap_allow_mixed: Some(true),
        mid: String::from("0"),
        codec: Some(RtpCodecParameters {
            payload_type: Some(0),
            rtx_payload_type: None,
            feedback: vec![RtcpFeedback::TransportCc.into()],
            format: Some(
                CodecFormat::from(codec_format::Codec::Opus(OpusParameters::default())).into(),
            ),
        }),
        header_extensions: vec![
            RtpHeaderExtensionParameters {
                uri: RtpHeaderExtensionType::RtpHeaderExtensionMid.into(),
                id: 1,
            },
            RtpHeaderExtensionParameters {
                uri: RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01.into(),
                id: 4,
            },
        ],
        encodings: vec![RtpEncodingParameters {
            require_descriptor: false,
            ssrc: Some(0),
            rtx_ssrc: None,
            rid: String::new(),
            scalability_mode: None,
        }],
        rtcp: Some(RtcpParameters {
            cname: String::from("audio"),
            reduced_size: false,
        }),
    }
}

#[test]
fn rtp_presence_and_source_coordinates_are_not_conflated_with_zero() {
    let mut binding = rtp();
    let mut spec = publication();
    spec.declaration = Some(resource_spec::Declaration::Publication(PublicationSpec {
        track_id: String::from("mic"),
        kind: Some(publication_spec::Kind::Audio(AudioPublication {
            binding: Some(TrackBinding {
                transport: Some(track_binding::Transport::Rtp(binding.clone())),
            }),
        })),
    }));
    assert_eq!(
        ResourceSpec::decode(spec.encode_to_vec().as_slice()).unwrap(),
        spec
    );
    assert_eq!(
        validation::validate_rtp(&binding, TrackKind::Audio, true),
        Ok(())
    );
    binding.encodings[0].ssrc = None;
    assert_eq!(
        validation::validate_rtp(&binding, TrackKind::Audio, true),
        Err(ValidationError::Binding)
    );
    binding.encodings[0].ssrc = Some(0);
    binding.codec.as_mut().unwrap().payload_type = None;
    assert_eq!(
        validation::validate_rtp(&binding, TrackKind::Audio, true),
        Err(ValidationError::Binding)
    );
    for pt in [64, 95, 128] {
        binding.codec.as_mut().unwrap().payload_type = Some(pt);
        assert_eq!(
            validation::validate_rtp(&binding, TrackKind::Audio, true),
            Err(ValidationError::Binding)
        );
    }
    binding = rtp();
    binding.mid = String::from("invalid:mid");
    assert_eq!(
        validation::validate_rtp(&binding, TrackKind::Audio, true),
        Err(ValidationError::Binding)
    );
    binding = rtp();
    binding.codec.as_mut().unwrap().rtx_payload_type = Some(1);
    assert_eq!(
        validation::validate_rtp(&binding, TrackKind::Audio, true),
        Err(ValidationError::Binding)
    );
    binding.encodings[0].rtx_ssrc = Some(0);
    assert_eq!(
        validation::validate_rtp(&binding, TrackKind::Audio, true),
        Err(ValidationError::Binding)
    );
    binding.encodings[0].rtx_ssrc = Some(1);
    assert_eq!(
        validation::validate_rtp(&binding, TrackKind::Audio, true),
        Ok(())
    );
    binding
        .header_extensions
        .push(binding.header_extensions[0].clone());
    assert_eq!(
        validation::validate_rtp(&binding, TrackKind::Audio, true),
        Err(ValidationError::Binding)
    );
}

#[test]
fn rtp_validity_does_not_select_congestion_control() {
    let mut binding = rtp();
    binding.codec.as_mut().unwrap().feedback.clear();
    binding.header_extensions.retain(|extension| {
        extension.uri != RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01.as_str()
    });
    assert_eq!(
        validation::validate_rtp(&binding, TrackKind::Audio, true),
        Ok(())
    );

    binding
        .codec
        .as_mut()
        .unwrap()
        .feedback
        .push("future-cc".into());
    binding
        .header_extensions
        .push(RtpHeaderExtensionParameters {
            id: 4,
            uri: "urn:example:future-cc".into(),
        });
    for publication in [false, true] {
        assert_eq!(
            validation::validate_rtp(&binding, TrackKind::Audio, publication),
            Ok(())
        );
    }
}

#[test]
fn receive_replacements_preserve_explicit_zero_and_reject_not_clamp() {
    let spec = |options| ResourceSpec {
        settings: Some(ResourceSettings {
            enabled: Some(true),
            receive: Some(resource_settings::Receive::Video(options)),
        }),
        declaration: Some(resource_spec::Declaration::Subscription(SubscriptionSpec {
            publication_id: String::from("opaque-track"),
            kind: TrackKind::Video as i32,
            source_room: String::from("room"),
            binding: Some(TrackBinding {
                transport: Some(track_binding::Transport::Rtp(RtpParameters {
                    codec: Some(RtpCodecParameters {
                        format: Some(
                            CodecFormat::from(codec_format::Codec::Vp8(Vp8Parameters {})).into(),
                        ),
                        ..rtp().codec.unwrap()
                    }),
                    ..rtp()
                })),
            }),
        })),
    };
    let defaults = VideoReceiveOptions::default();
    assert_eq!(validation::validate_spec(&spec(defaults)), Ok(()));
    for decode_target in [0, 31] {
        let explicit = VideoReceiveOptions {
            decode_target: Some(decode_target),
            ..defaults
        };
        assert_eq!(validation::validate_spec(&spec(explicit)), Ok(()));
    }
    for invalid in [
        VideoReceiveOptions {
            max_height: Some(0),
            ..defaults
        },
        VideoReceiveOptions {
            min_height: Some(20),
            max_height: Some(10),
            ..defaults
        },
        VideoReceiveOptions {
            min_fps: Some(241),
            ..defaults
        },
        VideoReceiveOptions {
            priority: Some(0),
            ..defaults
        },
        VideoReceiveOptions {
            decode_target: Some(32),
            ..defaults
        },
    ] {
        assert_eq!(
            validation::validate_spec(&spec(invalid)),
            Err(ValidationError::Settings)
        );
    }
}

#[test]
fn immutable_declarations_use_codec_defaults_without_reassociating_sources() {
    let video = |binding: RtpParameters| ResourceSpec {
        settings: Some(ResourceSettings {
            enabled: Some(true),
            receive: None,
        }),
        declaration: Some(resource_spec::Declaration::Publication(PublicationSpec {
            track_id: String::from("camera"),
            kind: Some(publication_spec::Kind::Video(VideoPublication {
                binding: Some(TrackBinding {
                    transport: Some(track_binding::Transport::Rtp(binding)),
                }),
            })),
        })),
    };
    let mut binding = rtp();
    binding
        .header_extensions
        .push(RtpHeaderExtensionParameters {
            uri: RtpHeaderExtensionType::RtpHeaderExtensionRid.into(),
            id: 2,
        });
    binding.codec.as_mut().unwrap().format = Some(
        CodecFormat::from(codec_format::Codec::Vp9(Vp9Parameters { profile_id: None })).into(),
    );
    binding
        .codec
        .as_mut()
        .unwrap()
        .feedback
        .push(RtcpFeedback::Nack.into());
    let original = video(binding.clone());
    let mut explicit = binding.clone();
    explicit.codec.as_mut().unwrap().format = Some(
        CodecFormat::from(codec_format::Codec::Vp9(Vp9Parameters {
            profile_id: Some(0),
        }))
        .into(),
    );
    explicit.codec.as_mut().unwrap().feedback.reverse();
    explicit.header_extensions.reverse();
    let mut equivalent = video(explicit);
    equivalent.settings.as_mut().unwrap().enabled = Some(false);
    assert_eq!(validation::validate_spec(&original), Ok(()));
    assert_eq!(validation::validate_spec(&equivalent), Ok(()));
    assert!(validation::declarations_equivalent(&original, &equivalent));
    assert!(validation::declarations_equivalent(&equivalent, &original));
    assert!(!validation::settings_equivalent(
        original.settings.as_ref().unwrap(),
        equivalent.settings.as_ref().unwrap()
    ));
    let changes: [fn(&mut RtpParameters); 8] = [
        |v| v.mid = String::from("replacement"),
        |v| v.encodings[0].ssrc = Some(1),
        |v| {
            v.codec.as_mut().unwrap().rtx_payload_type = Some(97);
            v.encodings[0].rtx_ssrc = Some(2);
        },
        |v| v.encodings[0].rid = String::from("other"),
        |v| v.encodings[0].scalability_mode = Some(RtpScalabilityMode::L1t1.as_str().into()),
        |v| v.rtcp.as_mut().unwrap().cname = String::from("other"),
        |v| v.rtcp.as_mut().unwrap().reduced_size = true,
        |v| v.header_extensions[0].id = 10,
    ];
    for change in changes {
        let mut changed = binding.clone();
        change(&mut changed);
        let changed = video(changed);
        assert_eq!(validation::validate_spec(&changed), Ok(()));
        assert!(!validation::declarations_equivalent(&original, &changed));
    }
    let subscription = |publication_id: &str| ResourceSpec {
        settings: Some(ResourceSettings {
            enabled: Some(true),
            receive: Some(resource_settings::Receive::Video(
                VideoReceiveOptions::default(),
            )),
        }),
        declaration: Some(resource_spec::Declaration::Subscription(SubscriptionSpec {
            publication_id: String::from(publication_id),
            kind: TrackKind::Video as i32,
            source_room: String::from("room"),
            binding: Some(TrackBinding {
                transport: Some(track_binding::Transport::Rtp(binding.clone())),
            }),
        })),
    };
    assert!(!validation::declarations_equivalent(
        &subscription("source-a"),
        &subscription("source-b")
    ));
    let mut moved_room = subscription("source-a");
    {
        let Some(resource_spec::Declaration::Subscription(spec)) = moved_room.declaration.as_mut()
        else {
            panic!("subscription")
        };
        spec.source_room = String::from("other-room");
    }
    assert!(!validation::declarations_equivalent(
        &subscription("source-a"),
        &moved_room
    ));
    assert_eq!(validation::validate_spec(&moved_room), Ok(()));
    if let Some(resource_spec::Declaration::Subscription(spec)) = moved_room.declaration.as_mut() {
        spec.source_room.clear();
    }
    assert_eq!(
        validation::validate_spec(&moved_room),
        Err(ValidationError::Identity)
    );
    assert!(!validation::declarations_equivalent(
        &original,
        &subscription("source-a")
    ));

    let data = &publication();
    let mut moved = data.clone();
    let Some(resource_spec::Declaration::Publication(p)) = &mut moved.declaration else {
        panic!("publication")
    };
    let Some(publication_spec::Kind::Data(d)) = &mut p.kind else {
        panic!("data")
    };
    let Some(track_binding::Transport::Sctp(sctp)) = d.binding.as_mut().unwrap().transport.as_mut()
    else {
        panic!("sctp")
    };
    sctp.instance.as_mut().unwrap().stream_id = 3;
    assert!(!validation::declarations_equivalent(data, &moved));
}

#[test]
fn mutable_defaults_do_not_erase_codec_parameter_presence() {
    let settings = |options| ResourceSettings {
        enabled: Some(false),
        receive: Some(resource_settings::Receive::Video(options)),
    };
    let default = settings(VideoReceiveOptions::default());
    let mut options = VideoReceiveOptions {
        priority: Some(1),
        ..VideoReceiveOptions::default()
    };
    assert!(validation::settings_equivalent(
        &default,
        &settings(options)
    ));
    options.decode_target = Some(0);
    assert!(!validation::settings_equivalent(
        &default,
        &settings(options)
    ));
    options.decode_target = None;
    options.priority = Some(2);
    assert!(!validation::settings_equivalent(
        &default,
        &settings(options)
    ));
    let opus = |dtx| {
        CodecFormat::from(codec_format::Codec::Opus(OpusParameters {
            dtx,
            ..OpusParameters::default()
        }))
    };
    assert!(!validation::formats_equivalent(
        &opus(None),
        &opus(Some(false))
    ));
    let format = |parameters| CodecFormat::from(codec_format::Codec::Opus(parameters));
    for parameters in [
        OpusParameters {
            max_playback_rate_hz: Some(48000),
            ..OpusParameters::default()
        },
        OpusParameters {
            max_capture_rate_hz: Some(48000),
            ..OpusParameters::default()
        },
    ] {
        let explicit = format(parameters);
        assert_ne!(opus(None), explicit);
        assert!(validation::formats_equivalent(&opus(None), &explicit));
        assert!(validation::formats_equivalent(&explicit, &opus(None)));
    }
    let changes: [fn(&mut OpusParameters); 6] = [
        |v| v.stereo = Some(false),
        |v| v.source_stereo = Some(false),
        |v| v.in_band_fec = Some(false),
        |v| v.constant_bitrate = Some(false),
        |v| v.max_average_bitrate_bps = Some(510000),
        |v| v.min_packet_time_ms = Some(10),
    ];
    for change in changes {
        let mut parameters = OpusParameters::default();
        change(&mut parameters);
        assert!(!validation::formats_equivalent(
            &opus(None),
            &format(parameters)
        ));
    }
    assert!(!validation::formats_equivalent(
        &opus(None),
        &format(OpusParameters {
            max_playback_rate_hz: Some(16000),
            ..OpusParameters::default()
        })
    ));
    let h264 = |asymmetry| {
        CodecFormat::from(codec_format::Codec::H264(H264Parameters {
            profile_level_id: Some(0x42e01f),
            level_asymmetry_allowed: asymmetry,
        }))
    };
    assert!(validation::formats_equivalent(
        &h264(None),
        &h264(Some(false))
    ));
    assert!(!validation::formats_equivalent(
        &h264(None),
        &h264(Some(true))
    ));
}

#[test]
fn opus_playback_does_not_equate_bindings_or_guess_other_profiles() {
    use validation::rtp_receiver_compatible as accepts;

    let stock = CodecFormat::stock_opus();
    let mut stereo = CodecFormat::stereo_opus();
    stereo.parameters.reverse();
    assert!(!validation::formats_equivalent(&stock, &stereo));
    assert!(accepts(&stock, &stereo));
    assert!(accepts(&stereo, &stock));

    for (base, other, key, value) in [
        (&stock, &stereo, "minptime", "20"),
        (&stereo, &stock, "stereo", "0"),
        (&stereo, &stock, "maxplaybackrate", "16000"),
        (&stereo, &stock, "useinbandfec", "0"),
    ] {
        let mut changed = base.clone();
        changed
            .parameters
            .iter_mut()
            .find(|p| p.name == key)
            .unwrap()
            .value = value.into();
        assert!(!accepts(&changed, other));
        assert!(!accepts(other, &changed));
    }
    let mutations: [fn(&mut CodecFormat); 4] = [
        |v| v.clock_rate = 16000,
        |v| v.channels = Some(1),
        |v| v.parameters.retain(|p| p.name != "useinbandfec"),
        |v| {
            v.parameters.push(CodecParameter {
                name: "extra".into(),
                value: "1".into(),
            });
        },
    ];
    for mutate in mutations {
        let mut changed = stereo.clone();
        mutate(&mut changed);
        assert!(!accepts(&changed, &stock));
        assert!(!accepts(&stock, &changed));
    }
}

#[test]
fn capability_identity_uses_typed_defaults_without_guessing_unsupported_formats() {
    let default = CodecFormat::from(codec_format::Codec::Vp9(Vp9Parameters { profile_id: None }));
    let explicit = CodecFormat::from(codec_format::Codec::Vp9(Vp9Parameters {
        profile_id: Some(0),
    }));
    assert!(validation::formats_equivalent(&default, &explicit));
    let capability = |format| RtpCodecCapability {
        format: Some(format),
        feedback: vec![RtcpFeedback::TransportCc.into()],
        rtx_supported: false,
        scalability_modes: vec![],
    };
    let mut caps = RtpCapabilities {
        codecs: vec![capability(default)],
        header_extensions: vec![
            RtpHeaderExtensionType::RtpHeaderExtensionMid.into(),
            RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01.into(),
            RtpHeaderExtensionType::RtpHeaderExtensionVideoLayersAllocation.into(),
        ],
        rtcp_modes: vec![RtcpMode::Compound.into()],
    };
    assert_eq!(validation::validate_capabilities(&caps), Ok(()));
    caps.codecs.push(capability(explicit));
    assert_eq!(
        validation::validate_capabilities(&caps),
        Err(ValidationError::Capability)
    );
    assert_eq!(
        validation::validate_format(&CodecFormat::default()),
        Err(ValidationError::Format)
    );
    let future_format = CodecFormat {
        mime_type: "video/future-codec".into(),
        clock_rate: u32::MAX,
        channels: None,
        parameters: vec![CodecParameter {
            name: "future-hint".into(),
            value: "1".into(),
        }],
    };
    assert_eq!(future_format.known_codec(), None);
    let unknown = Track {
        publication_id: String::from("track"),
        participant_id: String::from("participant"),
        room_id: String::from("room"),
        track_id: String::from("camera"),
        kind: Some(track::Kind::Video(VideoTrack {
            av1_whole_source: false,
            guarantees_video_dd: false,
            format: Some(future_format.clone()),
        })),
    };
    assert_eq!(validation::validate_track(&unknown), Ok(()));
    let mut whole = unknown.clone();
    let Some(track::Kind::Video(video)) = whole.kind.as_mut() else {
        panic!("video source");
    };
    video.av1_whole_source = true;
    assert_eq!(
        validation::validate_track(&whole),
        Err(ValidationError::Format)
    );
    whole.kind = Some(track::Kind::Video(VideoTrack {
        format: CodecFormat::stock("video/av1"),
        av1_whole_source: true,
        guarantees_video_dd: false,
    }));
    assert_eq!(validation::validate_track(&whole), Ok(()));
    caps.codecs.pop();
    caps.codecs.push(capability(future_format));
    caps.header_extensions
        .push("urn:future:optional-extension".into());
    caps.codecs[0].feedback.push("future-feedback".into());
    assert_eq!(validation::validate_capabilities(&caps), Ok(()));
    let mut missing = unknown;
    missing.kind = Some(track::Kind::Video(VideoTrack::default()));
    assert_eq!(
        validation::validate_track(&missing),
        Err(ValidationError::Format)
    );
}

#[test]
fn selector_slices_bound_geometry_and_validate_membership() {
    let mut spec = ResourceSpec {
        declaration: Some(resource_spec::Declaration::SubscriptionSelector(
            SubscriptionSelectorSpec {
                kind: Some(TrackKind::Video as i32),
                ..Default::default()
            },
        )),
        settings: Some(ResourceSettings {
            enabled: Some(true),
            receive: None,
        }),
    };
    let validate = |spec: &ResourceSpec, status: SelectorMatchStatus, offset, total, matches| {
        let page = ControlSelectorPage {
            cut: u64::MAX,
            status: status as i32,
            offset,
            total,
            matches,
        };
        validation::validate_selector_page(&page)?;
        validation::selector_page_matches(spec, None, &page)
            .then_some(())
            .ok_or(ValidationError::Identity)
    };
    let addresses = |count| {
        (0..count)
            .map(|index| LogicalSourceAddress {
                room: "r".repeat(36),
                participant_id: "p".repeat(36),
                kind: TrackKind::Video as i32,
                track_id: alloc::format!("video{index:031}"),
            })
            .collect::<alloc::vec::Vec<_>>()
    };
    let complete = SelectorMatchStatus::Complete;
    let total = validation::MAX_SELECTOR_MATCHES;
    let slice = validation::MAX_SELECTOR_SLICE_MATCHES;
    let wire_total = u32::try_from(total).unwrap();
    for (index, addresses) in addresses(total).chunks(slice).enumerate() {
        assert!(
            validate(
                &spec,
                complete,
                u32::try_from(index * slice).unwrap(),
                wire_total,
                addresses.to_vec(),
            )
            .is_ok()
        );
    }
    assert!(validate(&spec, complete, 0, wire_total + 1, addresses(1)).is_err());
    assert!(validate(&spec, complete, 0, wire_total, addresses(slice + 1)).is_err());
    assert!(validate(&spec, complete, 3, 3, addresses(1)).is_err());
    assert!(validate(&spec, complete, 0, 1, addresses(0)).is_err());
    let mut duplicate = addresses(1);
    duplicate.push(duplicate[0].clone());
    assert!(validate(&spec, complete, 0, 2, duplicate).is_err());
    let mut mismatch = addresses(1);
    mismatch[0].kind = TrackKind::Audio as i32;
    assert!(validate(&spec, complete, 0, 1, mismatch).is_err());
    let pending = SelectorMatchStatus::Pending;
    assert!(validate(&spec, pending, 0, 0, addresses(0)).is_err());
    assert!(validate(&spec, pending, 0, 1, addresses(1)).is_err());
    assert!(validate(&spec, SelectorMatchStatus::Overflow, 0, 1, addresses(1)).is_err());
    assert!(
        validate(
            &spec,
            SelectorMatchStatus::Overflow,
            0,
            wire_total,
            addresses(1)
        )
        .is_ok()
    );
    let set_selector = |spec: &mut ResourceSpec, selector| {
        spec.declaration = Some(resource_spec::Declaration::SubscriptionSelector(selector));
    };
    let source = LogicalSourceAddress {
        room: "stage".into(),
        participant_id: "alice".into(),
        kind: TrackKind::Video as i32,
        track_id: "camera".into(),
    };
    let exact = SubscriptionSelectorSpec {
        project_id: None,
        room: Some(source.room.clone()),
        participant_id: Some(source.participant_id.clone()),
        kind: Some(source.kind),
        track_id: Some(source.track_id.clone()),
    };
    let check = |spec: &ResourceSpec, source| validate(spec, complete, 0, 1, vec![source]);
    set_selector(&mut spec, exact.clone());
    assert!(check(&spec, source.clone()).is_ok());
    let other_publisher = LogicalSourceAddress {
        participant_id: "bob".into(),
        ..source.clone()
    };
    assert!(check(&spec, other_publisher.clone()).is_err());

    set_selector(
        &mut spec,
        SubscriptionSelectorSpec {
            participant_id: None,
            ..exact.clone()
        },
    );
    assert!(check(&spec, source.clone()).is_ok());
    assert!(check(&spec, other_publisher).is_ok());
    for not_matched in [
        LogicalSourceAddress {
            room: "backstage".into(),
            ..source.clone()
        },
        LogicalSourceAddress {
            kind: TrackKind::Audio as i32,
            ..source.clone()
        },
        LogicalSourceAddress {
            track_id: "camera-2".into(),
            ..source
        },
    ] {
        assert!(check(&spec, not_matched).is_err());
    }
    set_selector(
        &mut spec,
        SubscriptionSelectorSpec {
            room: Some("room*".into()),
            ..exact
        },
    );
    assert_eq!(
        validation::validate_spec(&spec),
        Err(ValidationError::Identity)
    );
}
