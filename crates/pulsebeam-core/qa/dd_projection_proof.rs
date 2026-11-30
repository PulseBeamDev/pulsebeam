#![cfg(test)]

use std::time::Instant;

use pulsebeam_core::dd::evidence::{
    Decision, DecodeTarget, Enqueue, FilteredBranch, FrameStatus, Frames, ProjectionContext,
    ProjectionEvidence, Qualified, SourceContext, TargetSet,
};
use pulsebeam_core::dd::output::{Evidence, Mode, OutputMapper, Packet, Rejected, Retention};
use pulsebeam_core::dd::temporal::TemporalDdSource;
use pulsebeam_core::dd::{
    DecodeTargetIndication as Dti, DependencyDescriptorReader, DependencyDescriptorWriter,
    MAX_DD_LEN, RawDependencyDescriptor,
};
use pulsebeam_core::fabric::wan::OmissionRun;

// Wire literals, not generated with the production reader/writer. The prior L1T1
// lease occupies ID 0. L1T3 maps source IDs 0..=2 to output IDs 1..=3, with
// templates SSS/-SS/--D and both template frame and chain diffs 4/2/1.
// The output anchor is 0xfffe for source frame 0; projection preserves frame
// distance even when several source positions do not get an output packet.
const PRIOR: &[u8] = &[0xc0, 0xff, 0xfd, 0x98, 0, 0xe8, 0x22, 0, 0];
const BASE_START: &[u8] = &[
    0x81, 0xff, 0xfe, 0xd8, 0x22, 0x5e, 0xa2, 0x81, 0x9a, 0x28, 0x14, 0x21, 0x10, 0,
]; // attachment + target 001 + empty frame refs and chain reset
const BASE_END: &[u8] = &[0x41, 0xff, 0xfe, 0x18, 0];
const MIDDLE_SWITCH: &[u8] = &[0xc2, 0, 0, 0x42]; // source frame 2, target 010
const BASE_CONTINUE: &[u8] = &[0xc1, 0, 2]; // source frame 4, inherits the admitted mask
const MIDDLE_CONTINUE: &[u8] = &[0xc2, 0, 4]; // source frame 6, inherited target and diffs
const WHOLE_REFRESH: &[u8] = &[
    0xc1, 0, 4, 0x98, 0x22, 0x5e, 0xa2, 0x81, 0x9a, 0x28, 0x14, 0x21, 0, 0,
]; // fresh attachment, implicit all-targets mask

struct Observation(Qualified, FrameStatus);

#[derive(Default)]
struct Ingress {
    context: SourceContext,
    frames: Frames,
}

impl Ingress {
    fn observe(
        &mut self,
        seq: u64,
        raw: &RawDependencyDescriptor,
        omission: Option<OmissionRun>,
    ) -> Option<Observation> {
        self.context.bridge_context_neutral_before(seq, |gap| {
            omission
                .and_then(|run| run.positions(seq))
                .is_some_and(|proof| proof.start <= gap.start)
        });
        let qualified = self.context.observe(seq, Some(&raw.0)).unwrap()?;
        let frame = self.frames.observe(seq, &qualified);
        Some(Observation(qualified, frame))
    }
}

struct Egress {
    now: Instant,
    mapper: OutputMapper<u8>,
}

impl Egress {
    fn emit(&mut self, packet: Packet<'_, u8>, expected: Option<&[u8]>) -> bool {
        let sequence = packet.output_sequence;
        self.mapper
            .offer(self.now, Retention::SenderLifetime, packet, |bytes| {
                assert_eq!(bytes, expected, "output packet {sequence}");
                true
            })
            .unwrap();
        true
    }
}

fn packet(
    source: u8,
    output_sequence: u64,
    mode: Mode,
    entry: bool,
    observed: Option<&Observation>,
) -> Packet<'_, u8> {
    Packet {
        source,
        output_sequence,
        mode,
        entry,
        dd: observed.and_then(|Observation(qualified, frame)| match *frame {
            FrameStatus::Resolved(frame) => Some(Evidence { qualified, frame }),
            _ => None,
        }),
    }
}

