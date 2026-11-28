use super::common::sim_seed;
use super::histories::History;
use super::properties::Scenario;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

const INPUT: &str = include_str!("locked-corpus.json");
const SIM_SEED: u64 = 0xdead_beef;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Corpus {
    version: u32,
    sim_seed: u64,
    legacy_proptest: String,
    property_families: BTreeMap<String, Vec<Property>>,
    required_histories: Vec<Program>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Property {
    pub namespace: String,
    pub scenario: Scenario,
    pub premise: Premise,
    cc: String,
    sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Premise {
    pub accepted: bool,
    pub reason: Option<String>,
    pub cotenant_reached: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Program {
    pub lane: String,
    pub cc: Option<String>,
    pub history: String,
    pub applied: usize,
    pub reached: BTreeSet<String>,
    sha256: String,
}

fn sha256(input: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(input.as_ref()))
}

fn validate(corpus: &Corpus) -> Result<(), String> {
    if corpus.version != 1 || corpus.sim_seed != SIM_SEED || corpus.legacy_proptest != "1.11.0" {
        return Err("unsupported locked input envelope".into());
    }
    let states: Vec<_> = include_str!("properties.regressions")
        .lines()
        .filter_map(|line| line.strip_prefix("cc ")?.split_whitespace().next())
        .collect();
    if states.len() != 8 || states.iter().collect::<BTreeSet<_>>().len() != states.len() {
        return Err("expected eight distinct legacy CC states".into());
    }
    if corpus.property_families.len() != 6 {
        return Err("expected six property strategy families".into());
    }
    for (family, records) in &corpus.property_families {
        // Proptest 1.11 visits persisted states in reverse file order, unlike required histories.
        if !records
            .iter()
            .map(|row| row.cc.as_str())
            .eq(states.iter().rev().copied())
        {
            return Err(format!("{family}: missing or reordered CC association"));
        }
        for row in records {
            let mut value = serde_json::to_value(&row.scenario).map_err(|err| err.to_string())?;
            value.sort_all_objects();
            let bytes = serde_json::to_vec(&value).map_err(|err| err.to_string())?;
            if sha256(bytes) != row.sha256 || row.premise.accepted == row.premise.reason.is_some() {
                return Err(format!(
                    "{family}: invalid typed payload or premise for {}",
                    row.cc
                ));
            }
        }
    }
    let programs = &corpus.required_histories;
    if programs.len() != 4 + states.len() {
        return Err("missing forced or retained history association".into());
    }
    for (index, row) in programs.iter().enumerate() {
        let (lane, state) = if index < 4 {
            (format!("forced-{index}"), None)
        } else {
            (format!("retained-{}", index - 4), Some(states[index - 4]))
        };
        let (seed, _) = History::decode(&row.history)?;
        if row.lane != lane
            || row.cc.as_deref() != state
            || seed != SIM_SEED
            || sha256(row.history.as_bytes()) != row.sha256
            || row.applied == 0
            || row.reached.is_empty()
        {
            return Err(format!("{lane}: invalid v3 program or premise"));
        }
    }
    Ok(())
}

fn corpus() -> &'static Corpus {
    static PARSED: OnceLock<Corpus> = OnceLock::new();
    PARSED.get_or_init(|| {
        let corpus = serde_json::from_str(INPUT).expect("typed locked input corpus");
        validate(&corpus).expect("complete locked input corpus");
        corpus
    })
}

pub(super) fn authored_seed() -> bool {
    sim_seed() == SIM_SEED
}

pub(super) fn properties(family: &str) -> Option<&'static [Property]> {
    std::env::var_os("PULSEBEAM_SIM_REGRESSIONS")
        .is_none()
        .then(|| {
            corpus()
                .property_families
                .get(family)
                .expect("locked property strategy family")
                .as_slice()
        })
}

pub(super) fn histories() -> &'static [Program] {
    &corpus().required_histories
}

#[test]
fn corpus_requires_every_family_association_even_for_equal_values() {
    let _validated = corpus();
    let mut incomplete: Corpus = serde_json::from_str(INPUT).unwrap();
    let (family, rows) = incomplete
        .property_families
        .iter_mut()
        .find(|(_, rows)| {
            rows.iter()
                .map(|row| &row.sha256)
                .collect::<BTreeSet<_>>()
                .len()
                < rows.len()
        })
        .expect("fixture includes equal values from distinct states");
    let family = family.clone();
    let repeated = rows
        .iter()
        .enumerate()
        .find_map(|(index, row)| {
            rows[..index]
                .iter()
                .any(|other| other.sha256 == row.sha256)
                .then_some(index)
        })
        .unwrap();
    rows.remove(repeated);
    assert_eq!(
        validate(&incomplete),
        Err(format!("{family}: missing or reordered CC association"))
    );
}
