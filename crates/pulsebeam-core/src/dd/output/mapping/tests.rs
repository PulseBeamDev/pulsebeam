use std::time::Duration;

use crate::dd::{DependencyDescriptorReader, evidence::SourceContext};

use super::*;

const HF: [&[u8]; 2] = [&[0x80, 0, 0, 0x80, 0, 0x3b, 0x40, 0], &[0, 0, 0]];
const AF: [&[u8]; 2] = [&[0x80, 0, 42, 0x80, 0, 0xe0], &[0x40, 0, 42]];

fn packet(source: u8, sequence: u64, mode: Mode, entry: bool, q: &Qualified) -> Packet<'_, u8> {
    Packet {
        source,
        output_sequence: sequence,
        mode,
        entry,
        dd: Some(Evidence {
            qualified: q,
            frame: u64::from(q.descriptor.frame_number),
        }),
    }
}

#[test]
fn late_message_join_preserves_frame_number_and_gap_across_wrap() {
    let mut context = SourceContext::default();
    let mut output = OutputMapper::preserve_first_frame();
    let mut receiver = DependencyDescriptorReader::new();
    let now = Instant::now();
    for (sequence, frame) in [(100, 65_535_u64), (101, 65_537)] {
        let [.., hi, lo] = frame.to_be_bytes();
        let raw = [0xc0, hi, lo, 0x80, 0, 0xe0];
        let q = context.observe(sequence, Some(&raw)).unwrap().unwrap();
        let mut input = packet(1, sequence, Mode::Whole, false, &q);
        input.dd.as_mut().unwrap().frame = frame;
        output
            .offer(now, now + Duration::from_secs(1), input, |bytes| {
                let dd = receiver.read(bytes.unwrap()).unwrap();
                assert_eq!(dd.frame_number, q.descriptor.frame_number);
                true
            })
            .unwrap();
    }
}

#[test]
fn appendix_filtered_h264_and_av1_rewrite_masks_without_changing_dependencies() {
    for pair in [HF, AF] {
        let mut context = SourceContext::default();
        let mut receiver = DependencyDescriptorReader::new();
        let mut normalizer = crate::dd::publication::Normalizer::default();
        let mut output = OutputMapper::new(77);
        let now = Instant::now();
        let until = now + Duration::from_millis(120);
        for (sequence, raw) in (100..).zip(pair) {
            let mut q = context.observe(sequence, Some(raw)).unwrap().unwrap();
            let mut wire = [0; MAX_DD_LEN];
            let len = normalizer.encode(&mut q, &mut wire).unwrap();
            if sequence != 100 {
                assert!(len > raw.len());
                assert!(q.descriptor.fields.custom_dtis());
            }
            let target = u8::try_from(q.active_targets.unwrap().trailing_zeros()).unwrap();
            output
                .offer(
                    now,
                    until,
                    packet(1, sequence, Mode::Filtered(target), sequence == 100, &q),
                    |bytes| {
                        let bytes = bytes.unwrap();
                        let dd = receiver.read(bytes).unwrap();
                        assert_eq!(dd.frame_number, 77);
                        assert_eq!(receiver.active_decode_targets(), 1 << target);
                        if sequence == 100 {
                            assert_eq!(dd.active_decode_targets, Some(1 << target));
                        } else {
                            assert_eq!(dd.active_decode_targets, None);
                            assert_eq!(bytes.len(), raw.len());
                        }
                        assert_eq!(dd.start_of_frame, q.descriptor.start_of_frame);
                        assert_eq!(dd.end_of_frame, q.descriptor.end_of_frame);
                        assert_eq!(dd.frame_dependencies, q.descriptor.frame_dependencies);
                        true
                    },
                )
                .unwrap();
        }
    }
}

