use std::{num::NonZeroU16, time::Duration};

use pulsebeam_core::fabric::{MAX_GCM_RTP_BYTES, WireError, media_source::Admission};

use super::*;
use pulsebeam_rtc::CodecProfile;

const ACT: &str = "http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time";
const AL: &str = "urn:ietf:params:rtp-hdrext:ssrc-audio-level";
const ENCRYPT: &str = "urn:ietf:params:rtp-hdrext:encrypt";

fn ext(id: u8, uri: &str, attributes: Option<&str>) -> RtpReceiveExtension {
    RtpReceiveExtension {
        id,
        uri: uri.into(),
        attributes: attributes.map(Box::from),
    }
}

fn limits() -> Limits {
    Limits {
        positions: NonZeroU16::new(64).unwrap(),
        max_age: Duration::from_millis(120),
        max_idle: Duration::from_secs(2),
    }
}

fn h264() -> EndpointBinding {
    EndpointBinding {
        mid: "v".into(),
        rid: Some("h".into()),
        primary_ssrc: 11,
        codec: RtpReceiveCodec {
            feedback: pulsebeam_rtc::RtpReceiveFeedback {
                pli: true,
                ..Default::default()
            },
            payload_type: 102,
            clock_rate: 90_000,
            channels: None,
            profile: Some(CodecProfile::H264 {
                profile_level_id: Some(0x42e01f),
                packetization_mode: 1,
                level_asymmetry_allowed: false,
            }),
        },
        repair: Some(RepairBinding {
            ssrc: 22,
            payload_type: 120,
        }),
        receive_extensions: Box::new([
            ext(12, pulsebeam_core::dd::URI, None),
            ext(10, ACT, None),
            ext(4, ENCRYPT, Some(AL)),
            ext(7, AL, Some("vad=off")),
        ]),
        extension_form: ExtensionForm::TwoByte,
        allow_mixed_extensions: false,
        qualified_extensions: [
            ExtensionKind::DependencyDescriptor,
            ExtensionKind::AbsoluteCaptureTime,
            ExtensionKind::AudioLevel,
        ]
        .into_iter()
        .collect(),
        capture_clock_ssrc: Some(42),
        allow_csrc_stripping: true,
    }
}

fn wire(payload: &[u8], is_repair: bool) -> Wire<'_> {
    Wire {
        header: RtpHeader {
            sequence: 90,
            ssrc: if is_repair { 22 } else { 11 },
            payload_type: if is_repair { 120 } else { 102 },
            timestamp: 100,
            marker: true,
        },
        padding: 0,
        first_csrc: None,
        extension_profile: Some(0x100e),
        is_repair,
        payload,
    }
}

impl RtpIngress {
    // The str0m test sender emits probes on RTX, not on the primary SSRC.
    pub(crate) fn primary_padding(&self, sequence: u64, arrival: Instant) -> MediaIngress<'static> {
        let mut padding = wire(&[], false);
        padding.header.sequence = u16::try_from(sequence & 0xffff).unwrap();
        padding.header.ssrc = self.binding.primary_ssrc;
        padding.header.payload_type = self.binding.codec.payload_type;
        padding.extension_profile = None;
        padding.padding = 4;
        let (_, media) = self.normalize_test(padding, []).unwrap().unwrap();
        MediaIngress {
            arrival,
            position: Position::AuthenticatedPrimary(sequence),
            protected_bytes: None,
            media,
        }
    }

    fn normalize_test<'a>(
        &self,
        wire: Wire<'a>,
        elements: impl IntoIterator<Item = (u8, &'a [u8])>,
    ) -> Result<Option<(u16, Normalized<'a>)>, DropReason> {
        self.normalize_encoding(wire, elements.into_iter())
    }
}

