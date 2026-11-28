mod rtp_serial;

#[kani::proof]
fn extend_across_wrap() {
    let first: u32 = kani::any();
    let mut anchor = (1_u64 << 32) + u64::from(first);
    for step in 1..=2 {
        let raw = first.wrapping_add(step);
        let result = rtp_serial::extend_u32(raw, anchor);
        let expected = (1_u64 << 32) + u64::from(first) + u64::from(step);
        assert!(result == Ok(expected), "extension preserves consecutive coordinates");
        kani::cover!(raw < first && result == Ok(expected), "sequence wrap reached");
        anchor = expected;
    }
}
