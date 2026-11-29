pub(super) const MAX_SRTCP_PACKETS: u32 = 1 << 31;

/// The transport counts completed writes in this protection context. At the
/// terminal count it refuses before invoking the writer.
pub(super) fn write<T>(packets: &mut u32, writer: impl FnOnce() -> Option<T>) -> Option<T> {
    if *packets >= MAX_SRTCP_PACKETS {
        return None;
    }
    let next = packets.checked_add(1)?;
    let written = writer()?;
    *packets = next;
    Some(written)
}
