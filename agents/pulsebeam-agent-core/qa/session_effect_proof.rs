// A single resource row. The owner/reference keys are abstract identities, not
// the wire representation. Omitted rows are unchanged, not implicitly removed.
#[derive(Clone, Copy)]
pub struct Work {
    pub operation: u64,
    pub target: u64,
}

#[derive(Clone, Copy)]
pub struct Proposal {
    pub reference: u64,
    pub revision: u64,
    pub target: u64,
}

#[derive(Clone, Copy)]
pub struct Row {
    pub owner: u64,
    pub generation: u64,
    pub open: bool,
    pub authorized: bool,
    pub terminal: bool,
    pub desired: Option<u64>,
    pub prepared: Option<u64>,
    pub work: Option<Work>,
    pub last_operation: u64,
    pub cleanup: bool,
    pub local_failure: Option<u64>,
    pub proposal: Option<Proposal>,
    pub evaluated: u64,
    pub accepted: Option<u64>,
    pub installed: Option<u64>,
    pub rejected: bool,
}

#[derive(Clone, Copy)]
pub enum Decision {
    Accept { installed: bool },
    Reject,
}

#[derive(Clone, Copy)]
pub enum Event {
    Desire(Option<u64>),
    Issue(u64),
    Prepared { generation: u64, operation: u64, applied: bool, valid: bool, needed: bool },
    Cleanup { success: bool },
    Send { reference: u64, revision: u64 },
    Evaluated { generation: u64, owner: u64, reference: u64, revision: u64, decision: Decision },
    Installed { generation: u64, owner: u64, reference: u64, revision: u64, target: u64 },
    Omitted,
    Replace,
    Leave,
    Shutdown,
    Revoked { generation: u64, terminal: bool },
    Failed,
    Activate { generation: u64, authorized: bool },
}

pub open spec fn clean(row: Row) -> bool {
    row.prepared.is_none() && row.work.is_none() && !row.cleanup
        && row.local_failure.is_none() && row.proposal.is_none() && row.evaluated == 0
        && row.accepted.is_none() && row.installed.is_none() && !row.rejected
}

pub open spec fn well_formed(row: Row) -> bool {
    (!row.open ==> !row.authorized && clean(row))
        && (row.terminal ==> !row.open)
        && (row.work is Some ==> row.work->Some_0.operation == row.last_operation && !row.cleanup)
        && (row.installed is Some ==> row.installed == row.accepted)
        && match row.proposal {
            Some(p) => row.evaluated <= p.revision && p.revision > 0
                && (row.evaluated == p.revision && !row.rejected ==> row.accepted == Some(p.target)),
            None => row.evaluated == 0 && row.accepted.is_none() && !row.rejected,
        }
}

pub open spec fn exposed(row: Row) -> bool {
    row.open && row.authorized && row.desired.is_some() && row.installed.is_some()
        && row.proposal.is_some() && row.evaluated >= row.proposal->Some_0.revision
}

pub open spec fn outstanding(row: Row) -> bool {
    row.proposal is Some && row.evaluated < row.proposal->Some_0.revision
}

pub open spec fn current_proposal(row: Row) -> bool {
    row.proposal is Some && row.desired == Some(row.proposal->Some_0.target)
}

pub open spec fn converged(row: Row) -> bool {
    exposed(row) && row.prepared == row.desired && current_proposal(row)
        && !row.rejected && row.installed == row.desired && row.work.is_none() && !row.cleanup
}

pub open spec fn failed(row: Row) -> bool {
    row.terminal || (row.local_failure.is_some() && row.local_failure == row.desired)
        || (current_proposal(row) && !outstanding(row) && row.rejected)
}

pub open spec fn repair_rank(row: Row) -> nat {
    if converged(row) || failed(row) { 0 } else {
        (if row.work is Some {
            if row.desired == Some(row.work->Some_0.target) { 1nat } else { 5nat }
        } else if row.cleanup { 4nat }
        else if row.prepared != row.desired { 2nat } else { 0nat }) * 5
        + (if current_proposal(row) {
            if outstanding(row) { 2nat }
            else if row.installed == row.desired { 0nat } else { 1nat }
        } else if outstanding(row) { 4nat } else { 3nat })
    }
}

pub open spec fn stable(row: Row) -> bool {
    row.open && row.authorized && row.desired.is_some() && !converged(row) && !failed(row)
}

// Composition premises: the server owner supplies the matching admitted row
// and ordered evaluation. A rejected ordinary proposal retains acceptance;
// installation is attributed only to the accepted target on that same row.
pub open spec fn owner_evaluates(row: Row, g: u64, owner: u64, reference: u64, revision: u64) -> bool {
    row.open && row.authorized && row.generation == g && row.owner == owner && outstanding(row)
        && row.proposal->Some_0.reference == reference && row.proposal->Some_0.revision == revision
}

