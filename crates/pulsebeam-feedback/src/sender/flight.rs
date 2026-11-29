pub(super) fn retire(in_flight: &mut bool, total: u64, wire_len: u64) -> Option<u64> {
    if !*in_flight {
        return None;
    }
    *in_flight = false;
    Some(total.saturating_sub(wire_len))
}
