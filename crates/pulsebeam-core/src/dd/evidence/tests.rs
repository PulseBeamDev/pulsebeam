use crate::dd::{DependencyDescriptorWriter, MAX_DD_LEN, test_utils::*};

use super::*;

fn encode(writer: &mut DependencyDescriptorWriter, dd: &DependencyDescriptor) -> Vec<u8> {
    let mut out = [0; MAX_DD_LEN];
    let len = writer.write(dd, &mut out).unwrap();
    out[..len].to_vec()
}

#[test]
fn reused_templates_after_a_gap_need_new_context() {
    let mut older = structure_minimal();
    older.template_id_offset = 5;
    let mut newer = structure_l1t3();
    newer.template_id_offset = 5;
    let mut writer = DependencyDescriptorWriter::new();
    let mut source = SourceContext::default();
    let initial = encode(&mut writer, &keyframe(&older));
    assert_eq!(
        source
            .observe(100, Some(&initial))
            .unwrap()
            .unwrap()
            .active_targets,
        Some(1)
    );
    let missing_structure = encode(&mut writer, &keyframe(&newer));
    let ambiguous = encode(&mut writer, &delta(&newer, 0, 1));
    assert!(source.observe(111, Some(&ambiguous)).unwrap().is_none());
    let late = source
        .observe(110, Some(&missing_structure))
        .unwrap()
        .unwrap();
    assert_eq!(late.active_targets, Some(7));
    assert!(source.observe(112, Some(&ambiguous)).unwrap().is_none());
    assert_eq!(
        source
            .observe(113, Some(&missing_structure))
            .unwrap()
            .unwrap()
            .active_targets,
        Some(7)
    );

    let mut update = delta(&newer, 0, 2);
    update.active_decode_targets = Some(3);
    let explicit_mask = encode(&mut writer, &update);
    assert_eq!(
        source
            .observe(114, Some(&explicit_mask))
            .unwrap()
            .unwrap()
            .active_targets,
        Some(3)
    );
    assert_eq!(
        source
            .observe(115, Some(&ambiguous))
            .unwrap()
            .unwrap()
            .active_targets,
        Some(3)
    );
    assert!(source.observe(116, None).unwrap().is_none());
    assert!(source.observe(117, Some(&ambiguous)).unwrap().is_none());
}

#[test]
fn late_qualification_after_a_gap_never_restores_forward_context() {
    let mut writer = DependencyDescriptorWriter::new();
    let structure = structure_minimal();
    let entry = encode(&mut writer, &keyframe(&structure));
    let delta = encode(&mut writer, &delta(&structure, 0, 1));
    let mut source = SourceContext::default();
    assert!(source.observe(100, Some(&entry)).unwrap().is_some());
    assert!(source.observe(101, Some(&delta)).unwrap().is_some());
    assert!(source.observe(103, Some(&delta)).unwrap().is_none());
    let late = source.observe(101, Some(&delta)).unwrap().unwrap();
    assert_eq!(late.structure_sequence, 100);
    assert!(source.observe(104, Some(&delta)).unwrap().is_none());
    source.observe(101 + SEQUENCE_HISTORY, None).unwrap();
    assert!(source.qualify(101, Some(&delta)).unwrap().is_none());
}

#[test]
fn repeated_structure_retains_origin_only_with_contiguous_evidence() {
    let structure = structure_minimal();
    let mut writer = DependencyDescriptorWriter::new();
    let repeated = encode(&mut writer, &keyframe(&structure));
    let mut changed = structure;
    changed.template_id_offset = 4;
    let changed = encode(&mut writer, &keyframe(&changed));
    let mut source = SourceContext::default();
    for (sequence, bytes, origin) in [
        (100, &repeated, 100),
        (101, &repeated, 100),
        (102, &changed, 102),
        (104, &changed, 104),
    ] {
        let qualified = source.observe(sequence, Some(bytes)).unwrap().unwrap();
        assert_eq!(
            (qualified.structure_sequence, qualified.structure_origin),
            (sequence, origin)
        );
    }
    let late = source.qualify(101, Some(&repeated)).unwrap().unwrap();
    assert_eq!((late.structure_sequence, late.structure_origin), (101, 100));
}

