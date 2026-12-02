//! Eligibility for an exact named publication. The edge supplies authority facts.

#[derive(Clone, Copy)]
pub enum Scope {
    Local {
        materialized: bool,
        current_connection: bool,
    },
    Remote {
        visible: bool,
    },
}

impl Scope {
    fn includes(self, routed: bool) -> bool {
        match self {
            Self::Local {
                materialized,
                current_connection,
            } => !routed && materialized && current_connection,
            Self::Remote { visible } => routed && visible,
        }
    }
}

/// Select only an unambiguous publication. Callers supply one candidate per
/// publication regardless of how many paths can reach it.
pub fn select<T>(candidates: impl Iterator<Item = (T, bool, Scope)>) -> Option<T> {
    let mut eligible =
        candidates.filter_map(|(source, routed, scope)| scope.includes(routed).then_some(source));
    let source = eligible.next()?;
    eligible.next().is_none().then_some(source)
}
