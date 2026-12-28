#![allow(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::unwrap_used,
    reason = "bounded history generator and independent test oracle"
)]

use pulsebeam_core::dd::evidence::{
    Decision, DecodeTarget, Enqueue, FilteredBranch, FrameStatus, Frames, Qualified, SourceContext,
};
use pulsebeam_core::dd::model;
#[path = "../src/dd/test_utils.rs"]
pub mod test_utils;
use pulsebeam_core::dd::{
    DdFields, DecodeTargetIndication as Dti, DependencyDescriptorWriter, MAX_DD_LEN,
};
use test_utils::{keyframe, structure_l3t1_with_resolutions};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Fate {
    Gap,
    Refused,
    Queued,
    Forwarded,
}

impl Fate {
    const ALL: [Self; 4] = [Self::Gap, Self::Refused, Self::Queued, Self::Forwarded];

    fn admitted(self) -> bool {
        matches!(self, Self::Queued | Self::Forwarded)
    }
}

#[derive(Clone, Copy, Debug)]
enum TargetEvidence {
    Included,
    NotPresent,
    Inactive,
}

// The oracle works in absolute frame identities and exact packet positions.
// Only the adapter converts these edges to the relative DD wire representation.
struct Frame {
    positions: &'static [u64],
    parents: &'static [usize],
    protecting_parent: Option<usize>,
}

const ROOT: usize = 0;
const SWITCH: usize = 5;
const GRAPH: [Frame; 6] = [
    Frame {
        positions: &[100, 101, 102],
        parents: &[],
        protecting_parent: None,
    },
    Frame {
        positions: &[103],
        parents: &[ROOT],
        protecting_parent: None,
    },
    Frame {
        positions: &[104],
        parents: &[],
        protecting_parent: Some(ROOT),
    },
    Frame {
        positions: &[105],
        parents: &[ROOT],
        protecting_parent: None,
    },
    Frame {
        positions: &[106],
        parents: &[ROOT],
        protecting_parent: None,
    },
    Frame {
        positions: &[107],
        parents: &[1, 2],
        protecting_parent: Some(3),
    },
];

fn parents_proven(frame: usize, history: &[u64], unavailable: Option<usize>) -> bool {
    let frame = &GRAPH[frame];
    frame
        .parents
        .iter()
        .copied()
        .chain(frame.protecting_parent)
        .all(|parent| {
            Some(parent) != unavailable
                && GRAPH[parent]
                    .positions
                    .iter()
                    .all(|position| history.contains(position))
                && parents_proven(parent, history, unavailable)
        })
}

struct History {
    from: u8,
    to: u8,
    base: u16,
    packets: [Fate; 7],
    unavailable: Option<(usize, TargetEvidence)>,
    request: bool,
}

impl History {
    fn evidence(&self, index: usize, start: bool, end: bool) -> Qualified {
        let frame = &GRAPH[index];
        let structure = structure_l3t1_with_resolutions();
        let mut descriptor = keyframe(&structure);
        descriptor.attached_structure = None;
        descriptor.start_of_frame = start;
        descriptor.end_of_frame = end;
        descriptor.frame_number = self.base.wrapping_add(u16::try_from(index).unwrap());
        descriptor.fields = DdFields::empty();
        descriptor.fields.set_custom_dtis(true);
        descriptor.fields.set_custom_fdiffs(true);
        descriptor.fields.set_custom_chains(true);
        let deps = &mut descriptor.frame_dependencies;
        deps.dtis.fill(Dti::NotPresent);
        deps.dtis[usize::from(self.from)] = Dti::Required;
        deps.dtis[usize::from(self.to)] = if index == SWITCH {
            Dti::Switch
        } else {
            Dti::Required
        };
        deps.frame_diffs = frame
            .parents
            .iter()
            .map(|parent| u16::try_from(index - parent).unwrap())
            .collect();
        let protecting_diff = frame
            .protecting_parent
            .map_or(0, |parent| u8::try_from(index - parent).unwrap());
        // Use different chains for the two sparse labels. Neither the target
        // number nor the frame's S/T coordinates specify the protecting chain.
        let target_chains = [2, 1, 0].into_iter().collect();
        deps.chain_diffs = [0, 99, 0].into_iter().collect();
        deps.chain_diffs[2 - usize::from(self.to)] = protecting_diff;
        deps.chain_diffs[2 - usize::from(self.from)] =
            if index == SWITCH { 99 } else { protecting_diff };
        let mut active_targets = 0b101;
        if let Some((blocked, reason)) = self.unavailable
            && blocked == index
        {
            match reason {
                TargetEvidence::NotPresent => deps.dtis[usize::from(self.to)] = Dti::NotPresent,
                TargetEvidence::Inactive => active_targets &= !(1 << self.to),
                TargetEvidence::Included => (),
            }
        }
        Qualified {
            descriptor,
            active_targets: Some(active_targets),
            structure_sequence: 100,
            structure_origin: 100,
            target_chains,
        }
    }

