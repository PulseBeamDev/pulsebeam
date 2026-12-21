#[path = "index.rs"]
mod index;
#[path = "srtcp_tx.rs"]
mod srtcp_tx;
#[path = "write.rs"]
mod write;

use index::Counter;
use write::{Dropped, Handoff, SocketOutcome};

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
    // An opaque pending identity and typed submission result, never bytes of a datagram.
    let pending: u64 = kani::any();
    let wire_len: usize = kani::any();
    let bytes: usize = kani::any();
    let kind: u8 = kani::any();
    let outcome = match kind {
        0 => SocketOutcome::Accepted { bytes },
        1 => SocketOutcome::AcceptedEct0 { bytes },
        2 => SocketOutcome::WouldBlock,
        3 => SocketOutcome::Failed,
        4 => SocketOutcome::Mtu,
        _ => SocketOutcome::Unknown,
    };
    let exact = kind < 2 && bytes == wire_len;
    let correct = match write::finish(pending, wire_len, outcome) {
        Handoff::Accepted(receipt) => {
            exact && receipt.bytes() == wire_len && receipt.ect0() == (kind == 1)
        }
        Handoff::Retry(same) => kind == 2 && same == pending,
        Handoff::Dropped(reason) => match reason {
            Dropped::Uncertain => (kind < 2 && !exact) || kind > 4,
            Dropped::Failed => kind == 3,
            Dropped::Mtu => kind == 4,
            Dropped::Stale => false,
        },
    };
    kani::cover!(exact && kind == 0, "WAN exact unmarked write requested");
    kani::cover!(exact && kind == 1, "WAN exact ECT0 write requested");
    kani::cover!(kind < 2 && bytes < wire_len, "WAN short write requested");
    kani::cover!(
        kind < 2 && bytes > wire_len,
        "WAN over-counted write requested"
    );
    kani::cover!(kind == 2, "WAN definite zero requested");
    kani::cover!(kind == 3, "WAN failure requested");
    kani::cover!(kind == 4, "WAN MTU refusal requested");
    kani::cover!(kind > 4, "WAN uncertain write requested");
    assert!(
        correct,
        "WAN only exact success commits and only definite zero returns the same pending item"
    );
}
