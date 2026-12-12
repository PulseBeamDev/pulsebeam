use super::*;
use pulsebeam_core::media::{
    Packet,
    descriptor::{
        DecodeTargetIndication, FrameDependencyTemplate, Publisher, TemplateDependencyStructure,
    },
};
use std::{num::NonZeroUsize, rc::Rc};

const AT: Duration = Duration::from_secs(1);
const LIFE: Duration = Duration::from_millis(10);
const LIMIT: Usage = Usage {
    packets: 3,
    bytes: 90_000,
};

#[test]
fn ordered_spatial_picture_is_atomic_and_keeps_shared_backing() {
    let base = FrameDependencyTemplate {
        dtis: [DecodeTargetIndication::Switch].into_iter().collect(),
        ..Default::default()
    };
    let upper = FrameDependencyTemplate {
        spatial_id: 1,
        frame_diffs: [1].into_iter().collect(),
        ..base.clone()
    };
    let first = DependencyDescriptor {
        frame_number: u16::MAX,
        frame_dependencies: base.clone(),
        attached_structure: Some(Box::new(TemplateDependencyStructure {
            decode_target_count: 1,
            templates: [base, upper.clone()].into_iter().collect(),
            ..Default::default()
        })),
        ..Default::default()
    };
    let last = DependencyDescriptor {
        template_id: 1,
        frame_dependencies: upper,
        ..Default::default()
    };
    let mut publisher = Publisher::new(first.frame_number);
    let wire = [Some(first), None, Some(last)]
        .into_iter()
        .enumerate()
        .map(|(i, facts)| {
            let packet = Packet {
                sequence: u32::try_from(i).unwrap(),
                timestamp: 77,
                marker: i == 2,
                first: i != 1,
                last: i != 0,
                payload: (),
            };
            publisher.write(&packet, facts.as_ref()).unwrap()
        })
        .collect::<Vec<_>>();
    let data: Rc<[u8]> = vec![37; 30_000].into();
    let fragment = |sequence| Input {
        source: 1,
        sequence,
        timestamp: 77,
        arrived_at: AT,
        retained_bytes: NonZeroUsize::new(data.len()).unwrap(),
        packet: data.clone(),
    };
    let begin = |limits| {
        let mut a = Assembler::new(1, limits, LIFE);
        assert!(
            a.push(AT, fragment(65_535), false, wire[0].as_bytes())
                .unwrap()
                .is_none()
        );
        a
    };
    let mut assembly = begin(LIMIT);
    let end = wire[1].as_bytes();
    let top = wire[2].as_bytes();
    assert!(
        assembly
            .push(AT, fragment(65_536), false, end)
            .unwrap()
            .is_none()
    );
    assert_eq!(assembly.deadline(), Some(AT + LIFE));
    let picture = assembly
        .push(AT, fragment(65_537), true, top)
        .unwrap()
        .unwrap();
    assert_eq!(
        (picture.timestamp, picture.first, picture.last),
        (77, 65_535, 65_537)
    );
    assert_eq!(picture.frames.len(), 2);
    assert_eq!(picture.frames[0].fragments.len(), 2);
    assert!(Rc::ptr_eq(&picture.frames[1].fragments[0], &data));
    assert_eq!(assembly.deadline(), None);

    let mut missing = begin(LIMIT);
    assert_eq!(
        missing.push(AT, fragment(65_537), true, top).unwrap_err(),
        Discontinuity::Gap
    );
    assert_eq!(missing.deadline(), None);
    let mut late = begin(LIMIT);
    assert_eq!(
        late.push(AT + LIFE, fragment(65_536), true, end)
            .unwrap_err(),
        Discontinuity::Expired
    );
    assert_eq!(late.deadline(), None);
    let mut restart = fragment(65_537);
    restart.arrived_at = AT + LIFE;
    assert!(
        late.push(AT + LIFE, restart, false, wire[0].as_bytes())
            .unwrap()
            .is_none()
    );
    assert_eq!(late.gap(65_538..65_539), Discontinuity::Gap);
    assert_eq!(late.deadline(), None);
    assert_eq!(late.poll(AT), Err(Discontinuity::Clock));
    let mut replaced = Assembler::new(2, LIMIT, LIFE);
    assert_eq!(
        replaced
            .push(AT, fragment(65_535), false, wire[0].as_bytes())
            .unwrap_err(),
        Discontinuity::Retired
    );
    let mut tail = fragment(65_536);
    tail.source = 2;
    assert_eq!(
        replaced.push(AT, tail, true, end).unwrap_err(),
        Discontinuity::Conflict
    );
    let mut wrong = fragment(65_536);
    wrong.timestamp += 1;
    assert_eq!(
        begin(LIMIT).push(AT, wrong, true, end).unwrap_err(),
        Discontinuity::Conflict
    );
    for capacity in [
        Usage {
            packets: 1,
            ..LIMIT
        },
        Usage {
            bytes: 59_999,
            ..LIMIT
        },
    ] {
        let mut full = begin(capacity);
        assert_eq!(
            full.push(AT, fragment(65_536), true, end).unwrap_err(),
            Discontinuity::Capacity
        );
        assert_eq!(full.deadline(), None);
    }
}