#[test]
fn dd_required_encoding_drops_missing_or_malformed_descriptors() {
    let mut endpoint = h264();
    endpoint.receive_extensions[0].uri = pulsebeam_core::dd::WEBRTC_URI.into();
    let binding = pulsebeam_rtc::RtpReceiveBinding {
        mid: &endpoint.mid,
        rid: endpoint.rid.as_deref(),
        primary_ssrc: endpoint.primary_ssrc,
        primary_codec: &endpoint.codec,
        repair_payload_type: endpoint.repair.map(|repair| repair.payload_type),
        declared_repair_ssrc: endpoint.repair.map(|repair| repair.ssrc),
        receive_extensions: &endpoint.receive_extensions,
        allow_mixed_extensions: true,
    };
    assert!(
        RtpIngress::bind_dd_encoding(pulsebeam_rtc::RtpReceiveBinding {
            receive_extensions: &endpoint.receive_extensions[1..],
            ..binding
        })
        .is_none()
    );
    let stock = RtpIngress::bind_dd_encoding(binding).unwrap();
    let mut raw = endpoint.codec.clone();
    raw.profile = Some(CodecProfile::Opaque);
    raw.clock_rate = 48_000;
    let facts = pulsebeam_proto::state::DataTrack {
        clock_rate: 48_000,
        dependency_descriptor: true,
        require_descriptor: true,
        capture_time: true,
        ..Default::default()
    };
    let opaque = pulsebeam_rtc::RtpReceiveBinding {
        primary_codec: &raw,
        ..binding
    };
    let described = RtpIngress::bind_opaque(opaque, facts).unwrap();
    assert!(
        RtpIngress::bind_opaque(
            pulsebeam_rtc::RtpReceiveBinding {
                receive_extensions: &endpoint.receive_extensions[..1],
                ..opaque
            },
            facts
        )
        .is_none()
    );
    assert_eq!(
        described.emission().service,
        pulsebeam_core::fabric::PacketService::Normal
    );
    assert!(!described.refreshable());
    assert_eq!(&described.binding.codec, opaque.primary_codec);
    let timed = RtpIngress::bind_opaque(
        opaque,
        pulsebeam_proto::state::DataTrack {
            require_capture_time: true,
            refreshable: true,
            low_delay: true,
            ..facts
        },
    )
    .unwrap();
    assert_eq!(
        timed.emission().service,
        pulsebeam_core::fabric::PacketService::LowDelay
    );
    assert!(timed.refreshable());
    let dd = &[0xc0, 0, 1][..];
    let mut datagram_codec = raw.clone();
    datagram_codec.clock_rate = 90_000;
    let mut datagram = RtpIngress::bind_opaque(
        pulsebeam_rtc::RtpReceiveBinding {
            primary_codec: &datagram_codec,
            ..opaque
        },
        pulsebeam_proto::state::DataTrack {
            clock_rate: 90_000,
            require_descriptor: false,
            ..facts
        },
    )
    .unwrap();
    for (bytes, repair) in [(&[3][..], false), (&[0, 90, 3][..], true)] {
        let mut input = wire(bytes, repair);
        input.header.marker = false;
        let (position, media) = datagram
            .normalize_test(input, [(10, &[0; 8][..])])
            .unwrap()
            .unwrap();
        assert_eq!(position, 90);
        assert!(media.marker);
        assert_eq!(media.payload, &[3]);
    }
    check_optional_message_repair(&mut datagram);
    assert!(matches!(
        timed.normalize_test(wire(&[3], false), [(12, dd)]),
        Err(DropReason::MissingCaptureTime)
    ));
    let portable = RtpIngress::bind_opaque(
        opaque,
        pulsebeam_proto::state::DataTrack {
            portable_bytes: Some(1058),
            ..facts
        },
    )
    .unwrap();
    // 12 fixed, 4 extension header, 255 DD + 16 ACT + two 2-byte elements, rounded to 276.
    let exact = [3; 766];
    let over = [3; 767];
    for (payload, expected) in [(exact.as_slice(), true), (over.as_slice(), false)] {
        let extensions = [(12, dd), (10, &[9; 16][..])];
        let result = portable.normalize_test(wire(payload, false), extensions);
        let image = pulsebeam_core::fabric::OwnedPacket::new(
            pulsebeam_core::fabric::Header {
                profile: Profile::Opaque,
                position: 3u32.into(),
                timestamp: 48_000,
                marker: true,
            },
            &[
                Extension {
                    kind: ExtensionKind::DependencyDescriptor,
                    value: dd,
                },
                Extension {
                    kind: ExtensionKind::AbsoluteCaptureTime,
                    value: &[9; 16],
                },
            ],
            bytes::Bytes::copy_from_slice(payload),
        )
        .unwrap();
        assert_eq!(portable.emission().accepts(&image), expected);
        assert!(described.emission().accepts(&image));
        let capture = pulsebeam_clock::deadline::Timing {
            instant: pulsebeam_clock::time::GlobalInstant::from_nanos(1_000_000_000),
            absolute_uncertainty_ns: None,
            quality: pulsebeam_clock::domain::Quality::Degraded,
        };
        for rate in [48_000, 90_000] {
            let emission = crate::fabric::Emission::opaque(pulsebeam_proto::state::DataTrack {
                clock_rate: rate,
                ..facts
            })
            .unwrap();
            let timing = pulsebeam_clock::deadline::PacketTiming::new(
                3,
                emission.capture_rate().unwrap(),
                capture,
            )
            .unwrap();
            assert_eq!(
                timing.capture_for(3, image.header().timestamp),
                (rate == 48_000).then_some(capture)
            );
        }
        if expected {
            assert!(result.unwrap().is_some());
        } else {
            assert!(matches!(result, Err(DropReason::ProjectionTooLarge)));
        }
        assert!(
            described
                .normalize_test(wire(payload, false), extensions)
                .unwrap()
                .is_some()
        );
    }
    for ingress in [stock, described] {
        for (repair, payload) in [(false, &[3][..]), (true, &[0, 9, 3][..])] {
            assert!(matches!(
                ingress.normalize_test(wire(payload, repair), []),
                Err(DropReason::MissingDependencyDescriptor)
            ));
            assert!(matches!(
                ingress.normalize_test(wire(payload, repair), [(12, &[0xc0, 0, 1, 0x80][..])]),
                Err(DropReason::InvalidDependencyDescriptor(_))
            ));
            assert!(
                ingress
                    .normalize_test(wire(payload, repair), [(12, &[0x80, 0, 1][..])])
                    .unwrap()
                    .is_some()
            );
        }
    }
}

