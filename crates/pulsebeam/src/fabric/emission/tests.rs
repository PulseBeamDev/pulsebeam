use crate::fabric::{Packet, spatial_filtered_marker};
use pulsebeam_core::dd::evidence::Qualified;
use pulsebeam_core::{
    dd::DependencyDescriptorWriter,
    fabric::{FabricPacket, Header},
};
use pulsebeam_runtime::time::{Duration, Instant};

use super::*;

fn emission() -> Emission {
    Emission::new(Profile::H264, &[]).unwrap()
}

fn packet(sequence: u32, bytes: &[u8]) -> OwnedPacket {
    FabricPacket::new(
        Header {
            profile: Profile::H264,
            marker: false,
            position: sequence.into(),
            timestamp: 90,
        },
        &[],
        bytes::Bytes::copy_from_slice(bytes),
    )
    .unwrap()
}

#[test]
fn network_registry_must_support_the_full_emission_even_when_hints_are_absent() {
    use pulsebeam_core::fabric::Extension;

    let base = emission();
    let enhanced = Emission::new(Profile::H264, &[ExtensionKind::VideoOrientation]).unwrap();
    let bare = packet(5, b"payload");
    let with_hint = FabricPacket::new(
        bare.header(),
        &[Extension {
            kind: ExtensionKind::VideoOrientation,
            value: &[0],
        }],
        bytes::Bytes::from_static(b"payload"),
    )
    .unwrap();

    assert!(base.fits_registry(1, 0));
    assert!(!enhanced.fits_registry(1, 0));
    assert!(enhanced.fits_registry(1, 1));
    assert!(!enhanced.fits_registry(2, 1));
    assert!(!enhanced.fits_registry(1, u8::MAX));
    assert!(enhanced.accepts(&bare));
    assert!(enhanced.accepts(&with_hint));
    assert!(!base.accepts(&with_hint));
}

fn dd_test_packet(
    writer: &mut DependencyDescriptorWriter,
    sequence: u32,
    frame_number: u16,
    attach: bool,
    omitted: bool,
) -> OwnedPacket {
    use pulsebeam_core::dd::{
        DdFields, DecodeTargetIndication, DependencyDescriptor, FrameDependencyTemplate,
        TemplateDependencyStructure,
    };
    let base = FrameDependencyTemplate {
        dtis: [DecodeTargetIndication::Switch].into_iter().collect(),
        ..Default::default()
    };
    let enhancement = FrameDependencyTemplate {
        temporal_id: 1,
        dtis: [DecodeTargetIndication::NotPresent].into_iter().collect(),
        ..Default::default()
    };
    let descriptor = DependencyDescriptor {
        start_of_frame: true,
        end_of_frame: true,
        template_id: if omitted { 6 } else { 5 },
        frame_number,
        attached_structure: attach.then(|| {
            Box::new(TemplateDependencyStructure {
                template_id_offset: 5,
                decode_target_count: 1,
                templates: [base.clone(), enhancement.clone()].into_iter().collect(),
                ..Default::default()
            })
        }),
        active_decode_targets: None,
        fields: DdFields::empty(),
        frame_dependencies: if omitted { enhancement } else { base },
        resolution: None,
    };
    write_dd_test_packet(writer, Profile::H264, sequence, 9000, &descriptor)
}

fn write_dd_test_packet(
    writer: &mut DependencyDescriptorWriter,
    profile: Profile,
    sequence: u32,
    timestamp: u32,
    descriptor: &pulsebeam_core::dd::DependencyDescriptor,
) -> OwnedPacket {
    use pulsebeam_core::{dd::MAX_DD_LEN, fabric::Extension};
    let mut raw = [0; MAX_DD_LEN];
    let len = writer.write(descriptor, &mut raw).unwrap();
    FabricPacket::new(
        Header {
            profile,
            marker: true,
            position: sequence.into(),
            timestamp,
        },
        &[Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value: &raw[..len],
        }],
        bytes::Bytes::from_static(b"opaque"),
    )
    .unwrap()
    .with_target_count(descriptor.frame_dependencies.dtis.len().try_into().unwrap())
    .unwrap()
}

