/// A name-only request cannot choose among equally eligible UUIDs.
/// Exact subscriptions and catalog enumeration do not use this reduction.
pub(super) fn select<T>(candidates: impl Iterator<Item = (T, bool)>) -> Option<T> {
    let mut eligible = candidates.filter_map(|(source, visible)| visible.then_some(source));
    let source = eligible.next()?;
    eligible.next().is_none().then_some(source)
}