fn check_optional_message_repair(ingress: &mut RtpIngress) {
    let start = pulsebeam_runtime::time::Instant::now();
    for (ms, sequence, bytes, descriptor, marker) in [
        (0, 90, &[3][..], &[0x80, 0, 10, 0x80, 1, 0xfc, 0][..], false),
        (2, 92, &[5], &[0x40, 0, 10], true),
        (9, 91, &[0, 91, 4], &[0, 0, 10], false),
    ] {
        let repair = sequence == 91;
        let mut packet = wire(bytes, repair);
        packet.header.sequence = if repair { 777 } else { sequence };
        packet.header.marker = marker;
        let (osn, media) = ingress
            .normalize_test(packet, [(12, descriptor)])
            .unwrap()
            .unwrap();
        assert_eq!(osn, sequence);
        let now = start + Duration::from_millis(ms);
        let input = MediaIngress {
            arrival: now.into(),
            position: if repair {
                Position::LowSequence(osn)
            } else {
                Position::AuthenticatedPrimary(osn.into())
            },
            protected_bytes: None,
            media,
        };
        let Admission::Media {
            packet,
            first: true,
            ..
        } = ingress
            .admit(&input, now, |_, _| {
                panic!("described fragments share the publisher sample")
            })
            .unwrap()
        else {
            panic!("missing original {sequence}");
        };
        let header = packet.image.header();
        assert_eq!(
            (packet.position, header.timestamp, header.marker),
            (u64::from(sequence), 100, marker)
        );
        assert_eq!(
            packet.image.payload(),
            &[u8::try_from(sequence - 87).unwrap()]
        );
    }
}

