/// An explicit replay seed overrides each scenario's authored default.
pub(crate) fn selected(default: u64) -> u64 {
    requested().unwrap_or(default)
}

pub(crate) fn requested() -> Option<u64> {
    match std::env::var("PULSEBEAM_SIM_SEED") {
        Ok(raw) => Some(
            raw.trim()
                .parse()
                .unwrap_or_else(|_| panic!("PULSEBEAM_SIM_SEED={raw:?} is not a u64")),
        ),
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => panic!("invalid PULSEBEAM_SIM_SEED: {error}"),
    }
}
