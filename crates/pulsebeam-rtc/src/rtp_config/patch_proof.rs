//! Bounded correspondence for the shipping typed registry's scoped transition.
use super::*;

const OLD: (u32, u32) = (100, 101);
const VICTIM: (u32, u32) = (200, 201);
const OTHER: (u32, u32) = (300, 301);
const RETIRED: (u32, u32) = (400, 401);
const FRESH: (u32, u32) = (500, 501);
const PAIRS: [(u32, u32); 4] = [OLD, OTHER, RETIRED, FRESH];

#[derive(Clone, Copy, Debug)]
struct Case {
    same_mid: bool,
    same_rid: bool,
    active: bool,
    remove_victim: bool,
    pt: (u8, u8),
    remap: bool,
    ids: (u32, u32),
}

impl Case {
    fn proposal(self) -> RtpBinding {
        let mut next = binding(if self.same_mid { "target" } else { "new" }, self.ids.0);
        next.encodings[0].repair = Some(self.ids.1);
        next.encodings[0].rid = Some(if self.same_rid { "h" } else { "f" }.into());
        next.encodings[0].active = self.active;
        next.codec.payload_type = self.pt.0;
        next.codec.repair_payload_type = Some(self.pt.1);
        // Reordering equivalent extensions is not a wire-identity change.
        next.extensions.reverse();
        if self.remap {
            next.extensions
                .iter_mut()
                .find(|ext| ext.uri == RID_EXTENSION)
                .unwrap()
                .id = 5;
        }
        next
    }

    fn accepts(self) -> bool {
        // Only surviving inbound owners pin APT and RID assignments.
        let replaces_namespace = self.same_mid && self.remove_victim;
        let compatible_namespace = replaces_namespace || (self.pt != (98, 97) && !self.remap);
        let retains_identity =
            self.ids == OLD && self.same_mid && self.same_rid && self.pt == (96, 97) && !self.remap;
        compatible_namespace && (self.ids == FRESH || retains_identity)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Violation {
    Decision,
    RejectedPatchPreservesState,
    CommittedProjection,
}

fn apply(state: &mut RtpConfigurationState, patch: RtpConfigurationPatch) -> bool {
    let Ok(update) = state.stage_patch(patch) else {
        return false;
    };
    state.commit(update);
    true
}

fn removal(primary: u32) -> RtpConfigurationPatch {
    RtpConfigurationPatch {
        remove_encodings: BTreeSet::from([primary]),
        ..Default::default()
    }
}

fn check(
    case: Case,
    transition: impl FnOnce(&mut RtpConfigurationState, RtpConfigurationPatch) -> bool,
) -> Result<(), Violation> {
    let mut target = binding("target", OLD.0);
    target.encodings[0].rid = Some("h".into());
    let victim = binding("victim", VICTIM.0);
    let other = binding("other", OTHER.0);
    let mut state = RtpConfigurationState::with_capabilities(capabilities()).unwrap();
    let setup = state
        .stage(RtpConfiguration {
            inbound: vec![
                target.clone(),
                victim.clone(),
                binding("retired", RETIRED.0),
            ],
            outbound: vec![other.clone()],
        })
        .unwrap();
    state.commit(setup);
    assert!(apply(&mut state, removal(RETIRED.0)));
    let mut expected = RtpConfiguration {
        inbound: vec![target, victim],
        outbound: vec![other],
    };
    assert_eq!(state.snapshot().as_ref(), Some(&expected));
    let mut issued = [OLD, VICTIM, RETIRED]
        .into_iter()
        .flat_map(|(primary, repair)| [(primary, false), (repair, false)])
        .chain([(OTHER.0, true), (OTHER.1, true)])
        .collect::<BTreeMap<_, _>>();
    assert_eq!(state.issued, issued);
    let before_usage = state.live_metadata_bytes;
    let proposal = case.proposal();
    let patch = RtpConfigurationPatch {
        inbound: vec![proposal.clone()],
        remove_encodings: if case.remove_victim {
            BTreeSet::from([VICTIM.0])
        } else {
            BTreeSet::new()
        },
        ..Default::default()
    };
    let accepted = transition(&mut state, patch);
    if accepted != case.accepts() {
        return Err(Violation::Decision);
    }
    if accepted {
        if case.remove_victim {
            expected.inbound.pop();
        }
        if case.same_mid {
            expected.inbound[0] = proposal;
        } else {
            expected.inbound.push(proposal);
        }
        if case.ids == FRESH {
            issued.extend([(FRESH.0, false), (FRESH.1, false)]);
        }
    }
    let receive_primaries = expected
        .inbound
        .iter()
        .map(|binding| binding.encodings[0].primary)
        .collect::<BTreeSet<_>>();
    let indexed = PAIRS.into_iter().chain([VICTIM]).all(|(primary, repair)| {
        state.is_typed_inbound_primary(primary) == receive_primaries.contains(&primary)
            && !state.is_typed_inbound_primary(repair)
    });
    let projection = state.snapshot().as_ref() == Some(&expected)
        && state.issued == issued
        && indexed
        && state.inbound_reserved == receive_primaries.len().checked_mul(2).unwrap();
    if !accepted && (!projection || state.live_metadata_bytes != before_usage) {
        return Err(Violation::RejectedPatchPreservesState);
    }
    if !projection {
        return Err(Violation::CommittedProjection);
    }
    Ok(())
}

#[test]
fn bounded_scoped_transition_matches_ownership_relation() {
    let mut checked = 0;
    let mut admitted = 0;
    for flags in 0..32 {
        for pt in [(96, 97), (98, 99), (98, 97)] {
            for (primary, _) in PAIRS {
                for (_, repair) in PAIRS {
                    let case = Case {
                        same_mid: flags & 1 != 0,
                        same_rid: flags & 2 != 0,
                        active: flags & 4 != 0,
                        remove_victim: flags & 8 != 0,
                        remap: flags & 16 != 0,
                        pt,
                        ids: (primary, repair),
                    };
                    assert_eq!(check(case, apply), Ok(()), "{case:?}");
                    checked += 1;
                    admitted += usize::from(case.accepts());
                }
            }
        }
    }
    assert_eq!((checked, admitted), (1_536, 52));
}

#[test]
fn early_retirement_control_breaks_rejected_patch_projection() {
    let case = Case {
        same_mid: true,
        same_rid: true,
        active: true,
        remove_victim: true,
        pt: (96, 97),
        remap: false,
        ids: (FRESH.0, OTHER.1),
    };
    let early_retirement = |state: &mut RtpConfigurationState, mut patch: RtpConfigurationPatch| {
        assert!(apply(
            state,
            RtpConfigurationPatch {
                remove_encodings: std::mem::take(&mut patch.remove_encodings),
                ..Default::default()
            }
        ));
        apply(state, patch)
    };
    assert_eq!(
        check(case, early_retirement),
        Err(Violation::RejectedPatchPreservesState)
    );
}
