/// Reserve IP serialization time against the remaining burst, rounding up
/// so that repeated attempts cannot accumulate fractional credit.
pub(super) fn reserve(bps: u64, bytes: u64, debt: u128, burst: u128) -> Option<u128> {
    let rate = u128::from(bps);
    let bits = u128::from(bytes).saturating_mul(8_000_000_000);
    let cost = bits
        .saturating_add(rate.saturating_sub(1))
        .checked_div(rate)?;
    if debt > burst || cost > burst.saturating_sub(debt) {
        return None;
    }
    Some(cost)
}
