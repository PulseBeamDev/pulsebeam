use super::*;
use pulsebeam_core::fabric::{Extension, Header};

fn packet<'a>(profile: Profile, extensions: &[Extension<'a>]) -> FabricPacket<&'static [u8]> {
    FabricPacket::new(
        Header {
            profile,
            marker: true,
            position: 6u32.into(),
            timestamp: 7,
        },
        extensions,
        &b"opaque"[..],
    )
    .unwrap()
}

fn policy(vad: Vad, same_topology: bool) -> SourceMetadata {
    SourceMetadata { vad, same_topology }
}

#[test]
fn output_vad_default_and_asymmetric_omission() {
    let packet = packet(
        Profile::Opus,
        &[Extension {
            kind: ExtensionKind::AudioLevel,
            value: &[0x95],
        }],
    );
    for (attributes, source, emitted) in [
        (None, Vad::On, true),
        (None, Vad::Off, false),
        (Some("vad=off"), Vad::Off, true),
        (Some("vad=off"), Vad::On, true),
    ] {
        let endpoint = EndpointHints::new(
            Profile::Opus,
            ExtensionForm::OneByte,
            &[Mapping {
                id: 12,
                uri: "urn:ietf:params:rtp-hdrext:ssrc-audio-level",
                attributes,
            }],
        )
        .unwrap();
        let projection = endpoint.project(policy(source, true), &packet).unwrap();
        assert_eq!(
            projection.iter().next(),
            emitted.then_some((12, &[0x95][..]))
        );
    }
}

#[test]
fn negotiated_capture_time_preserves_signed_offset_and_absence() {
    let endpoint = EndpointHints::new(
        Profile::Opus,
        ExtensionForm::TwoByte,
        &[Mapping {
            id: 42,
            uri: "http://www.webrtc.org/experiments/rtp-hdrext/abs-capture-time",
            attributes: None,
        }],
    )
    .unwrap();
    let original = [1, 2, 3, 4, 5, 6, 7, 8, 0xff, 0xff, 0xff, 0xfe, 0, 0, 0, 0];
    let long = packet(
        Profile::Opus,
        &[Extension {
            kind: ExtensionKind::AbsoluteCaptureTime,
            value: &original,
        }],
    );
    let short = packet(
        Profile::Opus,
        &[Extension {
            kind: ExtensionKind::AbsoluteCaptureTime,
            value: &[1, 2, 3, 4, 5, 6, 7, 8],
        }],
    );
    for (packet, expected) in [(&long, original.as_slice()), (&short, &original[..8])] {
        let projection = endpoint.project(policy(Vad::On, true), packet).unwrap();
        assert_eq!(projection.iter().next(), Some((42, expected)));
    }
}

#[test]
fn rejected_whole_descriptor_never_retries_without_metadata_or_advances_the_timeline() {
    let mut context = pulsebeam_core::dd::evidence::SourceContext::default();
    let entry = context
        .observe(10, Some(&[0x80, 0, 42, 0x80, 0, 0xe0]))
        .unwrap()
        .unwrap();
    let tail = context.observe(11, Some(&[0x40, 0, 42])).unwrap().unwrap();
    let at = std::time::Instant::now();
    let scope = MediaScope::new(std::num::NonZeroU128::MIN);
    let mut projection = Projection::new(timeline::Timeline::new(500, 1500, 90_000, 128).unwrap());
    projection.enable_descriptors(77);
    let evidence = |position, dd| OutputEvidence {
        mode: Mode::Whole,
        entry: false,
        reset_after: None,
        dd: Some((42, dd)),
        output_position: position,
        marker: position == 11,
    };
    let mut offered = Vec::new();
    let result = projection.admit(
        at,
        scope,
        timeline::Progress::Sctp,
        100,
        &evidence(10, entry.clone()),
        |layout| {
            offered.push((layout.output.sequence, layout.dd.unwrap().to_vec()));
            Err(pulsebeam_rtc::WriteError::RtpTooLarge)
        },
    );
    assert_eq!(
        result,
        Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::RtpTooLarge))
    );
    assert_eq!(offered.len(), 1);
    assert!(!projection.active(scope));
    assert_eq!(
        projection.admit(
            at,
            scope,
            timeline::Progress::Sctp,
            100,
            &evidence(11, tail),
            |_| panic!("unmapped tail")
        ),
        Err(AdmissionError::DependencyDescriptor(
            output::Rejected::Bootstrap
        ))
    );
    projection
        .admit(
            at,
            scope,
            timeline::Progress::Sctp,
            100,
            &evidence(10, entry),
            |layout| {
                assert_eq!(
                    offered[0],
                    (layout.output.sequence, layout.dd.unwrap().to_vec())
                );
                Ok(())
            },
        )
        .unwrap();
    assert!(projection.active(scope));
}

