use super::*;
use crate::dd::{DependencyDescriptor, DependencyDescriptorReader, MAX_DD_LEN, test_utils::*};

fn normalize(
    n: &mut Normalizer,
    descriptor: DependencyDescriptor,
    sequence: u64,
) -> Result<Vec<u8>, Failure> {
    let mut q = Qualified {
        descriptor,
        active_targets: Some(1),
        structure_sequence: sequence,
        structure_origin: sequence,
        target_chains: Default::default(),
    };
    let mut buf = [0; MAX_DD_LEN];
    let len = n.encode(&mut q, &mut buf)?;
    Ok(buf[..len].to_vec())
}

#[test]
fn ordinary_fragments_use_the_assigned_row_and_explicit_effective_targets() {
    let mut n = Normalizer::default();
    let mut s = structure_l1t3();
    s.template_id_offset = 63;
    let mut reader = DependencyDescriptorReader::new();
    let first = normalize(&mut n, keyframe(&s), 1).unwrap();
    reader.read(&first).unwrap();
    s.templates[1].frame_diffs[0] = 3;
    let replacement = normalize(&mut n, keyframe(&s), 2).unwrap();
    assert_eq!(reader.read(&replacement).unwrap().template_id, 2);
    let mut d = delta(&s, 1, 2);
    let bytes = normalize(&mut n, d.clone(), 2).unwrap();
    let packet = reader.read(&bytes).unwrap();
    assert_eq!(packet.template_id, 3);
    assert!(packet.fields.custom_dtis());
    assert_eq!(packet.frame_dependencies, d.frame_dependencies);
    d.fields.set_custom_dtis(true);
    d.frame_dependencies.dtis = dtis("-RR");
    let bytes = normalize(&mut n, d.clone(), 2).unwrap();
    assert_eq!(
        reader.read(&bytes).unwrap().frame_dependencies,
        d.frame_dependencies
    );
    s.template_id_offset = 39;
    assert_eq!(normalize(&mut n, keyframe(&s), 4).unwrap(), replacement);
    assert_eq!(normalize(&mut n, delta(&s, 1, 3), 2), Err(Failure::Invalid));
}

#[test]
fn lifetime_blocks_are_never_recycled() {
    let mut n = Normalizer::default();
    let mut s = structure_minimal();
    for _ in 1..16 {
        s.templates.push(template(0, 0, "R", &[1], &[]));
    }
    for i in 0..4 {
        s.templates[1].frame_diffs[0] = i + 1;
        let bytes = normalize(&mut n, keyframe(&s), i.into()).unwrap();
        assert_eq!(u16::from(bytes[0] & 63), i * 16);
    }
    s.template_id_offset = 60;
    s.templates[1].frame_diffs[0] = 1;
    assert_eq!(normalize(&mut n, keyframe(&s), 5).unwrap()[0] & 63, 0);
    s.templates[1].frame_diffs[0] = 5;
    assert_eq!(normalize(&mut n, keyframe(&s), 6), Err(Failure::Retire));
    assert_eq!(
        normalize(&mut n, keyframe(&structure_l1t3()), 7),
        Err(Failure::Retire)
    );
}

#[test]
fn receiver_refuses_a_whole_conflicting_block_without_claiming_free_rows() {
    let mut assigned = Structures::default();
    let mut s = structure_l3t1_with_resolutions();
    s.template_id_offset = 63;
    assigned.accept(3, &s).unwrap();
    let mut conflict = s.clone();
    conflict.resolutions[1].width = 1;
    assert_eq!(assigned.accept(3, &conflict), Err(Failure::Invalid));
    conflict.template_id_offset = 61;
    assert_eq!(assigned.accept(3, &conflict), Err(Failure::Invalid));
    conflict.template_id_offset = 60;
    assert_eq!(assigned.accept(2, &conflict), Err(Failure::Invalid));
    assigned.accept(3, &conflict).unwrap();
    assigned.accept(3, &s).unwrap();
}