#[test]
fn direct_h264_checks_primary_and_repair_framing_without_waiting_for_a_picture() {
    let ingress = RtpIngress::new(h264(), Anchors::default(), limits()).unwrap();
    for (payload, marker, valid) in [
        (&[0x7c, 0x85, 1][..], false, true),
        (&[0x7c, 0x05, 2], false, true),
        (&[0x7c, 0x45, 3], true, true),
        (&[0x78, 0, 2, 0x67, 1, 0, 2, 0x68, 2], false, true),
        (&[0x7c, 0x85, 1], true, false),
        (&[0x7c, 0xc5, 1], false, false),
        (&[0x7c, 0x85], false, false),
        (&[0x78, 0, 2, 0x67], false, false),
        (&[0x78, 0, 1, 0x78], false, false),
        (&[0x79, 0, 1, 0x65], false, false),
        (&[0xe5, 1], true, false),
    ] {
        let repair = [&[0, 90][..], payload].concat();
        for mut input in [wire(payload, false), wire(&repair, true)] {
            input.header.marker = marker;
            let result = ingress.normalize_test(input, []);
            if valid {
                let (sequence, normalized) = result.unwrap().unwrap();
                assert_eq!(
                    (sequence, normalized.marker, normalized.payload),
                    (90, marker, payload)
                );
            } else {
                assert!(matches!(result, Err(DropReason::InvalidH264Packet)));
            }
        }
    }
}

#[test]
fn normalized_repair_binds_osn_and_only_qualified_capture_clock() {
    let ingress = RtpIngress::new(h264(), Anchors::default(), limits()).unwrap();
    let incoming = [0x12, 0x34, 0x61, 0xa2];
    let hints = [
        (4, &[2, 3][..]),
        (10, &[0; 8][..]),
        (12, &[0x80, 0, 1][..]),
        (7, &[1, 2][..]),
    ];
    for (csrc, expect_act) in [(None, false), (Some(43), false), (Some(42), true)] {
        let packet = Wire {
            first_csrc: csrc,
            ..wire(&incoming, true)
        };
        let (sequence, normalized) = ingress.normalize_test(packet, hints).unwrap().unwrap();
        assert_eq!(sequence, 0x1234);
        let Input::Media(media) = normalized.as_input() else {
            panic!("expected media");
        };
        assert_eq!(media.payload, &[0x61, 0xa2]);
        assert_eq!(media.timestamp, 100);
        assert!(media.marker && media.is_repair);
        assert_eq!(media.extensions.len(), if expect_act { 2 } else { 1 });
        assert_eq!(
            media.extensions.last().unwrap().kind,
            ExtensionKind::DependencyDescriptor
        );
        assert_eq!(
            media
                .extensions
                .iter()
                .any(|ext| ext.kind == ExtensionKind::AbsoluteCaptureTime),
            expect_act
        );
    }
}

#[test]
fn fixed_two_byte_rejects_changed_form_and_duplicate_selected_ids() {
    let ingress = RtpIngress::new(h264(), Anchors::default(), limits()).unwrap();
    let wrong_form = Wire {
        extension_profile: Some(0xbede),
        ..wire(b"opaque", false)
    };
    assert!(matches!(
        ingress.normalize_test(wrong_form, []),
        Err(DropReason::ExtensionForm)
    ));
    let duplicate = [(12, &[0xc0, 0, 1][..]), (12, &[0xc0, 0, 1][..])];
    assert!(matches!(
        ingress.normalize_test(wire(b"opaque", false), duplicate),
        Err(DropReason::DuplicateExtension)
    ));
    let mut binding = h264();
    binding.allow_csrc_stripping = false;
    let ingress = RtpIngress::new(binding, Anchors::default(), limits()).unwrap();
    let mixer = Wire {
        first_csrc: Some(42),
        ..wire(b"opaque", false)
    };
    assert!(matches!(
        ingress.normalize_test(mixer, []),
        Err(DropReason::MixerAttribution)
    ));
}

