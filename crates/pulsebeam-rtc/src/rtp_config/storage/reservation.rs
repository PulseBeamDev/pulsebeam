pub(crate) fn reserve_replacement(
    current: usize,
    removed: usize,
    added: usize,
    limit: usize,
) -> Option<usize> {
    let retained = current.checked_sub(removed)?;
    match retained.checked_add(added) {
        Some(total) if total <= limit => Some(total),
        _ => None,
    }
}
