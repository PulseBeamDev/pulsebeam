use super::{Scenario, ScenarioFamily, runner::Outcome};
use crate::tests::workload::FailureKey;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const VERSION: u32 = 2;
const MAX_REDUCTIONS: usize = 8;
const FILE: &str = "property-incident.scenario.json";
const INPUT: &str = "PULSEBEAM_SIM_PROPERTY_INCIDENT";

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Incident {
    version: u32,
    family: String,
    seed: u64,
    original: Scenario,
    reduced: Scenario,
    attempts: usize,
    pub key: FailureKey,
}

pub(super) fn supplied() -> Option<(Incident, String)> {
    std::env::var_os(INPUT).map(|path| {
        let bytes = std::fs::read(path).expect("read requested concrete property incident");
        let incident = serde_json::from_slice(&bytes).expect("unsupported concrete property incident; RNG-state bundles require their original runtime");
        (incident, pulsebeam_testdata::corpus_sha256(bytes))
    })
}

impl Incident {
    pub(super) fn replay(
        &self,
        family: &str,
        seed: u64,
        workload: ScenarioFamily,
        evaluate: impl Fn(&Scenario) -> Outcome,
    ) -> String {
        assert_eq!(
            self.version, VERSION,
            "unsupported property incident version"
        );
        assert_eq!(
            self.family, family,
            "property incident belongs to another case"
        );
        assert_eq!(
            self.seed, seed,
            "property incident requires its recorded simulation seed"
        );
        assert_eq!(
            self.original.subnet, self.reduced.subnet,
            "reduction changed the network"
        );
        assert!(self.attempts <= MAX_REDUCTIONS);
        assert!(
            !self.key.first_diagnostic.is_empty(),
            "property incident has no first diagnostic"
        );
        let verify = |lane, input| {
            assert!(
                workload.admits(input),
                "{lane}: invalid retained scenario for {family}"
            );
            let Outcome::Failed(key, detail) = evaluate(input) else {
                panic!("{lane}: retained scenario did not reproduce a failure");
            };
            assert_eq!(
                key, self.key,
                "{lane}: scenario reproduced a different failure"
            );
            detail
        };
        verify("original", &self.original);
        verify("reduced", &self.reduced)
    }

    fn write(&self, root: &Path) {
        let staging = root.join("property-incident.tmp");
        std::fs::write(
            &staging,
            serde_json::to_vec_pretty(self).expect("serialize property incident"),
        )
        .expect("write property incident");
        std::fs::rename(staging, root.join(FILE)).expect("publish property incident");
    }
}

pub(super) fn retain(
    family: &str,
    seed: u64,
    workload: ScenarioFamily,
    original: &Scenario,
    key: FailureKey,
    evaluate: &impl Fn(&Scenario) -> Outcome,
) -> PathBuf {
    let root = std::env::var_os("TEST_UNDECLARED_OUTPUTS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("pulsebeam-property-{}", std::process::id()))
        });
    std::fs::create_dir_all(&root).expect("writable property incident directory");
    let mut incident = Incident {
        version: VERSION,
        family: family.to_owned(),
        seed,
        original: original.clone(),
        reduced: original.clone(),
        attempts: 0,
        key,
    };
    incident.write(&root);
    let mut seen = vec![original.clone()];
    while incident.attempts < MAX_REDUCTIONS {
        let Some(next) = workload
            .simpler(&incident.reduced)
            .find(|input| !seen.contains(input))
        else {
            break;
        };
        seen.push(next.clone());
        incident.attempts += 1;
        if let Outcome::Failed(other, _) = evaluate(&next)
            && other == incident.key
        {
            incident.reduced = next;
        }
    }
    incident.write(&root);
    root.join(FILE)
}

#[test]
fn committed_and_minimized_failures_replay_in_fresh_processes() {
    const PROBE: &str = "tests::properties::persistence::regression_probe";
    let root = std::env::var_os("TEST_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("pulsebeam-property-proof-{}", std::process::id()));
    let retained = root.join("recorded").join(FILE);
    let run = |mode: &str| {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                PROBE,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("PULSEBEAM_REGRESSION_PROBE", mode)
            .env_remove(INPUT)
            .env("TEST_UNDECLARED_OUTPUTS_DIR", root.join(mode))
            .env("RUST_LOG", "off");
        if mode == "replay" {
            command.env(INPUT, &retained);
        }
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "{mode}: {}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        let stdout = String::from_utf8(result.stdout).unwrap();
        assert!(
            stdout.contains(&format!("[property-incident-probe] {mode}")),
            "the subprocess did not reach the requested probe"
        );
    };
    run("recorded");
    let saved: Incident = serde_json::from_slice(&std::fs::read(&retained).unwrap()).unwrap();
    assert_ne!(
        saved.original, saved.reduced,
        "no same-failure simplification was reached"
    );
    assert!(
        saved.attempts >= 2,
        "the different-failure control was not exercised"
    );
    run("replay");
    let mut invalid = saved;
    let workload = super::scenarios(
        super::DemandProfile::Any,
        super::Budget::Ample,
        super::ANY_FAULT,
    );
    let rejects = |input: &Incident| {
        let evaluated = std::cell::Cell::new(false);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            input.replay(&input.family, input.seed, workload, |_| {
                evaluated.set(true);
                Outcome::Accepted
            })
        }));
        assert!(result.is_err() && !evaluated.get());
    };
    invalid.version = VERSION - 1;
    rejects(&invalid);
    invalid.version = VERSION;
    invalid.reduced.subnet = 1;
    rejects(&invalid);
}

#[test]
#[ignore = "subprocess fixture for concrete scenario persistence"]
fn regression_probe() {
    use super::{
        ANY_FAULT, Budget, Demand, DemandProfile, Fault, Path as Link, Placement, scenarios,
    };
    use crate::tests::common::sim_seed;
    let mode = std::env::var("PULSEBEAM_REGRESSION_PROBE").expect("select the persistence probe");
    let thread = std::thread::current();
    let family = thread.name().unwrap();
    let seed = sim_seed();
    let workload = scenarios(DemandProfile::Any, Budget::Ample, ANY_FAULT);
    let original = Scenario {
        subnet: 198,
        demand: Demand {
            temporal: false,
            screenshare: false,
            target_height: 180,
            contended: true,
        },
        path: Link::Wifi,
        placement: Placement::MultiWorker,
        fault: Fault::PeerCrash,
        capacity_bps: 1_250_000,
    };
    let key = FailureKey {
        phase: "measure".to_owned(),
        reached: ["publisher visible".to_owned()].into(),
        first_diagnostic: "expected source did not decode".to_owned(),
    };
    let evaluate = |scenario: &Scenario| {
        assert_eq!(scenario.subnet, original.subnet);
        let mut outcome = key.clone();
        // Simpler fault proposals fail differently; path/placement can simplify.
        if scenario.fault != original.fault {
            outcome.reached.clear();
        }
        Outcome::Failed(outcome, "deliberate persistence probe".to_owned())
    };
    match mode.as_str() {
        "recorded" => {
            retain(family, seed, workload, &original, key.clone(), &evaluate);
        }
        "replay" => {
            let (incident, _) = supplied().unwrap();
            assert_eq!(incident.original, original);
            assert_eq!(incident.reduced.fault, original.fault);
            assert_eq!(
                incident.replay(family, seed, workload, evaluate),
                "deliberate persistence probe"
            );
        }
        _ => panic!("unknown property incident probe: {mode}"),
    }
    println!("[property-incident-probe] {mode}");
}
