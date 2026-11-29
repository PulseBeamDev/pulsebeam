//! Compare-and-apply decisions for one caller-owned binding slot.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change<T> {
    Bind(T),
    Withdraw(T),
    Replace { expected: T, next: T },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Update<T> {
    Keep,
    Clear,
    Install(T),
}

pub fn owns<T: Eq>(current: Option<&T>, expected: &T) -> bool {
    current == Some(expected)
}

impl<T: Eq> Change<T> {
    /// The caller reads and applies the decision within the same ownership turn.
    /// Owner identities must distinguish successive bindings of the same slot.
    pub fn decide(self, current: Option<&T>) -> Update<T> {
        match self {
            Self::Bind(next) if current.is_none() => Update::Install(next),
            Self::Withdraw(expected) if owns(current, &expected) => Update::Clear,
            Self::Replace { expected, next } if owns(current, &expected) => Update::Install(next),
            _ => Update::Keep,
        }
    }
}