    fn check(&self, same_origin: bool) -> (bool, bool) {
        let from = DecodeTarget::new(self.from).unwrap();
        let to = DecodeTarget::new(self.to).unwrap();
        let mut frames = Frames::default();
        let mut branch = FilteredBranch::new(from, true);
        let mut admitted = Vec::new();
        let mut forwarded = Vec::new();
        for (index, frame) in GRAPH[..SWITCH].iter().enumerate() {
            for (fragment, &position) in frame.positions.iter().enumerate() {
                let fate = self.packets[usize::try_from(position - 100).unwrap()];
                // These histories are inputs. Never populate either from a
                // decision or from whether the production callback ran.
                if fate.admitted() {
                    admitted.push(position);
                }
                if fate == Fate::Forwarded {
                    forwarded.push(position);
                }
                if fate == Fate::Gap {
                    assert!(!branch.confirm_forwarded(position));
                    continue;
                }
                let start = fragment == 0;
                let dd = self.evidence(index, start, fragment + 1 == frame.positions.len());
                let status = frames.observe(position, &dd);
                assert_eq!(
                    status,
                    FrameStatus::Resolved(u64::from(self.base) + u64::try_from(index).unwrap())
                );
                let root_entry = index == ROOT && start;
                let mut offered = false;
                let got = branch.offer(position, status, Some(&dd), |kind| {
                    offered = true;
                    assert_eq!(
                        kind,
                        if root_entry {
                            Enqueue::Enter
                        } else {
                            Enqueue::Continue
                        }
                    );
                    fate.admitted()
                });
                assert!(offered);
                assert_eq!(
                    got,
                    match fate {
                        Fate::Refused => Decision::Refused,
                        _ if root_entry => Decision::Entered,
                        _ => Decision::Admitted,
                    }
                );
                if fate == Fate::Forwarded || fate == Fate::Refused {
                    assert_eq!(branch.confirm_forwarded(position), fate == Fate::Forwarded);
                }
            }
        }
        if self.request {
            branch.select(to);
        }
        let unavailable = self.unavailable.and_then(|(index, reason)| {
            (!matches!(reason, TargetEvidence::Included)).then_some(index)
        });
        let admitted_ancestry = parents_proven(SWITCH, &admitted, unavailable);
        let forwarded_ancestry = parents_proven(SWITCH, &forwarded, unavailable);
        let enter = self.request && same_origin && forwarded_ancestry;
        let expected = if enter {
            Enqueue::Enter
        } else {
            Enqueue::Continue
        };
        let mut dd = self.evidence(SWITCH, true, true);
        let position = GRAPH[SWITCH].positions[0];
        if !same_origin {
            dd.structure_sequence = position;
            dd.structure_origin = position;
        }
        let status = frames.observe(position, &dd);
        assert_eq!(
            branch.offer(position, status, Some(&dd), |got| {
                assert_eq!(
                    got, expected,
                    "history {:?}, blocked {:?}",
                    self.packets, self.unavailable
                );
                false
            }),
            Decision::Refused
        );
        assert_eq!(branch.selected_target(), from);
        assert!(!branch.confirm_forwarded(position));
        assert_eq!(
            branch.offer(position, status, Some(&dd), |got| {
                assert_eq!(got, expected);
                true
            }),
            if enter {
                Decision::Entered
            } else {
                Decision::Admitted
            }
        );
        assert_eq!(branch.selected_target(), if enter { to } else { from });
        // Position 106 was queued but not sent. A successful replacement
        // discards it; a continuation leaves the original admission intact.
        assert_eq!(branch.confirm_forwarded(106), !enter);
        (admitted_ancestry, forwarded_ancestry)
    }
}

#[test]
fn exhaustive_admission_and_forward_histories() {
    // Reuse the sparse-label switch witness (0 -> 2 and 2 -> 0), now with a
    // diamond of absolute dependencies and exhaustive independent packet fates.
    let mut counts = [0; 3];
    for (from, to) in [(0, 2), (2, 0)] {
        for base in [42, u16::MAX - 1] {
            for word in 0..4_usize.pow(5) {
                let mut packets = [Fate::Forwarded; 7];
                for (offset, fate) in packets[1..=5].iter_mut().enumerate() {
                    *fate = Fate::ALL[(word >> (2 * offset)) & 3];
                }
                packets[6] = Fate::Queued;
                let outcome = History {
                    from,
                    to,
                    base,
                    packets,
                    unavailable: None,
                    request: true,
                }
                .check(true);
                match outcome {
                    (true, true) => counts[0] += 1,
                    (true, false) => counts[1] += 1,
                    (false, false) => counts[2] += 1,
                    (false, true) => assert_eq!(outcome, (false, false)),
                }
            }
        }
    }
    assert_eq!(counts, [4, 124, 3968]);
}

