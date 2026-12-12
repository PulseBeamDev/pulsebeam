pub(super) const MAX_SRTCP_PACKETS: u32 = 1 << 31;

/// Hand off a funded buffer once per index. At the terminal count
/// refuse before taking storage or invoking the cipher.
pub(super) fn reserve<T>(packets: &mut u32, take: impl FnOnce() -> Option<T>) -> Option<T> {
    if *packets >= MAX_SRTCP_PACKETS {
        return None;
    }
    let next = packets.checked_add(1)?;
    let buffer = take()?;
    *packets = next;
    Some(buffer)
}