#[test]
fn normalized_reannouncement_does_not_fill_a_pruned_interval() {
    let mut writer = DependencyDescriptorWriter::new();
    let mut structure = structure_minimal();
    let repeated = encode(&mut writer, &keyframe(&structure));
    let mut source = SourceContext::default();
    let mut assignments = crate::dd::publication::Structures::default();
    for n in [100, 103] {
        let dd = source
            .observe_normalized(n, Some(&repeated), 1, &mut assignments)
            .unwrap()
            .unwrap();
        assert_eq!((dd.structure_sequence, dd.structure_origin), (n, 100));
    }
    assert!(source.qualify(102, Some(&[0, 0, 1])).unwrap().is_none());
    let mut continuation = delta(&structure, 0, 1);
    continuation.fields.set_custom_dtis(true);
    let raw = encode(&mut writer, &continuation);
    let retained = source
        .observe_normalized(105, Some(&raw), 1, &mut assignments)
        .unwrap()
        .unwrap();
    assert_eq!(retained.active_targets, None);
    assert_eq!(
        (retained.structure_sequence, retained.structure_origin),
        (103, 100)
    );
    structure.template_id_offset = 4;
    let changed = encode(&mut writer, &keyframe(&structure));
    let dd = source
        .observe_normalized(106, Some(&changed), 1, &mut assignments)
        .unwrap()
        .unwrap();
    assert_eq!(dd.structure_origin, 106);
}

#[test]
fn imported_paths_share_reservations_but_never_inherit_another_paths_active_mask() {
    let mut writer = DependencyDescriptorWriter::new();
    let mut full = SourceContext::default();
    let mut other = SourceContext::default();
    let mut assigned = crate::dd::publication::Structures::default();
    let mut s = structure_l1t3();
    s.template_id_offset = 63;
    let mut entry = keyframe(&s);
    entry.active_decode_targets = Some(1);
    let raw = encode(&mut writer, &entry);
    assert_eq!(
        full.observe_normalized(100, Some(&raw), 3, &mut assigned)
            .unwrap()
            .unwrap()
            .active_targets,
        Some(1)
    );
    let simple = encode(&mut writer, &delta(&s, 2, 1));
    assert!(matches!(
        other.observe_normalized(101, Some(&simple), 3, &mut assigned),
        Err(DdReadError::NoStructure)
    ));
    assert!(matches!(
        full.observe_normalized(101, Some(&simple), 2, &mut assigned),
        Err(DdReadError::ConflictingStructure)
    ));
    let mut ordinary = delta(&s, 2, 2);
    ordinary.fields.set_custom_dtis(true);
    let explicit = encode(&mut writer, &ordinary);
    let gap = other
        .observe_normalized(103, Some(&explicit), 3, &mut assigned)
        .unwrap()
        .unwrap();
    assert_eq!(gap.active_targets, None);
    let activity = |source: &mut SourceContext,
                    assigned: &mut crate::dd::publication::Structures,
                    n,
                    raw: &[u8]| {
        source
            .observe_normalized(n, Some(raw), 3, assigned)
            .unwrap()
            .unwrap()
            .active_targets
    };
    assert_eq!(activity(&mut other, &mut assigned, 104, &explicit), None);
    ordinary.active_decode_targets = Some(0);
    let pause = encode(&mut writer, &ordinary);
    assert_eq!(activity(&mut other, &mut assigned, 105, &pause), Some(0));
    assert_eq!(activity(&mut other, &mut assigned, 106, &explicit), Some(0));
    assert_eq!(activity(&mut other, &mut assigned, 104, &explicit), None);
    ordinary.active_decode_targets = Some(3);
    let resume = encode(&mut writer, &ordinary);
    assert_eq!(activity(&mut other, &mut assigned, 107, &resume), Some(3));
    assert_eq!(activity(&mut other, &mut assigned, 108, &explicit), Some(3));

    ordinary.fields.set_custom_dtis(false);
    ordinary.active_decode_targets = Some(0);
    let compact_pause = encode(&mut writer, &ordinary);
    assert_eq!(
        activity(&mut other, &mut assigned, 110, &compact_pause),
        Some(0)
    );
    ordinary.active_decode_targets = Some(1);
    let delayed = encode(&mut writer, &ordinary);
    assert_eq!(activity(&mut other, &mut assigned, 109, &delayed), Some(1));
    assert_eq!(activity(&mut other, &mut assigned, 111, &explicit), Some(0));
    assert_eq!(gap.structure_origin, 100);
    assert_eq!(
        gap.descriptor.frame_dependencies,
        ordinary.frame_dependencies
    );
    assert!(matches!(
        other.observe_normalized(99, Some(&explicit), 3, &mut assigned),
        Err(DdReadError::NoStructure)
    ));
    let mut other = SourceContext::default();
    let mut conflict = s.clone();
    conflict.templates[2].frame_diffs[0] = 4;
    let bad = encode(&mut writer, &keyframe(&conflict));
    assert!(matches!(
        other.observe_normalized(102, Some(&bad), 3, &mut assigned),
        Err(DdReadError::ConflictingStructure)
    ));
    let recovered = encode(&mut writer, &keyframe(&s));
    assert_eq!(
        other
            .observe_normalized(103, Some(&recovered), 3, &mut assigned)
            .unwrap()
            .unwrap()
            .active_targets,
        Some(7)
    );
    let qualified = full
        .observe_normalized(101, Some(&simple), 3, &mut assigned)
        .unwrap()
        .unwrap();
    assert_eq!(qualified.active_targets, Some(1));
    assert_eq!(
        qualified
            .descriptor
            .frame_dependencies
            .frame_diffs
            .as_slice(),
        &[1]
    );
    assert!(matches!(
        other.observe_normalized(102, Some(&bad), 3, &mut assigned),
        Err(DdReadError::ConflictingStructure)
    ));
    assert_eq!(
        other
            .observe_normalized(104, Some(&simple), 3, &mut assigned)
            .unwrap()
            .unwrap()
            .active_targets,
        Some(7)
    );
}