#[test]
fn protection_requires_qualified_h264_base_packets() {
    use crate::{
        fabric::{Control, Packet, turn},
        link::wan_host::SendFixture,
    };
    use pulsebeam_core::fabric::wan::MediaBinding;
    use pulsebeam_runtime::{rt::ManagedService, sync::oneshot};
    use std::num::NonZeroU32;

    let (_, actor, driver) = Control::fixture(crate::entity::fixture_publication(
        crate::entity::ConnectionId::new(),
        pulsebeam_core::identity::TrackKind::Video,
        "protected",
    ));
    let mut service = ManagedService::without_socket(driver);
    let dd = ExtensionKind::DependencyDescriptor;
    let emission = Emission::new(Profile::H264, &[dd]).unwrap();
    let publisher = actor.publisher(emission, None).unwrap();
    let now = Instant::now();
    let fixture = |ssrc| {
        let media_binding = MediaBinding::new(Profile::H264, 1, ssrc, dd.bit()).unwrap();
        SendFixture::new(media_binding, now + Duration::from_secs(2))
    };
    let (mut primary, peer, first) = fixture(NonZeroU32::MIN);
    let (mut standby, other, second) = fixture(NonZeroU32::new(2).unwrap());
    let first = primary.protected(peer, &first);
    let install = |service: &mut ManagedService<_>, tx| {
        let (result, mut receipt) = oneshot::channel();
        publisher.source().export(tx, result);
        turn(service);
        assert!(receipt.try_recv().unwrap());
    };
    let mut writer = DependencyDescriptorWriter::new();
    let mut offer = |service: &mut ManagedService<_>, position: u16, attach, enhancement| {
        let image = dd_test_packet(&mut writer, position.into(), position, attach, enhancement);
        publisher.publish(Packet::local(image, position.into(), now).into());
        turn(service);
    };
    install(&mut service, first.clone());
    offer(&mut service, 100, true, false);
    offer(&mut service, 101, false, true);
    install(&mut service, standby.protected(other, &second));
    offer(&mut service, 102, false, true);
    assert_eq!(primary.take(), Some(100));
    assert_eq!(standby.take(), None);
    offer(&mut service, 103, false, false);
    assert_eq!(standby.take(), Some(103));
    offer(&mut service, 104, false, true);
    offer(&mut service, 105, false, false);
    assert_eq!(standby.take(), Some(105));
    assert_eq!(primary.take(), Some(103));
    assert_eq!(
        primary.take(),
        None,
        "one saturated arm cannot block the other"
    );

    offer(&mut service, 106, false, true);
    first.retire_publisher();
    install(&mut service, primary.protected(peer, &first));
    offer(&mut service, 107, false, false);
    assert_eq!(primary.take(), Some(107));
    assert_eq!(standby.take(), Some(107));
    publisher.publish(Packet::local(packet(108, b"no DD"), 108, now).into());
    turn(&mut service);
    offer(&mut service, 109, true, false);
    assert_eq!(primary.take(), Some(109));
    assert_eq!(standby.take(), Some(109));
}

