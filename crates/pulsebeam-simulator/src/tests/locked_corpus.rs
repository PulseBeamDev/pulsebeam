use super::common::sim_seed;
use super::histories::History;
use super::properties::Scenario;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

const INPUT: &str = include_str!("locked-corpus.json");
const SIM_SEED: u64 = 0xdead_beef;
const RETAINED_COUNT: usize = 8;
const FORCED_COUNT: usize = 4;
// SHA-256 of the retained origin IDs in history order, one newline-terminated ID per row.
const RETAINED_ORIGINS: &str = "a41b4d867744cc308baa7740f6fb8eed0a088e33ba467c0ae44acf0fb2be87d9";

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
    if corpus.version != 2 || corpus.sim_seed != SIM_SEED || corpus.legacy_proptest != "1.11.0" {
        return Err("unsupported locked input envelope".into());
    }
    let programs = &corpus.required_histories;
    if programs.len() != FORCED_COUNT.saturating_add(RETAINED_COUNT) {
        return Err("missing forced or retained history association".into());
    }
    let states: Vec<_> = programs
        .iter()
        .skip(FORCED_COUNT)
        .filter_map(|program| program.cc.as_deref())
        .collect();
    let mut origins = states.join("\n");
    origins.push('\n');
    if states.len() != RETAINED_COUNT || sha256(origins) != RETAINED_ORIGINS {
        return Err("missing or reordered retained origin IDs".into());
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
    for (index, row) in programs.iter().enumerate() {
        let (lane, state) = if let Some(retained_index) = index.checked_sub(FORCED_COUNT) {
            (
                format!("retained-{retained_index}"),
                Some(states[retained_index]),
            )
        } else {
            (format!("forced-{index}"), None)
        };
        let (seed, _) = History::decode(&row.history)?;
        if row.lane != lane
            || row.cc.as_deref() != state
            || seed != SIM_SEED
            || sha256(row.history.as_bytes()) != row.sha256
            || row.applied == 0
            || row.reached.is_empty()
        {
            return Err(format!("{lane}: invalid history program or premise"));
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

pub(super) fn properties(family: &str) -> &'static [Property] {
    corpus()
        .property_families
        .get(family)
        .expect("locked property strategy family")
}

pub(super) fn histories() -> &'static [Program] {
    &corpus().required_histories
}

#[test]
fn corpus_requires_every_family_association_even_for_equal_values() {
    let _validated = corpus();
    let mut incomplete: Corpus = serde_json::from_str(INPUT).unwrap();
    incomplete.version = 1;
    assert_eq!(
        validate(&incomplete).unwrap_err(),
        "unsupported locked input envelope"
    );
    incomplete.version = 2;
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