#[test]
fn remapped_hint_has_same_canonical_value_across_negotiated_forms() {
    let hint = [(12, &[0xc0, 0, 1][..])];
    for (form, mixed, expected) in [
        (ExtensionForm::OneByte, false, [true, false]),
        (ExtensionForm::TwoByte, false, [false, true]),
        (ExtensionForm::Mixed, true, [true, true]),
    ] {
        let mut binding = h264();
        binding.extension_form = form;
        binding.allow_mixed_extensions = mixed;
        let ingress = RtpIngress::new(binding, Anchors::default(), limits()).unwrap();
        for (profile, allowed) in [0xbede, 0x1007].into_iter().zip(expected) {
            let input = Wire {
                extension_profile: Some(profile),
                ..wire(b"opaque", false)
            };
            let result = ingress.normalize_test(input, hint);
            if allowed {
                let (_, normalized) = result.unwrap().unwrap();
                let Input::Media(media) = normalized.as_input() else {
                    panic!("media expected");
                };
                assert_eq!(
                    media.extensions,
                    &[Extension {
                        kind: ExtensionKind::DependencyDescriptor,
                        value: hint[0].1
                    }]
                );
            } else {
                assert!(matches!(result, Err(DropReason::ExtensionForm)));
            }
        }
    }
}

#[test]
fn only_padded_primary_reserves_position() {
    let ingress = RtpIngress::new(h264(), Anchors::default(), limits()).unwrap();
    for repair in [false, true] {
        let padded = Wire {
            padding: 20,
            ..wire(&[], repair)
        };
        let input = ingress.normalize_test(padded, []).unwrap();
        if repair {
            assert!(input.is_none());
        } else {
            let (sequence, normalized) = input.unwrap();
            assert_eq!(sequence, 90);
            assert!(matches!(normalized.as_input(), Input::PrimaryPadding));
        }
    }
    assert!(matches!(
        ingress.normalize_test(wire(&[], false), []),
        Err(DropReason::EmptyMedia)
    ));
    assert!(matches!(
        ingress.normalize_test(
            Wire {
                padding: 20,
                ..wire(&[], false)
            },
            [(12, &[0xc0, 0, 1][..])]
        ),
        Err(DropReason::PaddingWithDependencyDescriptor)
    ));
    let malformed_hint = [(12, &[0, 1][..])];
    assert!(matches!(
        ingress.normalize_test(
            Wire {
                padding: 20,
                ..wire(&[], false)
            },
            malformed_hint
        ),
        Err(DropReason::Admission(Rejected::Wire(
            WireError::ExtensionValue
        )))
    ));
    assert!(matches!(
        ingress.normalize_test(wire(&[1], false), [(12, &[0xc0, 0, 1, 0x80][..])]),
        Err(DropReason::InvalidDependencyDescriptor(
            pulsebeam_core::dd::DdReadError::Truncated
        ))
    ));
    for payload in [&[0_u8][..], &[0, 1][..]] {
        assert!(matches!(
            ingress.normalize_test(wire(payload, true), []),
            Err(DropReason::RepairPayload)
        ));
    }
}

#[test]
fn negotiated_repair_changes_are_rejected_even_before_repair_arrives() {
    let mut binding = h264();
    assert!(binding.matches_repair(Some(120), Some(22)));
    assert!(!binding.matches_repair(Some(120), None));
    assert!(!binding.matches_repair(None, Some(22)));
    assert!(!binding.matches_repair(Some(121), Some(22)));
    assert!(!binding.matches_repair(Some(120), Some(23)));
    assert!(!binding.matches_repair(None, None));
    binding.repair = None;
    assert!(binding.matches_repair(None, None));
    assert!(!binding.matches_repair(Some(120), None));
    assert!(!binding.matches_repair(None, Some(22)));
    assert!(!binding.matches_repair(Some(120), Some(22)));
}

