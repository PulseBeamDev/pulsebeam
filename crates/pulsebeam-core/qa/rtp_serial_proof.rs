#[path = "rtp_serial.rs"]
mod rtp_serial;

use rtp_serial::ExtensionError;

fn nearest<const CYCLE: i128>(raw: i128, anchor: u64) -> Result<u64, ExtensionError> {
    let anchor = i128::from(anchor);
    // Start in the anchor's cycle, then bracket it with adjacent congruent coordinates.
    let same_cycle = (anchor / CYCLE) * CYCLE + raw;
    let (lower, upper) = if same_cycle <= anchor {
        (same_cycle, same_cycle + CYCLE)
    } else {
        (same_cycle - CYCLE, same_cycle)
    };
    let lower_distance = anchor - lower;
    let upper_distance = upper - anchor;
    if lower_distance == upper_distance && !cfg!(rtp_wrong_half) {
        return Err(ExtensionError::Ambiguous);
    }
    let nearest = if lower_distance <= upper_distance {
        lower
    } else {
        upper
    };

    if nearest < 0 {
        Err(ExtensionError::BeforeOrigin)
    } else if nearest > i128::from(u64::MAX) {
        Err(ExtensionError::Overflow)
    } else {
        Ok(nearest as u64)
    }
}

#[kani::proof]
fn exact_u16() {
    let raw: u16 = kani::any();
    let anchor: u64 = kani::any();
    let shipped = rtp_serial::extend_u16(raw, anchor);
    kani::cover!(shipped.is_ok(), "extension accepted");
    kani::cover!(
        matches!(shipped, Err(ExtensionError::Ambiguous)),
        "half-cycle ambiguous"
    );
    kani::cover!(
        matches!(shipped, Err(ExtensionError::BeforeOrigin)),
        "before origin"
    );
    kani::cover!(
        matches!(shipped, Err(ExtensionError::Overflow)),
        "position overflow"
    );
    let expected = nearest::<{ 1 << 16 }>(i128::from(raw), anchor);
    assert!(shipped == expected, "nearest congruent RTP coordinate");
}

#[kani::proof]
fn exact_u32() {
    let raw: u32 = kani::any();
    let anchor: u64 = kani::any();
    let shipped = rtp_serial::extend_u32(raw, anchor);
    kani::cover!(shipped.is_ok(), "extension accepted");
    kani::cover!(
        matches!(shipped, Err(ExtensionError::Ambiguous)),
        "half-cycle ambiguous"
    );
    kani::cover!(
        matches!(shipped, Err(ExtensionError::BeforeOrigin)),
        "before origin"
    );
    kani::cover!(
        matches!(shipped, Err(ExtensionError::Overflow)),
        "position overflow"
    );
    let expected = nearest::<{ 1 << 32 }>(i128::from(raw), anchor);
    assert!(shipped == expected, "nearest congruent RTP coordinate");
}
