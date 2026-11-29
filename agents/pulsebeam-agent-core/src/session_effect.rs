// Decision leaves for the Agent and NativeState session-effect fences.

pub(crate) fn session_matches(open: bool, current: u64, observed: u64) -> bool {
    open && current == observed
}

pub(crate) fn completion_matches(
    open: bool,
    generation: u64,
    operation: u64,
    observed_generation: u64,
    observed_operation: u64,
) -> bool {
    session_matches(open, generation, observed_generation) && operation == observed_operation
}

pub(crate) fn credit_preparation(current: bool, needed: bool, prepared: bool) -> bool {
    current && needed && prepared
}

pub(crate) fn evaluation_covers(evaluated: u64, sent: u64) -> bool {
    evaluated >= sent
}

pub(crate) fn credit_installed(
    retiring: bool,
    evaluated: u64,
    sent: u64,
    installed: bool,
    accepted_enabled: bool,
) -> bool {
    !retiring && evaluation_covers(evaluated, sent) && installed && accepted_enabled
}
