#[path = "source_selection.rs"]
mod source_selection;

use std::iter::once;

use source_selection::select;

#[derive(Clone, Copy)]
struct Candidate {
    paths: u8,
    current_connection: bool,
    visible: bool,
}

fn eligible(candidate: Candidate) -> bool {
    match candidate.paths {
        0 => candidate.current_connection,
        _ => candidate.visible,
    }
}

fn choose((a, b, c): (Candidate, Candidate, Candidate)) -> Option<u8> {
    select(
        once((1, eligible(a)))
            .chain(once((2, eligible(b))))
            .chain(once((3, eligible(c)))),
    )
}

fn candidate() -> Candidate {
    Candidate {
        paths: kani::any(),
        current_connection: kani::any(),
        visible: kani::any(),
    }
}

#[kani::proof]
#[kani::unwind(6)]
fn exact_named_source() {
    let (a, b, c) = (candidate(), candidate(), candidate());
    let eligible = (eligible(a), eligible(b), eligible(c));
    let expected = match eligible {
        (true, false, false) => Some(1),
        (false, true, false) => Some(2),
        (false, false, true) => Some(3),
        _ => None,
    };
    kani::cover!(
        a.paths == 0 && expected == Some(1),
        "current local owner reached"
    );
    kani::cover!(
        a.paths > 1 && expected == Some(1),
        "one owner on several paths reached"
    );
    kani::cover!(
        a.paths == 0 && b.paths > 0 && eligible.0 && eligible.1,
        "distinct eligible publications reached"
    );
    kani::cover!(
        a.paths == 0 && !a.current_connection && !eligible.0,
        "stale local connection reached"
    );
    kani::cover!(expected == Some(3), "last eligible candidate reached");
    kani::assert(
        choose((a, b, c)) == expected,
        "selection returns exactly one eligible publication",
    );
}