#[test]
fn rewritten_dependency_descriptor_must_fit_the_negotiated_form() {
    let mappings = [Mapping {
        id: 14,
        uri: pulsebeam_core::dd::WEBRTC_URI,
        attributes: None,
    }];
    for (form, max) in [
        (ExtensionForm::OneByte, 16),
        (ExtensionForm::TwoByte, 255),
        (ExtensionForm::Mixed, 255),
    ] {
        let endpoint = EndpointHints::new(Profile::H264, form, &mappings).unwrap();
        assert!(endpoint.dependency_hint(2).is_none());
        assert_eq!(endpoint.dependency_hint(3).unwrap().id, 14);
        assert_eq!(endpoint.dependency_hint(max).unwrap().id, 14);
        assert!(endpoint.dependency_hint(max + 1).is_none());
    }
    let unmapped = EndpointHints::new(Profile::H264, ExtensionForm::Mixed, &[]).unwrap();
    assert!(unmapped.dependency_hint(3).is_none());
}

#[test]
fn whole_source_hints_respect_topology_form_and_presence() {
    let hdr = [0; 28];
    let mappings = [
        Mapping {
            id: 4,
            uri: "http://www.webrtc.org/experiments/rtp-hdrext/video-layers-allocation00",
            attributes: None,
        },
        Mapping {
            id: 5,
            uri: "http://www.webrtc.org/experiments/rtp-hdrext/color-space",
            attributes: None,
        },
        Mapping {
            id: 7,
            uri: pulsebeam_core::dd::URI,
            attributes: None,
        },
    ];
    let present = packet(
        Profile::H264,
        &[
            Extension {
                kind: ExtensionKind::ColorSpace,
                value: &hdr,
            },
            Extension {
                kind: ExtensionKind::VideoLayersAllocation,
                value: &[0],
            },
            Extension {
                kind: ExtensionKind::DependencyDescriptor,
                value: &[0xc0, 0, 1],
            },
        ],
    );
    let absent = packet(Profile::H264, &[]);
    for (form, same, expected) in [
        (ExtensionForm::OneByte, true, None),
        (
            ExtensionForm::TwoByte,
            true,
            Some(vec![(4, &[0][..]), (5, hdr.as_slice())]),
        ),
        (ExtensionForm::Mixed, false, Some(vec![(5, hdr.as_slice())])),
    ] {
        let endpoint = EndpointHints::new(Profile::H264, form, &mappings).unwrap();
        let policy = policy(Vad::On, same);
        match expected {
            Some(expected) => assert_eq!(
                endpoint
                    .project(policy, &present)
                    .unwrap()
                    .iter()
                    .collect::<Vec<_>>(),
                expected
            ),
            None => assert!(matches!(
                endpoint.project(policy, &present),
                Err(pulsebeam_rtc::WriteError::InvalidRtp)
            )),
        }
        assert_eq!(endpoint.project(policy, &absent).unwrap().iter().count(), 0);
    }
}