#[test]
fn authenticated_padding_preserves_context_but_does_not_bridge_an_unknown_position() {
    let structure = structure_minimal();
    let mut writer = DependencyDescriptorWriter::new();
    let seed = encode(&mut writer, &keyframe(&structure));
    let plain = encode(&mut writer, &delta(&structure, 0, 1));
    let mut source = SourceContext::default();
    source.observe(100, Some(&seed)).unwrap().unwrap();
    source.bridge_context_neutral_before(103, |range| range == (101..103));
    assert_eq!(
        source
            .observe(103, Some(&plain))
            .unwrap()
            .unwrap()
            .structure_sequence,
        100
    );
    source.bridge_context_neutral_before(106, |range| range == (105..106));
    assert!(source.observe(106, Some(&plain)).unwrap().is_none());
    source.bridge_context_neutral_before(108, |range| range == (107..108));
    assert!(source.observe(108, Some(&plain)).unwrap().is_none());
}

#[test]
fn late_packets_read_their_original_mask_without_rolling_back_current_context() {
    let structure = structure_l1t3();
    let mut writer = DependencyDescriptorWriter::new();
    let seed = encode(&mut writer, &keyframe(&structure));
    let plain = encode(&mut writer, &delta(&structure, 0, 1));
    let mut update = delta(&structure, 0, 2);
    update.active_decode_targets = Some(1);
    let update = encode(&mut writer, &update);
    let mut source = SourceContext::default();
    source.observe(20, Some(&seed)).unwrap();
    source.observe(21, Some(&plain)).unwrap();
    source.observe(22, Some(&update)).unwrap();
    assert_eq!(
        source
            .observe(21, Some(&plain))
            .unwrap()
            .unwrap()
            .active_targets,
        Some(7)
    );
    assert_eq!(
        source
            .observe(23, Some(&plain))
            .unwrap()
            .unwrap()
            .active_targets,
        Some(1)
    );
    source.observe(4117, None).unwrap();
    assert!(source.observe(21, Some(&plain)).unwrap().is_none());
}

#[test]
fn frame_conflict_is_sticky_and_history_is_bounded_across_wrap() {
    use crate::dd::DecodeTargetIndication;
    let mut frames = Frames::with_anchor(65_535);
    let structure = structure_minimal();
    let mut descriptor = delta(&structure, 0, u16::MAX);
    descriptor.end_of_frame = false;
    let mut evidence = Qualified {
        descriptor,
        active_targets: Some(1),
        structure_sequence: 0,
        structure_origin: 0,
        target_chains: structure.decode_target_protected_by,
    };
    assert_eq!(frames.observe(20, &evidence), FrameStatus::Resolved(65_535));
    evidence.descriptor.start_of_frame = false;
    evidence.descriptor.end_of_frame = true;
    assert_eq!(frames.observe(22, &evidence), FrameStatus::Resolved(65_535));
    let held = frames.proof(65_535, evidence.structure_origin).unwrap();
    assert!(!held.is_contradicted());
    assert!(frames.proof(65_535, 1).is_none());
    assert!(frames.proof(65_536, 0).is_none());
    evidence.descriptor.end_of_frame = false;
    evidence.descriptor.frame_dependencies.dtis[0] = DecodeTargetIndication::NotPresent;
    assert_eq!(
        frames.observe_late(21, &evidence),
        FrameStatus::Contradictory(65_535)
    );
    assert!(held.is_contradicted());
    assert!(frames.proof(65_535, 0).is_none());
    evidence.descriptor.frame_number = 511;
    assert_eq!(frames.observe_late(19, &evidence), FrameStatus::Unresolved);
    evidence.descriptor.frame_number = 0;
    assert_eq!(frames.observe(23, &evidence), FrameStatus::Resolved(65_536));
    let successor = frames.proof(65_536, 0).unwrap();
    evidence.descriptor.frame_number = 32_768;
    assert_eq!(frames.observe(24, &evidence), FrameStatus::Unresolved);
    evidence.descriptor.frame_number = 511;
    assert_eq!(
        frames.observe(535, &evidence),
        FrameStatus::Resolved(66_047)
    );
    evidence.descriptor.frame_number = u16::MAX;
    assert_eq!(frames.observe(20, &evidence), FrameStatus::Unresolved);
    assert!(held.is_contradicted());
    assert!(!successor.is_contradicted());
}