pub open spec fn owner_installs(row: Row, g: u64, owner: u64, reference: u64, revision: u64, target: u64) -> bool {
    row.open && row.authorized && row.generation == g && row.owner == owner && row.proposal is Some
        && row.proposal->Some_0.reference == reference && row.proposal->Some_0.revision == revision
        && row.evaluated == revision && !row.rejected && row.accepted == Some(target)
}

pub open spec fn matches_work(row: Row, g: u64, operation: u64) -> bool {
    row.open && row.generation == g && row.work is Some && row.work->Some_0.operation == operation
}

pub fn same_target(current: Option<u64>, target: u64) -> (same: bool)
    ensures same == (current == Some(target)),
{
    match current { Some(value) => value == target, None => false }
}

pub fn has_exposure(row: Row) -> (visible: bool)
    ensures visible == exposed(row),
{
    if let Some(p) = row.proposal {
        row.open && row.authorized && row.desired.is_some()
            && credit_installed(false, row.evaluated, p.revision, row.installed.is_some(), true)
    } else {
        false
    }
}

pub fn clear(row: Row, terminal: bool) -> (next: Row)
    ensures
        clean(next), !next.open, !next.authorized, next.terminal == terminal,
        next.owner == row.owner, next.generation == row.generation,
        next.desired == row.desired, next.last_operation == row.last_operation,
{
    Row {
        open: false, authorized: false, terminal,
        prepared: None, work: None, cleanup: false, local_failure: None,
        proposal: None, evaluated: 0, accepted: None, installed: None, rejected: false,
        ..row
    }
}