#[test]
fn installed_codec_and_extmap_have_to_be_qualified() {
    let mut binding = h264();
    binding.codec.profile = Some(CodecProfile::H264 {
        profile_level_id: None,
        packetization_mode: 0,
        level_asymmetry_allowed: false,
    });
    assert!(matches!(
        RtpIngress::new(binding, Anchors::default(), limits()),
        Err(BindError::Codec)
    ));
    let mut binding = h264();
    binding.extension_form = ExtensionForm::Mixed;
    assert!(matches!(
        RtpIngress::new(binding, Anchors::default(), limits()),
        Err(BindError::Extensions)
    ));
    let mut binding = h264();
    binding.receive_extensions = Box::new([
        ext(8, pulsebeam_core::dd::URI, None),
        ext(9, pulsebeam_core::dd::URI, None),
    ]);
    assert!(matches!(
        RtpIngress::new(binding, Anchors::default(), limits()),
        Err(BindError::Extensions)
    ));
}

#[test]
fn av1_binding_uses_av1_wire_profile_or_rejects_unbounded_level() {
    let mut binding = h264();
    binding.codec.profile = Some(CodecProfile::Av1 {
        profile: 1,
        level_idx: 31,
        tier: 0,
    });
    assert!(matches!(
        RtpIngress::new(binding, Anchors::default(), limits()),
        Err(BindError::Codec)
    ));
    let mut binding = h264();
    binding.codec.profile = Some(CodecProfile::Av1 {
        profile: 1,
        level_idx: 12,
        tier: 0,
    });
    let mut ingress = RtpIngress::new(binding, Anchors::default(), limits()).unwrap();
    let (sequence, media) = ingress
        .normalize_test(wire(b"opaque AV1", false), [])
        .unwrap()
        .unwrap();
    let now = Instant::now();
    assert!(matches!(
        ingress.identity.admit_with(now, now, Position::LowSequence(sequence), media.as_input(), |position, image| crate::fabric::Packet::local(image, position, now.into()).into(), |packet| &packet.image),
        Ok(Admission::Media { packet, first: true, .. }) if packet.image.header().profile == Profile::Av1 && packet.image.payload() == b"opaque AV1"
    ));
}

#[test]
fn co_occurring_metadata_is_not_stripped_to_fit() {
    let mut binding = h264();
    let extra = [
        (
            6,
            "urn:3gpp:video-orientation",
            ExtensionKind::VideoOrientation,
        ),
        (
            13,
            "http://www.webrtc.org/experiments/rtp-hdrext/video-layers-allocation00",
            ExtensionKind::VideoLayersAllocation,
        ),
        (
            14,
            "http://www.webrtc.org/experiments/rtp-hdrext/video-content-type",
            ExtensionKind::VideoContentType,
        ),
        (
            16,
            "http://www.webrtc.org/experiments/rtp-hdrext/color-space",
            ExtensionKind::ColorSpace,
        ),
    ];
    let mut extmap = binding.receive_extensions.into_vec();
    binding
        .qualified_extensions
        .retain(|kind| *kind != ExtensionKind::AudioLevel);
    for (id, uri, kind) in extra {
        extmap.push(ext(id, uri, None));
        binding.qualified_extensions.push(kind);
    }
    binding.receive_extensions = extmap.into_boxed_slice();
    let mut ingress = RtpIngress::new(binding, Anchors::default(), limits()).unwrap();
    // Four streams of four spatial layers with four temporal rates each. Rates
    // occupy 170 bytes and geometry occupies 80, plus five allocation bytes.
    let mut vla = vec![0x3f, 0xff, 0xff, 0xff, 0xff];
    for _ in 0..42 {
        vla.extend_from_slice(&[0xff, 0xff, 1]);
    }
    for _ in 0..22 {
        vla.extend_from_slice(&[0xff, 1]);
    }
    vla.extend_from_slice(&[0; 80]);
    assert_eq!(vla.len(), 255);
    let hints = [
        (12, &[0; 255][..]), // DD length envelope; no claim of qualified template context.
        (10, &[0; 16][..]),
        (6, &[0][..]),
        (13, vla.as_slice()),
        (14, &[1][..]),
        (16, &[0; 28][..]),
    ];
    // 257 DD + 18 ACT + 3 CVO + 257 VLA + 3 content + 30 HDR.
    let budget = MAX_GCM_RTP_BYTES.checked_sub(16 + 568).unwrap();
    let now = Instant::now();
    let oversized = [0x61; MAX_GCM_RTP_BYTES];
    let input = Wire {
        first_csrc: Some(42),
        ..wire(&oversized[..budget + 1], false)
    };
    let (sequence, media) = ingress.normalize_test(input, hints).unwrap().unwrap();
    let Admission::Media {
        packet,
        first: true,
        ..
    } = ingress
        .identity
        .admit_with(
            now,
            now,
            Position::LowSequence(sequence),
            media.as_input(),
            |position, image| crate::fabric::Packet::local(image, position, now.into()).into(),
            |packet| &packet.image,
        )
        .unwrap()
    else {
        panic!("the logical packet must retain all authenticated media");
    };
    assert_eq!(packet.image.rtp_plaintext_len(), MAX_GCM_RTP_BYTES + 1);
    assert_eq!(packet.image.extensions().count(), hints.len());
}