#[test]
fn spatial_dd_reports_height_and_cumulative_target_bytes_before_subscribers_exist() {
    use crate::fabric::{Control, DecodeTargetRateContext, DecodeTargetSample, RefreshInbox};
    use pulsebeam_core::dd::{
        DecodeTargetIndication::{NotPresent, Switch},
        DependencyDescriptor, FrameDependencyTemplate, RenderResolution,
        TemplateDependencyStructure,
    };
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Waker},
    };
    let (_, actor, driver) = Control::fixture(crate::entity::fixture_publication(
        crate::entity::ConnectionId::new(),
        pulsebeam_core::identity::TrackKind::Video,
        "spatial",
    ));
    let mut service = pulsebeam_runtime::rt::ManagedService::without_socket(driver);
    let (signal, mut inbox) = RefreshInbox::channel(Waker::noop().clone(), false, true, false);
    let publisher = actor
        .publisher(
            Emission::new(Profile::Vp9, &[ExtensionKind::DependencyDescriptor]).unwrap(),
            Some(signal),
        )
        .unwrap();
    let mut measure = |position, packet| {
        publisher.publish(Packet::local(packet, position, Instant::now()).into());
        assert!(
            pin!(&mut service)
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        inbox.measurement().unwrap()
    };
    let base = FrameDependencyTemplate {
        dtis: [Switch, Switch].into_iter().collect(),
        ..Default::default()
    };
    let upper = FrameDependencyTemplate {
        spatial_id: 1,
        dtis: [NotPresent, Switch].into_iter().collect(),
        frame_diffs: [1].into_iter().collect(),
        ..Default::default()
    };
    let structure = TemplateDependencyStructure {
        decode_target_count: 2,
        templates: [base.clone(), upper.clone()].into_iter().collect(),
        resolutions: [
            RenderResolution {
                width: 320,
                height: 180,
            },
            RenderResolution {
                width: 640,
                height: 360,
            },
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let mut writer = DependencyDescriptorWriter::new();
    for (index, template, bytes) in [(0, base, [6, 6, 0]), (1, upper, [0, 6, 0])] {
        let packet = write_dd_test_packet(
            &mut writer,
            Profile::Vp9,
            100 + u32::from(index),
            9000,
            &DependencyDescriptor {
                start_of_frame: true,
                end_of_frame: true,
                template_id: index,
                frame_number: 10 + u16::from(index),
                attached_structure: (index == 0).then(|| Box::new(structure.clone())),
                frame_dependencies: template,
                ..Default::default()
            },
        );
        let report = measure(100 + u64::from(index), packet);
        assert_eq!(
            report.sample,
            DecodeTargetSample::Measured {
                context: DecodeTargetRateContext {
                    structure_origin: 100,
                    active_targets: 0b11
                },
                through: 100 + u64::from(index),
                bytes,
                pictures: if index == 0 { [1, 0, 0] } else { [0, 1, 0] },
            }
        );
        assert_eq!(
            report
                .structure
                .map(|facts| (facts.decode_target_heights, facts.temporal_only)),
            (index == 0).then_some((Some([180, 360, 0]), Some(false)))
        );
    }

    // A replacement structure can retain its render size while changing
    // from spatial layers to multiple temporal targets in one layer.
    let mut temporal = structure;
    temporal.resolutions.truncate(1);
    temporal.templates[1].spatial_id = 0;
    temporal.templates[1].temporal_id = 1;
    let packet = write_dd_test_packet(
        &mut writer,
        Profile::Vp9,
        102,
        12000,
        &DependencyDescriptor {
            start_of_frame: true,
            end_of_frame: true,
            frame_number: 12,
            frame_dependencies: temporal.templates[0].clone(),
            attached_structure: Some(Box::new(temporal)),
            ..Default::default()
        },
    );
    let facts = measure(102, packet).structure.unwrap();
    assert_eq!(facts.temporal_only, Some(true));
    assert_eq!(facts.decode_targets, Some(2));
    assert_eq!(facts.decode_target_heights, Some([180, 180, 0]));
}

#[test]
fn vp9_picture_marker_follows_the_highest_retained_spatial_frame() {
    use pulsebeam_core::dd::{
        DecodeTargetIndication::{NotPresent, Switch},
        DependencyDescriptor, FrameDependencyTemplate, TemplateDependencyStructure,
    };
    let template = |spatial_id, dtis: [_; 3]| FrameDependencyTemplate {
        spatial_id,
        dtis: dtis.into_iter().collect(),
        ..Default::default()
    };
    let base = template(0, [Switch, Switch, Switch]);
    let middle = template(1, [Switch, Switch, NotPresent]);
    let top = template(2, [NotPresent, Switch, NotPresent]);
    let structure = TemplateDependencyStructure {
        decode_target_count: 3,
        templates: [base.clone(), middle.clone(), top.clone()]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    for (frame, ending_target) in [(base, 2), (middle, 0), (top, 1)] {
        let mut qualified = Qualified {
            descriptor: DependencyDescriptor {
                frame_dependencies: frame,
                ..Default::default()
            },
            active_targets: 0b111,
            structure_sequence: 0,
            structure_origin: 0,
            target_chains: Default::default(),
        };
        for end_of_frame in [false, true] {
            qualified.descriptor.end_of_frame = end_of_frame;
            for target in 0..3 {
                assert_eq!(
                    spatial_filtered_marker(&qualified, Some(&structure), target),
                    Some(end_of_frame && target == ending_target),
                );
            }
        }
    }
}

#[test]
fn wan_rtp_admission_matrix_distinguishes_whole_stream_and_dd() {
    // Admission only. Native decoder and switch proofs belong to the simulator.
    for (profile, bare, with_dd) in [
        (Profile::Opus, true, true),
        (Profile::H264, true, true),
        (Profile::Vp8, false, false),
        (Profile::Vp9, false, false),
        (Profile::Av1, true, true),
        (Profile::Opaque, true, true),
    ] {
        assert_eq!(
            Emission::new(profile, &[]).unwrap().supports_wan_rtp(),
            bare,
            "{profile:?} without DD"
        );
        assert_eq!(
            Emission::new(profile, &[ExtensionKind::DependencyDescriptor])
                .unwrap()
                .supports_wan_rtp(),
            with_dd,
            "{profile:?} with DD",
        );
    }
}

#[test]
fn whole_datagrams_preserve_client_clock_and_capture_time_at_the_edges() {
    use pulsebeam_proto::state::DataTrack;
    let mut facts = DataTrack {
        clock_rate: 90_000,
        capture_time: true,
        ..Default::default()
    };
    assert!(Emission::opaque(facts).unwrap().supports_wan_rtp());
    facts.clock_rate = 48_000;
    assert!(Emission::opaque(facts).unwrap().supports_wan_rtp());
    facts.require_capture_time = true;
    assert!(Emission::opaque(facts).unwrap().supports_wan_rtp());
    facts.dependency_descriptor = true;
    facts.require_descriptor = true;
    assert!(!Emission::opaque(facts).unwrap().supports_wan_rtp());
}

#[test]
fn required_av1_dd_is_not_inferred_from_the_extension_mask() {
    let optional = Emission::new(Profile::Av1, &[ExtensionKind::DependencyDescriptor]).unwrap();
    let required = optional.with_required_av1_dd().unwrap();
    assert!(optional.carries_video_dd());
    assert!(!optional.selects_dd_encoding());
    assert!(required.selects_dd_encoding());
    assert!(optional.supports_wan_rtp());
    assert!(required.supports_wan_rtp());
    let (profile, extensions) = required.wire_profile();
    assert_eq!(
        Emission::from_wire_profile(profile, extensions, MAJOR, REGISTRY_REVISION),
        Some(optional)
    );
}