#[test]
fn complete_frames_without_target_evidence_do_not_count() {
    for (from, to) in [(0, 2), (2, 0)] {
        let mut history = History {
            from,
            to,
            base: u16::MAX - 1,
            packets: [Fate::Forwarded; 7],
            unavailable: None,
            request: true,
        };
        history.packets[6] = Fate::Queued;
        for frame in 0..4 {
            for reason in [
                TargetEvidence::Included,
                TargetEvidence::NotPresent,
                TargetEvidence::Inactive,
            ] {
                history.unavailable = Some((frame, reason));
                let included = matches!(reason, TargetEvidence::Included);
                assert_eq!(history.check(true), (included, included));
            }
        }
        // No allocation-derived request (e.g. no usable VLA) does not
        // invent a target or upgrade it just because another label is Switch.
        history.unavailable = None;
        assert_eq!(history.check(false), (true, true));
        history.request = false;
        assert_eq!(history.check(true), (true, true));
    }
}

#[test]
fn lost_dd_fences_history_and_source_replacement_starts_empty() {
    let from = DecodeTarget::new(0).unwrap();
    let to = DecodeTarget::new(2).unwrap();
    let history = History {
        from: 0,
        to: 2,
        base: u16::MAX,
        packets: [Fate::Forwarded; 7],
        unavailable: None,
        request: true,
    };
    let structure = structure_l3t1_with_resolutions();
    let mut root = history.evidence(ROOT, true, true).descriptor;
    root.attached_structure = Some(Box::new(structure));
    let delta = history.evidence(1, true, true).descriptor;
    let mut writer = DependencyDescriptorWriter::new();
    let mut root_bytes = [0; MAX_DD_LEN];
    let root_len = writer.write(&root, &mut root_bytes).unwrap();
    let mut delta_bytes = [0; MAX_DD_LEN];
    let delta_len = writer.write(&delta, &mut delta_bytes).unwrap();
    let mut branch = FilteredBranch::new(from, true);
    let mut source = SourceContext::default();
    let mut frames = Frames::default();
    let root_bytes = Some(&root_bytes[..root_len]);
    let delta_bytes = Some(&delta_bytes[..delta_len]);
    let mut offer = |position, raw, branch: &mut FilteredBranch| {
        let dd = source.observe(position, raw).unwrap();
        let status = dd
            .as_ref()
            .map_or(FrameStatus::Unresolved, |dd| frames.observe(position, dd));
        let mut queued = false;
        let decision = branch.offer(position, status, dd.as_ref(), |_| {
            queued = true;
            true
        });
        assert_eq!(
            queued,
            matches!(decision, Decision::Entered | Decision::Admitted)
        );
        decision
    };
    assert_eq!(offer(100, root_bytes, &mut branch), Decision::Entered);
    assert!(branch.confirm_forwarded(100));
    assert_eq!(offer(101, delta_bytes, &mut branch), Decision::Admitted);
    branch.select(to);
    // An explicit request cannot qualify missing DD, and a subsequent bare
    // template reference cannot repair the lost source context.
    assert_eq!(offer(102, None, &mut branch), Decision::Suspended);
    assert_eq!(
        offer(103, delta_bytes, &mut branch),
        Decision::AwaitingEntry
    );
    assert_eq!(offer(101, delta_bytes, &mut branch), Decision::Fenced);
    assert!(!branch.confirm_forwarded(100));
    assert!(!branch.confirm_forwarded(101));
    assert_eq!(branch.selected_target(), from);

    // A new incarnation can reuse both source positions and raw DD numbers.
    let mut replacement = FilteredBranch::new(to, true);
    let mut source = SourceContext::default();
    let mut frames = Frames::default();
    assert!(source.observe(99, delta_bytes).unwrap().is_none());
    assert!(!replacement.confirm_forwarded(100));
    let dd = source.observe(100, root_bytes).unwrap().unwrap();
    let status = frames.observe(100, &dd);
    assert_eq!(status, FrameStatus::Resolved(u64::from(u16::MAX)));
    assert_eq!(
        replacement.offer(100, status, Some(&dd), |_| true),
        Decision::Entered
    );
    assert_eq!(replacement.selected_target(), to);
}
