#[path = "assembly.rs"]
mod assembly;

use std::time::Duration;

use assembly::{
    BYTE_LIMIT, Partial, Placement, UNIT_LIMIT, assemble, fragment_span, has_credit, place_bytes,
};

fn duration() -> Duration {
    let (seconds, nanos): (u64, u32) = kani::any();
    kani::assume(nanos < 1_000_000_000);
    Duration::new(seconds, nanos)
}

#[kani::proof]
fn exact_completion() {
    let (seq, count, mask, payload): (u64, u16, u64, [u8; 4]) = kani::any();
    let (present, expected, reliable): (bool, Option<u16>, bool) = kani::any();
    let now = duration();
    let expires = duration();
    let mut partial = present.then_some(Partial {
        count,
        received: mask,
        payload,
    });
    let complete_mask = if (1..=64).contains(&count) {
        Some(((1_u128 << count) - 1) as u64)
    } else {
        None
    };
    let completes = present
        && now < expires
        && complete_mask == Some(mask)
        && (!reliable || expected == Some(count));
    let one_missing =
        present && reliable && expected == Some(count) && now < expires && count == 2 && mask == 1;

    kani::cover!(
        completes && reliable && count == 64,
        "a complete 64-fragment receipt is reachable"
    );
    kani::cover!(completes && !reliable, "unreliable completion is reachable");
    kani::cover!(
        one_missing,
        "one valid fragment missing on a live expectation"
    );
    kani::cover!(
        present && now == expires && complete_mask == Some(mask),
        "exact expiry is reachable"
    );
    let result = assemble(&mut partial, seq, expected, reliable, now, expires);
    let first_completion = result.is_some();
    assert!(
        !first_completion
            || assemble(&mut partial, seq, expected, reliable, now, expires).is_none(),
        "a completed slot cannot issue a second receipt"
    );
    let matches = match result {
        Some(result) => {
            completes
                && partial.is_none()
                && result.seq == seq
                && result.payload == payload
                && match result.receipt {
                    Some(receipt) => {
                        reliable
                            && receipt.count == count
                            && receipt.expires == expires
                            && receipt.retry_at.is_none()
                    }
                    None => !reliable,
                }
        }
        None => {
            !completes
                && match partial {
                    Some(ref part) => {
                        present
                            && part.count == count
                            && part.received == mask
                            && part.payload == payload
                    }
                    None => !present,
                }
        }
    };
    assert!(
        matches,
        "only an exact live assembly moves bytes and creates the matching receipt"
    );
}

#[kani::proof]
fn placement_and_credit() {
    let (original, fragment): ([u8; 4], [u8; 2]) = kani::any();
    let (received, index, count): (u64, u16, u16) = kani::any();
    let mut bytes = original;
    let mut mask = received;
    let placed = place_bytes(&mut mask, count, index, 2, &mut bytes, &fragment);
    let mut expected = original;
    let (placement, expected_mask) = if count <= 64 && index < count && index < 2 {
        let bit = 1_u64 << index;
        let (a, b) = if index == 0 { (0, 1) } else { (2, 3) };
        if received & bit == 0 {
            expected[a] = fragment[0];
            expected[b] = fragment[1];
            (Some(Placement::New), received | bit)
        } else if [original[a], original[b]] == fragment {
            (Some(Placement::Duplicate), received)
        } else {
            (Some(Placement::Conflict), received)
        }
    } else {
        (None, received)
    };
    kani::cover!(placed == Some(Placement::New), "fresh fragment placement");
    kani::cover!(placed == Some(Placement::Duplicate), "identical replay");
    kani::cover!(placed == Some(Placement::Conflict), "conflicting replay");
    assert!(
        placed == placement && mask == expected_mask && bytes == expected,
        "only a new valid fragment changes the indexed byte range and bit"
    );

    // Check the actual wire stride for all fragment indices, not just those
    // represented in the two-fragment byte-copy harness above.
    let (count, index, length): (u16, u16, u16) = kani::any();
    let length = usize::from(length);
    let span = fragment_span(count, index, 1024, length);
    let valid = index < count && count <= 64 && length <= 1024;
    kani::cover!(
        valid && index == 63 && length == 1024,
        "last full-size fragment"
    );
    assert!(
        match span {
            Some((bit, range)) =>
                valid
                    && bit.count_ones() == 1
                    && bit.trailing_zeros() == u32::from(index)
                    && range.start / 1024 == usize::from(index)
                    && range.start % 1024 == 0
                    && range.end.checked_sub(range.start) == Some(length),
            None => !valid,
        },
        "every fragment has one distinct bit and its exact wire-offset span"
    );

    let (used, additional): (usize, usize) = kani::any();
    let unit_credit: bool = kani::any();
    let limit = if unit_credit {
        UNIT_LIMIT - 1
    } else {
        BYTE_LIMIT
    };
    let sum = used as u128 + additional as u128;
    let admitted = has_credit(used, additional, limit);
    kani::cover!(admitted && sum == limit as u128, "exact credit fill");
    kani::cover!(
        !admitted && sum == limit as u128 + 1,
        "one unit of credit over limit"
    );
    assert!(
        UNIT_LIMIT == 64 && BYTE_LIMIT == 4_194_304 && admitted == (sum <= limit as u128),
        "unit and byte admission are exact without wrapping"
    );
}
