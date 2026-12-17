use super::{Scenario, ScenarioFamily, persistence};
use crate::tests::{
    common::sim_seed,
    locked_corpus,
    workload::{FailureKey, confirm_concrete_replay, first_diagnostic, panic_message, seed_rng},
};
use std::{cell::Cell, collections::BTreeSet};

#[derive(Default)]
pub(super) struct Reached(pub BTreeSet<String>);

#[derive(Debug)]
pub(super) enum CaseError {
    Reject(&'static str),
    Assert(&'static str, String),
}

type CaseResult = Result<(), CaseError>;

pub(super) enum Outcome {
    Accepted,
    Rejected(&'static str),
    Failed(FailureKey, String),
}

fn assess(
    scenario: Scenario,
    phase: &str,
    test: &impl Fn(Scenario, &mut Reached) -> CaseResult,
) -> Outcome {
    let mut reached = Reached::default();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        test(scenario, &mut reached)
    }));
    let (first_diagnostic, detail) = match result {
        Ok(Ok(())) => return Outcome::Accepted,
        Ok(Err(CaseError::Reject(reason))) => return Outcome::Rejected(reason),
        Ok(Err(CaseError::Assert(diagnostic, detail))) => (diagnostic.to_owned(), detail),
        Err(error) => {
            let detail = panic_message(error.as_ref());
            (first_diagnostic(&detail).to_owned(), detail)
        }
    };
    Outcome::Failed(
        FailureKey {
            phase: phase.to_owned(),
            reached: reached.0,
            first_diagnostic,
        },
        detail,
    )
}

pub(super) fn check(
    cases: u32,
    namespace: &str,
    conditional_hits: Option<&Cell<u32>>,
    workload: ScenarioFamily,
    test: impl Fn(Scenario, &mut Reached) -> CaseResult,
) {
    let thread = std::thread::current();
    let family = thread.name().expect("named property child");
    let seed = sim_seed();
    let evaluate = |scenario: &Scenario| assess(scenario.clone(), namespace, &test);
    if let Some((incident, digest)) = persistence::supplied() {
        let detail = incident.replay(family, seed, workload, evaluate);
        confirm_concrete_replay("property", &digest);
        panic!("{}\n{detail}", incident.key.first_diagnostic);
    }

    let mut accepted = 0;
    let mut rejected = 0;
    let mut execute = |input: &Scenario| match evaluate(input) {
        Outcome::Accepted => {
            accepted += 1;
            None
        }
        Outcome::Rejected(reason) => {
            rejected += 1;
            Some(reason)
        }
        Outcome::Failed(key, detail) => {
            let artifact =
                persistence::retain(family, seed, workload, input, key.clone(), &evaluate);
            panic!(
                "{}\n{detail}\n[simulation-scenario] incident={}",
                key.first_diagnostic,
                artifact.display()
            );
        }
    };

    let rows = locked_corpus::properties(family);
    for entry in rows {
        assert_eq!(entry.namespace, namespace);
        assert!(
            workload.admits(&entry.scenario),
            "{family}: frozen scenario no longer fits its family"
        );
        let hits_before = conditional_hits.map(Cell::get);
        let reason = execute(&entry.scenario);
        if locked_corpus::authored_seed() {
            let reached = conditional_hits
                .zip(hits_before)
                .map(|(hits, before)| hits.get() > before);
            assert_eq!(
                reason.is_none(),
                entry.premise.accepted,
                "{family}: locked premise"
            );
            assert_eq!(
                reason,
                entry.premise.reason.as_deref(),
                "{family}: rejection reason"
            );
            assert_eq!(
                reached, entry.premise.cotenant_reached,
                "{family}: conditional premise"
            );
        }
    }
    println!(
        "[simulation-premise] claim=locked-property-corpus family={family} seed={seed} reached={}",
        rows.len()
    );

    let mut rng = seed_rng(seed);
    let mut novel = 0;
    let mut novel_rejected = 0;
    while novel < cases {
        let scenario = workload.generate(namespace, &mut rng);
        assert!(
            workload.admits(&scenario),
            "{family}: invalid generated scenario"
        );
        if let Some(reason) = execute(&scenario) {
            novel_rejected += 1;
            assert!(
                novel_rejected <= cases.saturating_mul(16),
                "{family}: qualifying-case budget exhausted after {novel} cases: {reason}"
            );
        } else {
            novel += 1;
        }
    }
    assert!(novel > 0, "{family}: no eligible generated observations");
    println!(
        "[simulation-generated] seed={seed} budget={cases} accepted={accepted} rejected={rejected} failed=0"
    );
}
