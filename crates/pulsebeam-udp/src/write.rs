/// Convert a scalar byte count into a datagram count without treating a
/// partial or impossible result as evidence of a successful submission.
pub(crate) fn single<E>(
    result: Result<usize, E>,
    wire_len: usize,
    short: impl FnOnce() -> E,
) -> Result<usize, E> {
    let bytes = result?;
    if bytes == wire_len {
        Ok(1)
    } else {
        Err(short())
    }
}