fn project(observed: &Observation, receiver: &Ingress, targets: TargetSet) -> bool {
    let context = receiver.context.projection_demand_context().unwrap();
    assert_eq!(
        context,
        ProjectionContext {
            attachment: 100,
            active_targets: 0b111,
        },
    );
    ProjectionEvidence::new(&observed.0, observed.1)
        .is_some_and(|proof| proof.excludes(context, targets))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum History {
    Forwarded,
    QueuedTail,
    Loss,
}

fn run(history: History) {
    let mut temporal = TemporalDdSource::new(3);
    let mut sender = Ingress::default();
    let mut receiver = Ingress::default();
    let mut egress = Egress {
        now: Instant::now(),
        mapper: OutputMapper::new(0xfffd),
    };
    let prior = TemporalDdSource::new(1).next(true).unwrap();
    let prior = Ingress::default().observe(1, &prior, None).unwrap();
    egress.emit(packet(0, 200, Mode::Whole, true, Some(&prior)), Some(PRIOR));

    let mut branch = FilteredBranch::new(DecodeTarget::new(0).unwrap(), true);
    let mode = Mode::Filtered(0);
    let root = temporal.next_frame(true, 2).unwrap();
    let [first, tail] = root.as_slice() else {
        panic!("two-packet keyframe");
    };
    for (raw, seq, out, enqueue, decision, bytes) in [
        (
            first,
            100,
            201,
            Enqueue::Enter,
            Decision::Entered,
            BASE_START,
        ),
        (
            tail,
            101,
            202,
            Enqueue::Continue,
            Decision::Admitted,
            BASE_END,
        ),
    ] {
        sender.observe(seq, raw, None).unwrap();
        let received = receiver.observe(seq, raw, None).unwrap();
        assert_eq!(received.1, FrameStatus::Resolved(0));
        assert_eq!(
            branch.offer(seq, received.1, Some(&received.0), |stage| {
                assert_eq!(stage, enqueue);
                egress.emit(
                    packet(1, out, mode, stage == Enqueue::Enter, Some(&received)),
                    Some(bytes),
                )
            }),
            decision,
        );
        if seq == 100 || history != History::QueuedTail {
            assert!(branch.confirm_forwarded(seq));
        }
    }

    let top = temporal.next(false).unwrap();
    let top = sender.observe(102, &top, None).unwrap();
    assert!(project(&top, &receiver, branch.requested_targets()));
    let omit_one = OmissionRun::new(1).unwrap();

    let middle_target = DecodeTarget::new(1).unwrap();
    branch.select(middle_target);
    assert_eq!(branch.requested_targets().mask(), 0b011);
    let middle = temporal.next(false).unwrap();
    let sent = sender.observe(103, &middle, None).unwrap();
    assert!(!project(&sent, &receiver, branch.requested_targets()));
    if history != History::Loss {
        let received = receiver.observe(103, &middle, Some(omit_one)).unwrap();
        assert_eq!(received.1, FrameStatus::Resolved(2));
        // The hop keeps this frame for the pending target. Both of its
        // dependencies point to frame 0, so a complete forwarded root allows
        // entry here, while a queued tail keeps the endpoint on target 0.
        if history == History::Forwarded {
            assert_eq!(
                branch.offer(103, received.1, Some(&received.0), |stage| {
                    assert_eq!(stage, Enqueue::Enter);
                    egress.emit(
                        packet(1, 203, Mode::Filtered(1), true, Some(&received)),
                        Some(MIDDLE_SWITCH),
                    )
                }),
                Decision::Entered,
            );
            assert_eq!(branch.selected_target(), middle_target);
            assert_eq!(branch.requested_targets().mask(), 0b010);
            assert!(branch.confirm_forwarded(103));
        } else {
            assert_eq!(
                branch.offer(103, received.1, Some(&received.0), |_| panic!(
                    "endpoint omission"
                )),
                Decision::Omitted,
            );
            assert!(!branch.confirm_forwarded(103));
        }
    }
    let top = temporal.next(false).unwrap();
    let top = sender.observe(104, &top, None).unwrap();
    assert!(project(&top, &receiver, branch.requested_targets()));

    let base = temporal.next(false).unwrap();
    let sent = sender.observe(105, &base, None).unwrap();
    assert!(!project(&sent, &receiver, branch.requested_targets()));
    let received = receiver.observe(105, &base, Some(omit_one));
    if history == History::Loss {
        // The proof on 105 covers 104 only. It cannot make lost 103 neutral.
        assert!(received.is_none());
        assert_eq!(
            branch.offer(105, FrameStatus::Unresolved, None, |_| panic!(
                "unresolved DD"
            )),
            Decision::Suspended,
        );
        assert!(branch.awaiting_entry());
        assert_eq!(
            egress.mapper.offer(
                egress.now,
                Retention::SenderLifetime,
                packet(1, 203, mode, false, None),
                |_| panic!("filtered media cannot omit DD"),
            ),
            Err(Rejected::Bootstrap),
        );
        egress.emit(packet(1, 203, Mode::Whole, false, None), None);
        let delta = temporal.next(false).unwrap();
        assert!(receiver.observe(106, &delta, None).is_none());
        egress.emit(packet(1, 204, Mode::Whole, false, None), None);
        let refresh = temporal.next(true).unwrap();
        let refresh = receiver.observe(107, &refresh, None).unwrap();
        assert_eq!(refresh.1, FrameStatus::Resolved(6));
        egress.emit(
            packet(1, 205, Mode::Whole, false, Some(&refresh)),
            Some(WHOLE_REFRESH),
        );
        return;
    }

    let received = received.unwrap();
    assert_eq!(received.1, FrameStatus::Resolved(4));
    let (active, out) = if history == History::Forwarded {
        (middle_target, 204)
    } else {
        (DecodeTarget::new(0).unwrap(), 203)
    };
    let mode = Mode::Filtered(active.index());
    assert_eq!(
        branch.offer(105, received.1, Some(&received.0), |stage| {
            assert_eq!(stage, Enqueue::Continue);
            egress.emit(
                packet(1, out, mode, false, Some(&received)),
                Some(BASE_CONTINUE),
            )
        }),
        Decision::Admitted,
    );
    assert_eq!(branch.selected_target(), active);
    assert!(branch.confirm_forwarded(105));
    if history == History::QueuedTail {
        return;
    }

    let top = temporal.next(false).unwrap();
    let top = sender.observe(106, &top, None).unwrap();
    assert!(project(&top, &receiver, branch.requested_targets()));
    let middle = temporal.next(false).unwrap();
    let sent = sender.observe(107, &middle, None).unwrap();
    assert!(!project(&sent, &receiver, branch.requested_targets()));
    let received = receiver.observe(107, &middle, Some(omit_one)).unwrap();
    assert_eq!(received.1, FrameStatus::Resolved(6));
    assert_eq!(
        branch.offer(107, received.1, Some(&received.0), |stage| {
            assert_eq!(stage, Enqueue::Continue);
            egress.emit(
                packet(1, 205, mode, false, Some(&received)),
                Some(MIDDLE_CONTINUE),
            )
        }),
        Decision::Admitted,
    );
}

#[test]
fn intentional_omissions_allow_a_switch_with_forwarded_ancestry() {
    run(History::Forwarded);
}

#[test]
fn queued_tail_is_not_forwarded_ancestry() {
    run(History::QueuedTail);
}

#[test]
fn real_loss_suspends_filtering_but_whole_output_can_omit_dd() {
    run(History::Loss);
}

#[test]
fn independent_wire_oracle_distinguishes_a_valid_alternate_dependency() {
    let mut reader = DependencyDescriptorReader::new();
    let root = reader.read(BASE_START).unwrap();
    reader.read(BASE_END).unwrap();
    let switch = reader.read(MIDDLE_SWITCH).unwrap();
    assert_eq!(switch.active_decode_targets, Some(0b010));
    assert_eq!(switch.frame_dependencies.frame_diffs.as_slice(), &[2]);
    assert_eq!(switch.frame_dependencies.chain_diffs.as_slice(), &[2]);
    let base = reader.read(BASE_CONTINUE).unwrap();
    assert_eq!(base.active_decode_targets, None);
    assert_eq!(base.frame_dependencies.frame_diffs.as_slice(), &[4]);
    assert_eq!(base.frame_dependencies.chain_diffs.as_slice(), &[4]);
    let mut middle = reader.read(MIDDLE_CONTINUE).unwrap();
    assert_eq!(reader.active_decode_targets(), 0b010);
    assert_eq!(middle.active_decode_targets, None);
    assert_eq!(
        middle.frame_dependencies.dtis.as_slice(),
        &[Dti::NotPresent, Dti::Switch, Dti::Switch]
    );
    assert_eq!(middle.frame_dependencies.frame_diffs.as_slice(), &[2]);
    assert_eq!(middle.frame_dependencies.chain_diffs.as_slice(), &[2]);

    // A legal descriptor for the same slot can reference the already-forwarded
    // root instead of the preceding base frame, while keeping its protecting chain.
    middle.fields.set_custom_fdiffs(true);
    middle.frame_dependencies.frame_diffs = [6].into_iter().collect();
    let mut writer = DependencyDescriptorWriter::new();
    let mut buf = [0; MAX_DD_LEN];
    writer.write(&root, &mut buf).unwrap();
    let len = writer.write(&middle, &mut buf).unwrap();
    let alternative = &buf[..len];
    assert_eq!(reader.parse(alternative).unwrap(), middle);
    assert_ne!(
        alternative, MIDDLE_CONTINUE,
        "exact output oracle must reject the alternative"
    );
}
