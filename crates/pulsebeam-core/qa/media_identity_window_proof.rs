#[path = "window.rs"]
mod window;

use window::{PositionError, Window};

fn coordinates(result: Result<Window, PositionError>) -> (u8, Option<u64>, u64) {
    match result {
        Ok(window) => (0, window.high, window.resume_floor),
        Err(PositionError::Stale) => (1, None, 0),
        Err(PositionError::Epoch) => (2, None, 0),
    }
}

#[kani::proof]
#[kani::unwind(2)]
fn media_identity_window() {
    let high: Option<u64> = kani::any();
    let resume_floor: u64 = kani::any();
    let span: u64 = kani::any();
    let sequence: u64 = kani::any();
    let prior: u64 = kani::any();
    let idle: bool = kani::any();
    let media: bool = kani::any();
    kani::assume((1..=4096).contains(&span));
    kani::assume(resume_floor <= high.unwrap_or_default());

    let window = Window { high, resume_floor };
    let floor = window.oldest(span);
    let result = window.prepare(span, sequence, idle, media);
    let delta = i128::from(sequence) - i128::from(high.unwrap_or_default());
    let too_old = sequence < resume_floor || (high.is_some() && delta <= -i128::from(span));
    let expected = if idle && (high.is_none() || delta <= 0 || !media) {
        (2, None, 0)
    } else if too_old {
        (1, None, 0)
    } else if high.is_some() && delta > 4096 {
        (2, None, 0)
    } else {
        (
            0,
            Some(high.map_or(sequence, |old| old.max(sequence))),
            if idle { sequence } else { resume_floor },
        )
    };
    // This implication for arbitrary `prior` closes the induction over evictions.
    // A retained slot is still owned by the map until it crosses this floor.
    let prefix_closed = if let Ok(next) = &result {
        let next_floor = next.oldest(span);
        floor <= next_floor
            && next_floor <= sequence
            && (prior >= floor
                || matches!(
                    next.prepare(span, prior, false, media),
                    Err(PositionError::Stale)
                ))
    } else {
        true
    };
    kani::cover!(
        high.is_some() && delta < 0 && !idle && !too_old,
        "late hole in the recorded window"
    );
    kani::cover!(
        high == Some(65_535) && sequence == 65_536 && !idle,
        "extended position crosses 16-bit wrap"
    );
    kani::cover!(
        high == Some(u64::MAX - 1) && sequence == u64::MAX && !idle,
        "final extended position"
    );
    kani::cover!(
        high.is_some() && idle && media && delta > 0 && delta <= 4096,
        "advancing primary resumes idle window"
    );
    kani::cover!(
        high.is_some() && !idle && sequence < floor,
        "forgotten position stays behind retention floor"
    );
    kani::assert(
        coordinates(result) == expected && prefix_closed,
        "position frontier matches exact admission and forgets monotonically",
    );
}
