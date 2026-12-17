use bolero_generator::driver::{Driver, Options, Rng};
use rand_chacha::{ChaCha20Rng, rand_core::SeedableRng};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::ops::Bound::{Excluded, Included};

pub(super) fn confirm_concrete_replay(kind: &str, digest: &str) {
    if let Some(root) = std::env::var_os("TEST_UNDECLARED_OUTPUTS_DIR") {
        let receipt = std::path::Path::new(&root).join("concrete-replay.receipt");
        std::fs::write(receipt, format!("{kind} {} {digest}\n", std::process::id()))
            .expect("publish concrete replay receipt");
    }
}

pub(super) fn seed_rng(seed: u64) -> ChaCha20Rng {
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&seed.to_le_bytes());
    ChaCha20Rng::from_seed(bytes)
}

pub(super) fn choose_index(driver: &mut impl Driver, len: usize) -> Option<usize> {
    driver.gen_usize(Included(&0), Excluded(&len))
}

pub(super) fn draw<T: Copy>(driver: &mut impl Driver, values: &[T]) -> T {
    let index = choose_index(driver, values.len()).expect("nonempty workload choice");
    values[index]
}

pub(super) fn driver(rng: &mut ChaCha20Rng) -> impl Driver + '_ {
    Rng::new(rng, &Options::default())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FailureKey {
    pub phase: String,
    pub reached: BTreeSet<String>,
    pub first_diagnostic: String,
}

pub(super) fn first_diagnostic(message: &str) -> &str {
    message.lines().find(|line| !line.is_empty()).unwrap_or("")
}

pub(super) fn panic_message(error: &(dyn std::any::Any + Send)) -> String {
    error
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| error.downcast_ref::<&str>().map(|text| (*text).to_owned()))
        .unwrap_or_else(|| "non-string panic".to_owned())
}