// One reusable inductive step, not a bounded exploration. The ordinary row
// projection excludes independent catalog updates, media facts and retirement
// reports from the same frame. Cleanup is a settled retirement boundary.
pub fn session_effect_step(row: Row, event: Event) -> (next: Row)
    requires well_formed(row),
    ensures
        well_formed(next), next.owner == row.owner,
        next.generation >= row.generation, next.last_operation >= row.last_operation,
        !(event is Activate) ==> next.generation == row.generation,
        !(event is Issue) ==> next.last_operation == row.last_operation,
        !(event is Desire) ==> next.desired == row.desired,
        (event is Omitted) ==> next == row,
        (event is Replace || event is Leave || event is Shutdown) ==>
            !next.open && clean(next) && !exposed(next) && next.terminal == row.terminal,
        (event is Failed) ==> next.terminal && clean(next) && !exposed(next),
        match event {
            Event::Desire(desired) => next == (Row { desired, local_failure: None, ..row }),
            Event::Activate { generation, authorized } =>
                if !row.open && !row.terminal && generation > row.generation {
                    clean(next) && next.open && !exposed(next) && next.authorized == authorized
                        && next.generation == generation
                } else { next == row },
            Event::Revoked { generation, terminal } =>
                if row.open && generation == row.generation { !exposed(next) && (terminal ==> next.terminal && clean(next)) }
                else { next == row },
            Event::Prepared { generation, operation, applied, valid, needed } =>
                if !matches_work(row, generation, operation) { next == row } else {
                    next.work.is_none() && next.installed == row.installed && next.accepted == row.accepted
                        && next.proposal == row.proposal && next.evaluated == row.evaluated
                        && if row.desired == Some(row.work->Some_0.target) && needed && applied && valid {
                            next.prepared == row.desired && !next.cleanup
                        } else {
                            next.prepared == row.prepared && next.cleanup == applied
                        }
                },
            Event::Issue(operation) => row.open && row.authorized && row.work.is_none() && !row.cleanup
                && operation > row.last_operation && row.desired.is_some() && row.prepared != row.desired
                && row.local_failure != row.desired
                ==> next == (Row {
                    work: Some(Work { operation, target: row.desired->Some_0 }),
                    last_operation: operation,
                    ..row
                }),
            Event::Send { reference, revision } =>
                if outstanding(row) { next == row } else {
                    row.open && row.authorized && !row.cleanup && row.work.is_none()
                    && row.desired.is_some() && row.prepared == row.desired && revision > row.evaluated
                    && !current_proposal(row)
                    && (row.proposal is Some ==> reference == row.proposal->Some_0.reference)
                    ==> next.proposal == Some(Proposal { reference, revision, target: row.desired->Some_0 })
                        && next.evaluated == row.evaluated && !exposed(next)
                        && next.open == row.open && next.authorized == row.authorized
                        && next.generation == row.generation && next.installed == row.installed
                        && next.accepted == row.accepted
                },
            Event::Evaluated { generation, owner, reference, revision, decision } =>
                if !owner_evaluates(row, generation, owner, reference, revision) { next == row } else {
                    next.evaluated == revision && next.proposal == row.proposal && next.open && next.authorized
                        && next.generation == row.generation
                        && match decision {
                            Decision::Reject => next.rejected && next.accepted == row.accepted && next.installed == row.installed,
                            Decision::Accept { installed } => !next.rejected
                                && next.accepted == Some(row.proposal->Some_0.target)
                                && next.installed == if installed { next.accepted } else { None },
                        }
                },
            Event::Installed { generation, owner, reference, revision, target } =>
                if owner_installs(row, generation, owner, reference, revision, target) {
                    next.installed == Some(target) && next.proposal == row.proposal
                        && next.evaluated == row.evaluated && next.open && next.authorized
                } else { next == row },
            _ => true,
        },
        stable(row) && next != row && match event {
            Event::Issue(_) | Event::Send { .. } | Event::Evaluated { .. }
                | Event::Cleanup { .. } | Event::Failed => true,
            Event::Installed { .. } => current_proposal(row),
            Event::Prepared { needed, .. } => needed || row.desired != Some(row.work->Some_0.target),
            _ => false,
        } ==> repair_rank(next) < repair_rank(row),
{
    match event {
        Event::Desire(desired) => Row { desired, local_failure: None, ..row },
        Event::Replace | Event::Shutdown | Event::Leave => clear(row, row.terminal),
        Event::Failed => clear(row, true),
        Event::Activate { generation, authorized } if !row.open && !row.terminal && generation > row.generation =>
            Row { generation, authorized, open: true, ..row },
        Event::Revoked { generation, terminal } if session_matches(row.open, row.generation, generation) =>
            if terminal { clear(row, true) } else { Row { authorized: false, ..row } },
        Event::Issue(operation) if row.open && row.authorized && row.work.is_none() && !row.cleanup
                && operation > row.last_operation => {
            match row.desired {
                Some(target) if !same_target(row.prepared, target) && !same_target(row.local_failure, target) =>
                    Row { work: Some(Work { operation, target }), last_operation: operation, ..row },
                _ => row,
            }
        },
        Event::Prepared { generation, operation, applied, valid, needed } => {
            match row.work {
                Some(work) if completion_matches(row.open, row.generation, work.operation, generation, operation) => {
                    let current = same_target(row.desired, work.target);
                    let credited = credit_preparation(current, needed, applied && valid);
                    Row {
                        work: None,
                        prepared: if credited { Some(work.target) } else { row.prepared },
                        cleanup: applied && !credited,
                        local_failure: if current && needed && !credited { Some(work.target) } else { row.local_failure },
                        ..row
                    }
                },
                _ => row,
            }
        },
        Event::Cleanup { success } if row.open && row.cleanup =>
            if success { Row { cleanup: false, ..row } } else { clear(row, true) },
        Event::Send { reference, revision } if row.open && row.authorized && !row.cleanup && row.work.is_none()
                && revision > row.evaluated => {
            match row.desired {
                Some(target) if same_target(row.prepared, target) => {
                    let can_send = match row.proposal {
                        Some(p) => reference == p.reference && evaluation_covers(row.evaluated, p.revision) && p.target != target,
                        None => true,
                    };
                    if can_send { Row { proposal: Some(Proposal { reference, revision, target }), ..row } }
                    else { row }
                },
                _ => row,
            }
        },
        Event::Evaluated { generation, owner, reference, revision, decision }
            if session_matches(row.open, row.generation, generation) && row.authorized && owner == row.owner => {
            match row.proposal {
                Some(p) if p.reference == reference && p.revision == revision
                    && !evaluation_covers(row.evaluated, p.revision) => match decision {
                        Decision::Reject => Row { evaluated: revision, rejected: true, ..row },
                        Decision::Accept { installed } => Row {
                            evaluated: revision, rejected: false, accepted: Some(p.target),
                            installed: if installed { Some(p.target) } else { None }, ..row
                        },
                    },
                _ => row,
            }
        },
        Event::Installed { generation, owner, reference, revision, target }
            if session_matches(row.open, row.generation, generation) && row.authorized && owner == row.owner => {
            match row.proposal {
                Some(p) if p.reference == reference && p.revision == revision
                    && row.evaluated == revision && !row.rejected && same_target(row.accepted, target) =>
                    Row { installed: Some(target), ..row },
                _ => row,
            }
        },
        _ => row,
    }
}

// Fairness is owed only for the selected repair obligation, not for every
// nonmatching callback, retry timer or partial observation. This classification
// proves there is no stable nonterminal rank-zero hole in the projection.
pub proof fn stable_rank(row: Row)
    requires well_formed(row), stable(row),
    ensures 0 < repair_rank(row) <= 29,
{
}

