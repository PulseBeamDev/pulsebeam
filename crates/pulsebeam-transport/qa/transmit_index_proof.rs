#[path = "index.rs"]
mod index;
#[path = "srtcp_tx.rs"]
mod srtcp_tx;
#[path = "write.rs"]
mod write;

use index::Counter;

#[kani::proof]
fn srtcp_write() {
    let before: u32 = kani::any();
    let value: Option<usize> = kani::any();
    let mut count = before;
    let mut called = false;
    let result = srtcp_tx::reserve(&mut count, || {
        called = true;
        value
    });

    let permitted = before < 0x8000_0000;
    // Reachability must be checked before assertions can prune a control's counterexample.
    kani::cover!(
        before == 0x7fff_ffff && value.is_some(),
        "SRTCP last permitted success requested"
    );
    kani::cover!(
        before == 0x8000_0000 && value.is_some(),
        "SRTCP terminal success requested"
    );
    kani::cover!(
        before == u32::MAX && value.is_some(),
        "SRTCP above-terminal success requested"
    );
    kani::cover!(
        permitted && value.is_none(),
        "SRTCP unfunded reservation requested"
    );
    assert!(
        called == permitted && result == if permitted { value } else { None },
        "SRTCP refuses at or above terminal without taking the buffer"
    );
    let committed = result.is_some();
    let expected_count = if committed {
        before.wrapping_add(1)
    } else {
        before
    };
    assert!(
        count == expected_count && (!committed || count > before),
        "SRTCP increments once on successful reservation only"
    );
}

#[kani::proof]
fn wan_counter() {
    let next: u64 = kani::any();
    let random: u16 = kani::any();
    let mut counter = Counter::at(next);
    let initial = Counter::new(random).peek();
    let terminal = 0x1_0000_0000_0000_u64;
    kani::cover!(next == terminal - 1, "WAN last transmission requested");
    kani::cover!(next == terminal, "WAN exhausted transmission requested");
    kani::cover!(random == u16::MAX, "WAN maximal initial entropy requested");
    assert!(
        counter.spend() == (next < terminal).then_some(next),
        "WAN spends only a 48-bit index"
    );
    assert!(
        initial == Some(u64::from(random) % 32768),
        "WAN initial SEQ uses the lower half"
    );
}

#[kani::proof]
fn wan_distinct() {
    let next: u64 = kani::any();
    let mut counter = Counter::at(next);
    let first = counter.spend();
    let second = counter.spend();
    kani::cover!(next == 65535, "WAN rollover requested");
    kani::cover!(
        next == 0x1_0000_0000_0000_u64 - 1,
        "WAN terminal pair requested"
    );
    let expected = next.wrapping_add(1);
    assert!(
        second
            == if first.is_some() && expected < 0x1_0000_0000_0000_u64 {
                Some(expected)
            } else {
                None
            },
        "WAN advances once and never reuses an index"
    );
}

#[kani::proof]
fn wan_handoff() {
    let wire_len: usize = kani::any();
    let bytes: usize = kani::any();
    let kind: u8 = kani::any();
    let result = if kind == 0 { Ok(bytes) } else { Err(kind) };
    let count = write::single(result, wire_len, || 0);
    kani::cover!(kind == 0 && bytes == wire_len, "WAN exact write requested");
    kani::cover!(kind == 0 && bytes < wire_len, "WAN short write requested");
    kani::cover!(
        kind == 0 && bytes > wire_len,
        "WAN over-counted write requested"
    );
    kani::cover!(kind != 0, "WAN socket error requested");
    assert!(
        count
            == if kind != 0 {
                Err(kind)
            } else if bytes == wire_len {
                Ok(1)
            } else {
                Err(0)
            },
        "WAN only exact success counts a datagram and all socket errors survive"
    );
}