#[test]
fn filtered_entry_refusal_and_suspension_fence_are_transactional() {
    use crate::dd::DecodeTargetIndication;
    let structure = structure_l1t3();
    let mut evidence = Qualified {
        descriptor: delta(&structure, 0, 0),
        active_targets: Some(7),
        structure_sequence: 0,
        structure_origin: 0,
        target_chains: structure.decode_target_protected_by,
    };
    let mut branch = FilteredBranch::new(DecodeTarget::new(0).unwrap(), true);
    let never = |_| panic!("ineligible packet reached enqueue");
    let offer =
        |branch: &mut FilteredBranch, seq, evidence: &Qualified, action: fn(Enqueue) -> bool| {
            branch.offer(
                seq,
                FrameStatus::Resolved(u64::from(evidence.descriptor.frame_number)),
                Some(evidence),
                action,
            )
        };
    assert_eq!(
        offer(&mut branch, 100, &evidence, never),
        Decision::AwaitingEntry
    );
    // An independent restart does not rely on a previous protecting chain.
    evidence.descriptor.frame_dependencies.frame_diffs.clear();
    assert_ne!(evidence.descriptor.frame_dependencies.chain_diffs[0], 0);
    assert_eq!(
        offer(&mut branch, 101, &evidence, |kind| {
            assert_eq!(kind, Enqueue::Enter);
            false
        }),
        Decision::Refused
    );
    assert_eq!(
        offer(&mut branch, 101, &evidence, |kind| {
            assert_eq!(kind, Enqueue::Enter);
            true
        }),
        Decision::Entered
    );

    evidence.descriptor.frame_number = 1;
    evidence.descriptor.frame_dependencies.dtis[0] = DecodeTargetIndication::NotPresent;
    assert_eq!(offer(&mut branch, 102, &evidence, never), Decision::Omitted);
    evidence.active_targets = Some(6);
    assert_eq!(
        offer(&mut branch, 103, &evidence, never),
        Decision::Suspended
    );
    assert_eq!(offer(&mut branch, 102, &evidence, never), Decision::Fenced);
    evidence.descriptor.frame_number = 2;
    evidence.descriptor.frame_dependencies.dtis[0] = DecodeTargetIndication::Required;
    evidence.active_targets = Some(7);
    assert_eq!(
        offer(&mut branch, 104, &evidence, |_| true),
        Decision::Entered
    );
    assert_eq!(
        branch.offer(103, FrameStatus::Unresolved, None, never),
        Decision::Fenced
    );
    evidence.descriptor.frame_number = 3;
    evidence.descriptor.frame_dependencies.frame_diffs.push(1);
    assert_eq!(
        offer(&mut branch, 105, &evidence, |kind| {
            assert_eq!(kind, Enqueue::Continue);
            true
        }),
        Decision::Admitted
    );

    branch.select(DecodeTarget::new(2).unwrap());
    evidence.descriptor.frame_number = 4;
    evidence.descriptor.frame_dependencies.frame_diffs.clear();
    assert_eq!(
        offer(&mut branch, 106, &evidence, |kind| {
            assert_eq!(kind, Enqueue::Enter);
            true
        }),
        Decision::Entered
    );
    assert_eq!(branch.selected_target().index(), 2);
}

#[test]
fn unresolved_is_not_invalid_and_invalid_does_not_change_context() {
    let structure = structure_minimal();
    let mut writer = DependencyDescriptorWriter::new();
    let seed = encode(&mut writer, &keyframe(&structure));
    let delta = encode(&mut writer, &delta(&structure, 0, 2));
    assert!(parse_independent(&delta).unwrap().is_none());
    assert_eq!(
        parse_independent(&[0xc0, 0, 1, 0x80]).unwrap_err(),
        DdReadError::Truncated
    );
    let mut source = SourceContext::default();
    source.observe(10, Some(&seed)).unwrap();
    assert_eq!(
        source.observe(11, Some(&[0xc0])).unwrap_err(),
        DdReadError::Truncated
    );
    assert!(source.observe(11, Some(&delta)).unwrap().is_some());
}