// The untouched row law composes the row theorem over any number of resources.
pub proof fn partial_frame(touched: Row, omitted: Row, g: u64, owner: u64, r: u64, v: u64)
    requires touched.owner == owner, touched.owner != omitted.owner,
    ensures !owner_evaluates(omitted, g, owner, r, v), !owner_installs(omitted, g, owner, r, v, 0),
{
}

// The induction counts only productive repair steps. Stutters spend no
// budget. While the stable premises hold, a rank-zero result must be settled.
pub proof fn spend_repair_budget(initial: Row, before: Row, after: Row, spent: nat)
    requires
        well_formed(initial), stable(initial), well_formed(after),
        spent + repair_rank(before) <= repair_rank(initial),
        repair_rank(after) < repair_rank(before),
    ensures
        spent + 1 + repair_rank(after) <= repair_rank(initial),
        spent + 1 <= 29,
        stable(after) ==> spent + 1 < 29,
{
    stable_rank(initial);
    if stable(after) {
        stable_rank(after);
    }
}

pub fn reached_completions() -> (reached: bool)
    ensures reached,
{
    let empty = Row {
        owner: 1, generation: 1, open: true, authorized: true, terminal: false,
        desired: Some(10), prepared: None, work: None, last_operation: 0, cleanup: false,
        local_failure: None, proposal: None, evaluated: 0, accepted: None, installed: None, rejected: false,
    };
    let issued = session_effect_step(empty, Event::Issue(1));
    let incorrect_generation = session_effect_step(issued, Event::Prepared { generation: 0, operation: 1, applied: true, valid: true, needed: true });
    let incorrect_operation = session_effect_step(issued, Event::Prepared { generation: 1, operation: 2, applied: true, valid: true, needed: true });
    let edited = session_effect_step(issued, Event::Desire(Some(20)));
    let stale = session_effect_step(edited, Event::Prepared { generation: 1, operation: 1, applied: true, valid: true, needed: false });
    let fenced = session_effect_step(issued, Event::Replace);
    let fresh = session_effect_step(fenced, Event::Activate { generation: 2, authorized: true });
    let reissued = session_effect_step(fresh, Event::Issue(2));
    let late = session_effect_step(reissued, Event::Prepared { generation: 1, operation: 2, applied: true, valid: true, needed: true });
    let current = session_effect_step(late, Event::Prepared { generation: 2, operation: 2, applied: true, valid: true, needed: true });
    assert(incorrect_generation == issued && incorrect_operation == issued);
    assert(stale.cleanup && stale.prepared.is_none() && stale.work.is_none());
    let visible = has_exposure(current);
    assert(late == reissued && current.prepared == Some(10) && !visible);
    true
}

pub fn reached_signaling() -> (reached: bool)
    ensures reached,
{
    let row = Row {
        owner: 1, generation: 2, open: true, authorized: true, terminal: false,
        desired: Some(20), prepared: Some(20), work: None, last_operation: 0, cleanup: false,
        local_failure: None, proposal: Some(Proposal { reference: 10, revision: 1, target: 10 }),
        evaluated: 1, accepted: Some(10), installed: Some(10), rejected: false,
    };
    let sent = session_effect_step(row, Event::Send { reference: 10, revision: 2 });
    let edited = session_effect_step(sent, Event::Desire(Some(30)));
    let coalesced = session_effect_step(edited, Event::Send { reference: 10, revision: 3 });
    let omitted = session_effect_step(coalesced, Event::Omitted);
    let wrong_owner = session_effect_step(omitted, Event::Evaluated {
        generation: 2, owner: 9, reference: 10, revision: 2, decision: Decision::Reject,
    });
    let rejected = session_effect_step(wrong_owner, Event::Evaluated {
        generation: 2, owner: 1, reference: 10, revision: 2, decision: Decision::Reject,
    });
    let accepted = session_effect_step(sent, Event::Evaluated {
        generation: 2, owner: 1, reference: 10, revision: 2, decision: Decision::Accept { installed: false },
    });
    let installed = session_effect_step(accepted, Event::Installed {
        generation: 2, owner: 1, reference: 10, revision: 2, target: 20,
    });
    assert(coalesced == edited && omitted == coalesced && wrong_owner == omitted);
    assert(rejected.desired == Some(30) && rejected.installed == Some(10) && rejected.rejected);
    let before_install = has_exposure(accepted);
    let after_install = has_exposure(installed);
    assert(accepted.accepted == Some(20) && !before_install && after_install);
    let revoked = session_effect_step(installed, Event::Revoked { generation: 2, terminal: true });
    let leave = session_effect_step(installed, Event::Leave);
    let shutdown = session_effect_step(installed, Event::Shutdown);
    assert(revoked.terminal && clean(revoked) && clean(leave) && clean(shutdown));
    true
}