#[test]
fn endpoint_identity_uses_one_original_across_retry_wrap_and_cutoff() {
    use pulsebeam_core::fabric::media_source::Admission;
    use pulsebeam_runtime::time::{Duration, Instant as ArrivalTime};

    let mut identity = MediaIdentity::new(
        Profile::H264,
        Anchors::default(),
        Limits {
            positions: NonZeroU16::new(4).unwrap(),
            max_age: Duration::from_millis(120),
            max_idle: Duration::from_secs(2),
        },
    )
    .unwrap();
    let now = ArrivalTime::now();
    let input =
        |arrival: ArrivalTime, sequence, payload: &'static [u8], protected_bytes| MediaIngress {
            arrival: arrival.into(),
            position: Position::LowSequence(sequence),
            protected_bytes: NonZeroU16::new(protected_bytes),
            media: Normalized {
                target_count: None,
                payload,
                marker: true,
                timestamp: 30,
                is_repair: false,
                extensions: ArrayVec::new(),
                extension_width: None,
            },
        };
    let Admission::Media {
        packet,
        first: true,
        ..
    } = input(now, u16::MAX, b"original", 100)
        .admit(&mut identity, now, |arrival, _| {
            assert_eq!(arrival, now);
            0x7123_4567
        })
        .unwrap()
    else {
        panic!("missing first image")
    };
    let retry = now.checked_add(Duration::from_millis(1)).unwrap();
    let no_sample = |_, _| panic!("only the first copy can advance the clock");
    let Admission::Media {
        packet: duplicate,
        first: false,
        ..
    } = input(retry, u16::MAX, b"original", 110)
        .admit(&mut identity, retry, no_sample)
        .unwrap()
    else {
        panic!("missing duplicate")
    };
    assert!(std::ptr::eq(packet.as_ref(), duplicate.as_ref()));
    assert_eq!(packet.position, u64::from(u16::MAX));
    assert_eq!(packet.arrival, now);
    assert_eq!(packet.image.header().timestamp, 0x7123_4567);
    assert_eq!(packet.image.source_protected_bytes(), NonZeroU16::new(100));

    assert!(matches!(
        input(retry, 3, &[], 0).admit(&mut identity, retry, no_sample),
        Ok(Admission::Padding {
            sequence: 65539,
            first: true,
            ..
        })
    ));
    assert!(matches!(
        input(retry, u16::MAX, b"original", 100).admit(&mut identity, retry, no_sample),
        Err(Rejected::Stale)
    ));
    assert_eq!(duplicate.image.payload(), b"original");
    assert!(matches!(
        input(retry, 4, b"new", 120).admit(&mut identity, retry, |arrival, _| {
            assert_eq!(arrival, retry);
            0x7123_4568
        }),
        Ok(Admission::Media {
            first: true,
            sequence: 65540,
            ..
        })
    ));
    assert!(matches!(
        input(retry, 4, b"changed", 120).admit(&mut identity, retry, no_sample),
        Err(Rejected::Conflict)
    ));
    assert!(matches!(
        input(retry, 5, b"later", 120).admit(&mut identity, retry, no_sample),
        Err(Rejected::Fenced)
    ));
}
