use super::*;

fn keyframe() -> DependencyDescriptor {
    let template = FrameDependencyTemplate {
        dtis: [DecodeTargetIndication::Switch].into_iter().collect(),
        ..Default::default()
    };
    DependencyDescriptor {
        frame_dependencies: template.clone(),
        attached_structure: Some(Box::new(TemplateDependencyStructure {
            decode_target_count: 1,
            templates: [template].into_iter().collect(),
            ..Default::default()
        })),
        ..Default::default()
    }
}

#[test]
fn publisher_retries_same_time_layer_updates_without_advancing_state() {
    let mut base = keyframe();
    base.frame_number = u16::MAX;
    base.frame_dependencies
        .dtis
        .push(DecodeTargetIndication::Switch);
    let structure = base.attached_structure.as_mut().unwrap();
    structure.decode_target_count = 2;
    structure.templates[0] = base.frame_dependencies.clone();
    let upper_dependencies = FrameDependencyTemplate {
        spatial_id: 1,
        frame_diffs: [1].into_iter().collect(),
        ..base.frame_dependencies.clone()
    };
    base.attached_structure
        .as_mut()
        .unwrap()
        .templates
        .push(upper_dependencies.clone());
    let upper = DependencyDescriptor {
        frame_number: 0,
        template_id: 1,
        frame_dependencies: upper_dependencies,
        ..Default::default()
    };
    let mut publisher = Publisher::new(u16::MAX);
    let packet = |sequence, first, last, marker| Packet {
        sequence,
        timestamp: 41,
        first,
        last,
        marker,
        payload: [0x82],
    };
    let start = packet(u32::MAX, true, false, false);
    let mut retained = Vec::new();
    assert!(
        !publisher
            .write_if(&start, Some(&base), |ext| {
                retained.extend_from_slice(ext);
                false
            })
            .unwrap()
    );
    assert_eq!(publisher.next_frame(), u16::MAX);
    let mut no_structure = base.clone();
    no_structure.attached_structure = None;
    assert_eq!(
        publisher.write_if(&start, Some(&no_structure), |_| panic!("missing structure")),
        Err(WriteError::Encode(DdWriteError::NoStructure))
    );
    let mut reader = Reader::new();
    assert!(
        publisher
            .write_if(&start, Some(&base), |ext| {
                assert_eq!(ext, retained);
                let parsed = reader.read(ext).unwrap();
                assert_eq!(parsed.spatial_id(), 0);
                assert_eq!(parsed.frame_dependencies.dtis.len(), 2);
                true
            })
            .unwrap()
    );
    let end = packet(0, false, true, false);
    assert!(
        !publisher
            .write_if(&end, None, |ext| {
                assert_eq!(ext, &[0x40, 0xff, 0xff]);
                false
            })
            .unwrap()
    );
    assert_eq!(publisher.next_frame(), u16::MAX);
    assert!(
        publisher
            .write_if(&end, None, |ext| {
                assert_eq!(ext, &[0x40, 0xff, 0xff]);
                assert!(reader.read(ext).unwrap().end_of_frame);
                true
            })
            .unwrap()
    );
    assert_eq!(publisher.next_frame(), 0);
    let upper_packet = packet(1, true, true, true);
    let wrong_picture = Packet {
        timestamp: 42,
        ..upper_packet
    };
    assert_eq!(
        publisher.write_if(&wrong_picture, Some(&upper), |_| panic!(
            "unfinished picture"
        )),
        Err(WriteError::FramePosition)
    );
    let mut missing = upper.clone();
    missing.frame_dependencies.frame_diffs[0] = 2;
    missing.fields.set_custom_fdiffs(true);
    assert_eq!(
        publisher.write_if(&upper_packet, Some(&missing), |_| panic!(
            "unseen reference"
        )),
        Err(WriteError::MissingReference)
    );
    assert!(
        publisher
            .write_if(&upper_packet, Some(&upper), |ext| {
                assert_eq!(ext, &[0xc1, 0, 0]);
                let parsed = reader.read(ext).unwrap();
                assert_eq!(parsed.spatial_id(), 1);
                assert_eq!(parsed.frame_dependencies.frame_diffs.as_slice(), &[1]);
                true
            })
            .unwrap()
    );
    assert_eq!(publisher.next_frame(), 1);

    // The next phase uses the same template but references the frame before
    // the previous one. The custom fdiff follows the five presence bits.
    let mut shifted = upper;
    shifted.frame_number = 1;
    shifted.frame_dependencies.frame_diffs[0] = 2;
    assert_eq!(
        publisher.write_if(&packet(2, true, true, true), Some(&shifted), |_| {
            panic!("a new reference distance needs an override")
        }),
        Err(WriteError::Encode(DdWriteError::Inconsistent))
    );
    shifted.fields.set_custom_fdiffs(true);
    assert!(
        publisher
            .write_if(&packet(2, true, true, true), Some(&shifted), |ext| {
                assert_eq!(ext, &[0xc1, 0, 1, 0x12, 0x20]);
                let parsed = reader.read(ext).unwrap();
                assert_eq!(parsed.frame_dependencies.frame_diffs.as_slice(), &[2]);
                true
            })
            .unwrap()
    );
}
