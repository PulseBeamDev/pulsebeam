#[path = "source_selection.rs"]
mod source_selection;

use std::iter::once;

use source_selection::{Scope, select};

#[derive(Clone, Copy)]
struct Candidate {
    paths: u8,
    materialized: bool,
    current_connection: bool,
    visible: bool,
}

fn project(candidate: Candidate, local: bool) -> (bool, Scope) {
    let scope = if local {
        Scope::Local {
            materialized: candidate.materialized,
            current_connection: candidate.current_connection,
        }
    } else {
        Scope::Remote {
            visible: candidate.visible,
        }
    };
    (candidate.paths != 0, scope)
}

fn eligible(candidate: Candidate, local: bool) -> bool {
    match candidate.paths {
        0 => local && candidate.materialized && candidate.current_connection,
        _ => !local && candidate.visible,
    }
}

fn choose((a, b, c): (Candidate, Candidate, Candidate), local: bool) -> Option<u8> {
    let (ra, sa) = project(a, local);
    let (rb, sb) = project(b, local);
    let (rc, sc) = project(c, local);
    select(once((1, ra, sa)).chain(once((2, rb, sb))).chain(once((3, rc, sc))))
}

fn candidate() -> Candidate {
    Candidate {
        paths: kani::any(),
        materialized: kani::any(),
        current_connection: kani::any(),
        visible: kani::any(),
    }
}

#[kani::proof]
#[kani::unwind(6)]
fn exact_named_source() {
    let (a, b, c) = (candidate(), candidate(), candidate());
    let local = kani::any();
    let eligible = (eligible(a, local), eligible(b, local), eligible(c, local));
    let expected = match eligible {
        (true, false, false) => Some(1),
        (false, true, false) => Some(2),
        (false, false, true) => Some(3),
        _ => None,
    };
    kani::cover!(local && expected == Some(1), "current local owner reached");
    kani::cover!(!local && a.paths > 1 && expected == Some(1), "one owner on several paths reached");
    kani::cover!(eligible.0 && eligible.1, "distinct eligible publications reached");
    kani::cover!(local && a.materialized && !a.current_connection && !eligible.0,
        "stale local connection reached");
    kani::cover!(expected == Some(3), "last eligible candidate reached");
    kani::assert(
        choose((a, b, c), local) == expected,
        "selection returns exactly one eligible publication",
    );
}
