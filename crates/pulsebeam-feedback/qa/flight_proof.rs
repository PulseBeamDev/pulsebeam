#[path = "flight.rs"]
mod flight;

#[kani::proof]
#[kani::unwind(2)]
fn retire_flight_charge() {
    let wire_len: u64 = kani::any();
    let other_flight: u64 = kani::any();
    let claimed: bool = kani::any();
    let Some(funded) = other_flight.checked_add(wire_len) else {
        return;
    };
    let total = if claimed { funded } else { other_flight };
    let mut outstanding = claimed;
    let first = flight::retire(&mut outstanding, total, wire_len);
    let remaining = first.unwrap_or(total);
    let second = flight::retire(&mut outstanding, remaining, wire_len);
    kani::cover!(
        claimed && wire_len > 0 && other_flight == 0,
        "last funded charge released"
    );
    kani::cover!(
        claimed && wire_len > 0 && other_flight > 0,
        "another funded charge preserved"
    );
    kani::cover!(
        !claimed && wire_len > 0 && other_flight > 0,
        "unfunded disposition requested"
    );
    kani::assert(
        remaining == other_flight
            && first == claimed.then_some(other_flight)
            && !outstanding
            && second.is_none(),
        "charge is retired exactly once without consuming other flight",
    );
}