#[test]
fn client_keeps_an_explicit_dti_when_the_committed_row_differs() {
    use crate::dd::DecodeTargetIndication::{Required, Switch};
    let mut context = SourceContext::default();
    let mut output = OutputMapper::new(77);
    let mut receiver = DependencyDescriptorReader::new();
    let now = Instant::now();
    let mut entry = AF[0].to_vec();
    entry[0] |= 0x40;
    for (sequence, raw) in (100..).zip([entry.as_slice(), &[0xc0, 0, 43]]) {
        let mut q = context.observe(sequence, Some(raw)).unwrap().unwrap();
        if sequence == 101 {
            let dti = &mut q.descriptor.frame_dependencies.dtis[0];
            *dti = if *dti == Required { Switch } else { Required };
            q.descriptor.fields.set_custom_dtis(true);
        }
        output
            .offer(
                now,
                now + Duration::from_millis(120),
                packet(1, sequence, Mode::Whole, sequence == 100, &q),
                |bytes| {
                    let dd = receiver.read(bytes.unwrap()).unwrap();
                    assert_eq!(dd.frame_dependencies, q.descriptor.frame_dependencies);
                    if sequence == 101 {
                        assert!(dd.fields.custom_dtis());
                    }
                    true
                },
            )
            .unwrap();
    }
}

#[test]
fn prepared_output_commits_once_and_cannot_survive_context_loss() {
    let now = Instant::now();
    let mut context = SourceContext::default();
    let entry = context.observe(10, Some(AF[0])).unwrap().unwrap();
    let continuation = context.observe(11, Some(AF[1])).unwrap().unwrap();
    let mut mapper = OutputMapper::new(77);
    let prepare_entry = |mapper: &OutputMapper<_>| {
        mapper
            .prepare(
                now,
                Retention::SenderLifetime,
                packet(1, 100, Mode::Filtered(0), true, &entry),
            )
            .unwrap()
    };
    let prepare_tail = |mapper: &OutputMapper<_>| {
        mapper.prepare(
            now,
            Retention::SenderLifetime,
            packet(1, 101, Mode::Filtered(0), false, &continuation),
        )
    };
    let staged = prepare_entry(&mapper);
    let superseded = prepare_entry(&mapper);
    assert!(matches!(prepare_tail(&mapper), Err(Rejected::Bootstrap)));
    let mut receiver = DependencyDescriptorReader::new();
    assert_eq!(
        receiver
            .read(staged.descriptor().unwrap())
            .unwrap()
            .frame_number,
        77
    );
    mapper.commit(staged).unwrap();
    assert_eq!(mapper.commit(superseded), Err(Rejected::Stale));
    let tail = prepare_tail(&mapper).unwrap();
    assert_eq!(
        receiver
            .read(tail.descriptor().unwrap())
            .unwrap()
            .frame_number,
        77
    );
    mapper.lose_context();
    assert!(!mapper.is_current(&tail));
    assert_eq!(mapper.commit(tail), Err(Rejected::Stale));
    assert!(matches!(prepare_tail(&mapper), Err(Rejected::Bootstrap)));
}

#[test]
fn old_structure_reservations_cannot_cross_a_new_mapping() {
    let now = Instant::now();
    let until = now + Duration::from_millis(120);
    let mut context = SourceContext::default();
    let initial = context.observe(10, Some(AF[0])).unwrap().unwrap();
    let prior = context.observe(11, Some(AF[1])).unwrap().unwrap();
    let replacement = context.observe(12, Some(AF[0])).unwrap().unwrap();
    let current = context.observe(13, Some(AF[1])).unwrap().unwrap();
    assert_eq!(
        context
            .qualify(11, Some(AF[1]))
            .unwrap()
            .unwrap()
            .structure_sequence,
        10
    );
    assert_eq!(current.structure_sequence, 12);
    let mut mapper = OutputMapper::new(u16::MAX);
    let mut receiver = DependencyDescriptorReader::new();
    let mut check = |bytes: Option<&[u8]>, expected| {
        assert_eq!(
            receiver.read(bytes.unwrap()).unwrap().frame_number,
            expected
        );
        true
    };
    mapper
        .offer(
            now,
            until,
            packet(1, 100, Mode::Whole, false, &initial),
            |b| check(b, u16::MAX),
        )
        .unwrap();
    mapper
        .offer(
            now,
            until,
            packet(1, 102, Mode::Whole, false, &replacement),
            |b| check(b, u16::MAX),
        )
        .unwrap();
    assert_eq!(
        mapper.offer(
            now,
            until,
            packet(1, 101, Mode::Whole, false, &prior),
            |_| unreachable!()
        ),
        Err(Rejected::Stale)
    );
    mapper
        .offer(
            now,
            until,
            packet(1, 103, Mode::Whole, false, &current),
            |b| check(b, u16::MAX),
        )
        .unwrap();
    mapper
        .offer(
            now,
            until,
            packet(2, 105, Mode::Whole, true, &initial),
            |b| check(b, 0),
        )
        .unwrap();
}

