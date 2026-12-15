#[path = "../src/fabric/wan/window_bits.rs"]
mod window_bits;

#[kani::proof]
fn window_coordinates() {
    let full: u64 = kani::any();
    let start: u64 = kani::any();
    let raw: u16 = kani::any();
    let expected_start = (full / 32768).wrapping_mul(32768);
    assert!(
        window_bits::start_for(full) == expected_start,
        "exact aligned window start"
    );
    assert!(
        u64::from(window_bits::low32(full)) == full % 0x1_0000_0000,
        "exact low sequence bits"
    );

    // The 16-bit sequence repeats twice as slowly as the window advances.
    // A cycle has exactly one congruent coordinate, or none in this half.
    // The cycle base is at most u64::MAX - 65535 and raw is at most 65535.
    let candidate = (start / 65536)
        .wrapping_mul(65536)
        .wrapping_add(u64::from(raw));
    let expected = if start % 32768 == 0 && candidate / 32768 == start / 32768 {
        Some(candidate)
    } else {
        None
    };
    let result = window_bits::position(start, raw);
    assert!(
        result == expected,
        "exact full position in the selected half-window"
    );
    kani::cover!(
        start == 0xffff_ffff_ffff_8000 && result == Some(u64::MAX),
        "final position without overflow"
    );
    kani::cover!(
        start == 0xffff_8000 && raw == 0 && result.is_none(),
        "rollover rejected in previous window"
    );
    kani::cover!(
        start == 0x1_0000_0000 && raw == 0 && result == Some(start),
        "rollover admitted in next window"
    );
}

#[kani::proof]
fn window_policy() {
    let forms: u8 = kani::any();
    let emission: u16 = kani::any();
    // Multiples of four up to the all-assigned ID 2..=9 mask.
    let expected = match forms {
        0 => emission == 0,
        1..=3 => emission % 4 == 0 && emission <= 1020,
        _ => false,
    };
    let result = window_bits::valid_policy(forms, emission);
    assert!(
        result == expected,
        "exact WAN form and registry bit boundaries"
    );
    kani::cover!(
        result && emission == 1020,
        "all registered IDs allowed by bit gate"
    );
    kani::cover!(
        !result && forms == 3 && emission == 1024,
        "hop extension not in emission mask"
    );
}
