#[path = "index.rs"]
mod index;
#[path = "srtcp_tx.rs"]
mod srtcp_tx;
#[path = "write.rs"]
mod write;

use index::{Position, SlotError, original_index, window_half};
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
fn wan_window() {
    let start: u64 = kani::any();
    let sequence: u16 = kani::any();
    let before: u64 = kani::any();
    let witness: usize = kani::any();
    kani::assume(witness < 512);
    let offset = usize::from(sequence) % 32768;
    let word = offset / 64;
    let bit = 1u64 << (offset % 64);
    let mut bitmap = [0; 512];
    bitmap[word] = before;

    let aligned = start % 32768 == 0;
    let upper = (start / 32768) % 2 == 1;
    let same_half = upper == (sequence >= 32768);
    kani::cover!(
        start == u64::MAX - 32767 && sequence == u16::MAX,
        "WAN last original index requested"
    );
    kani::cover!(
        aligned && !upper && same_half && before & bit == 0,
        "WAN lower unused half requested"
    );
    kani::cover!(aligned && !same_half, "WAN wrong half requested");
    kani::cover!(
        aligned && same_half && before & bit != 0,
        "WAN used position requested"
    );
    kani::cover!(!aligned, "WAN misaligned start requested");
    let expected_index = if aligned && same_half {
        Some(start + u64::from(sequence % 32768))
    } else {
        None
    };
    assert!(
        window_half(start) == aligned.then_some(upper)
            && original_index(start, sequence) == expected_index,
        "WAN requires the aligned original-index half and preserves the full index"
    );
    if let Some(half) = window_half(start) {
        let expected_spend = same_half && before & bit == 0;
        let correct = match Position::unused(half, sequence, &mut bitmap) {
            Ok(slot) => expected_spend && slot.commit().get() == sequence,
            Err(SlotError::WrongHalf) => !same_half,
            Err(SlotError::Used) => same_half && before & bit != 0,
        };
        assert!(
            correct,
            "WAN spends only the unused position in the correct half"
        );
        let expected_word = before | if expected_spend { bit } else { 0 };
        assert!(
            bitmap[witness] == if witness == word { expected_word } else { 0 },
            "WAN changes exactly the selected bitmap bit on spend"
        );
    }
}

fn attempt(
    start: u64,
    upper: bool,
    sequence: u16,
    bitmap: &mut [u64; 512],
    wire_len: usize,
    outcome: SocketOutcome,
) -> Option<u64> {
    let spent = Position::unused(upper, sequence, bitmap).ok()?.commit();
    let original = original_index(start, spent.get())?;
    match write::finish(spent, wire_len, outcome) {
        Handoff::Accepted(_) => Some(original),
        Handoff::Retry(_) | Handoff::Dropped(_) => None,
    }
}

#[kani::proof]
fn wan_distinct() {
    // One fixed owner and start, no reset or replenishment of the bitmap.
    let start: u64 = kani::any();
    let first: u16 = kani::any();
    let second: u16 = kani::any();
    let wire_len: usize = kani::any();
    let Some(upper) = window_half(start) else {
        return;
    };
    let mut bitmap = [0; 512];
    let outcome = SocketOutcome::Accepted { bytes: wire_len };
    let a = attempt(start, upper, first, &mut bitmap, wire_len, outcome);
    let b = attempt(start, upper, second, &mut bitmap, wire_len, outcome);
    kani::cover!(
        a.is_some() && first == second,
        "WAN repeat of an accepted original requested"
    );
    kani::cover!(
        a.is_some() && b.is_some(),
        "WAN two accepted originals reached"
    );
    assert!(
        a.is_none() || b.is_none() || a != b,
        "WAN accepted originals are distinct for one transmit owner"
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