#[test]
fn current_templates_remain_usable_after_repair_expiry() {
    let now = Instant::now();
    let mut source = SourceContext::default();
    let initial = source.observe(10, Some(AF[0])).unwrap().unwrap();
    let continuation = source.observe(11, Some(AF[1])).unwrap().unwrap();
    let mut mapper = OutputMapper::new(0);
    let mut reader = DependencyDescriptorReader::new();
    let interval = Duration::from_millis(100);
    mapper
        .offer(
            now,
            now + interval,
            packet(1, 100, Mode::Whole, true, &initial),
            |bytes| {
                reader.read(bytes.unwrap()).unwrap();
                true
            },
        )
        .unwrap();
    let resumed = now + interval * 2;
    mapper
        .offer(
            resumed,
            resumed + interval,
            packet(1, 101, Mode::Whole, false, &continuation),
            |bytes| {
                assert!(
                    reader
                        .read(bytes.unwrap())
                        .unwrap()
                        .attached_structure
                        .is_none()
                );
                true
            },
        )
        .unwrap();
}

#[test]
fn refused_bootstrap_and_context_loss_do_not_publish_references() {
    let mut context = SourceContext::default();
    let seed = context.observe(1, Some(AF[0])).unwrap().unwrap();
    let delta = context.observe(2, Some(AF[1])).unwrap().unwrap();
    let now = Instant::now();
    let until = now + Duration::from_millis(120);
    let mut output = OutputMapper::new(10);
    let mode = Mode::Filtered(0);
    assert_eq!(
        output.offer(now, until, packet(1, 100, mode, true, &seed), |_| false),
        Err(Rejected::Admission)
    );
    assert_eq!(
        output.offer(
            now,
            until,
            packet(1, 101, mode, false, &delta),
            |_| unreachable!()
        ),
        Err(Rejected::Bootstrap)
    );
    assert_eq!(
        output.offer(now, until, packet(1, 100, mode, true, &seed), |_| true),
        Ok(())
    );
    let replacement = output
        .prepare_after_context_loss(now, until, packet(2, 101, mode, true, &seed))
        .unwrap();
    assert!(replacement.descriptor().is_some());
    // The carrier refuses the proposal. Old-scope references still use the
    // committed structure, and the skipped replacement did not consume 101.
    assert_eq!(
        output.offer(now, until, packet(1, 101, mode, false, &delta), |bytes| {
            bytes.is_some()
        }),
        Ok(())
    );
    assert_eq!(output.commit(replacement), Err(Rejected::Stale));
    output.lose_context();
    assert_eq!(
        output.offer(
            now,
            until,
            packet(1, 102, mode, false, &delta),
            |_| unreachable!()
        ),
        Err(Rejected::Bootstrap)
    );
    assert_eq!(
        output.offer(
            now,
            until,
            packet(1, 102, Mode::Whole, false, &delta),
            |_| unreachable!()
        ),
        Err(Rejected::Bootstrap)
    );
    // A genuinely undescribed original may still use the whole-stream path.
    assert_eq!(
        output.offer(
            now,
            until,
            Packet {
                source: 1,
                output_sequence: 102,
                mode: Mode::Whole,
                entry: false,
                dd: None
            },
            |bytes| bytes.is_none()
        ),
        Ok(())
    );
    assert_eq!(
        output.offer(
            now,
            until,
            packet(1, 100, mode, true, &seed),
            |_| unreachable!()
        ),
        Err(Rejected::Stale)
    );
}
