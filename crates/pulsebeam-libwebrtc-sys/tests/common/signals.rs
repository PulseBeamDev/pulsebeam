use std::sync::atomic::Ordering;

/// An independently published flag, including previous-value callback elections.
#[derive(Default)]
#[allow(
    clippy::disallowed_types,
    reason = "flag publication and election must not lock the native callback"
)]
pub struct CallbackFlag(std::sync::atomic::AtomicBool);

impl CallbackFlag {
    #[allow(
        clippy::disallowed_types,
        reason = "an independent flag publishes or elects without holding a lock"
    )]
    pub const fn new(value: bool) -> Self {
        Self(std::sync::atomic::AtomicBool::new(value))
    }

    pub fn get(&self, order: Ordering) -> bool {
        self.0.load(order)
    }

    pub fn set(&self, value: bool, order: Ordering) {
        self.0.store(value, order);
    }

    pub fn replace(&self, value: bool, order: Ordering) -> bool {
        self.0.swap(value, order)
    }
}

/// A single callback-driver phase; it is not a snapshot of other observations.
#[derive(Default)]
#[allow(
    clippy::disallowed_types,
    reason = "native callbacks read one phase selected independently by the test driver"
)]
pub struct CallbackPhase(std::sync::atomic::AtomicU8);

impl CallbackPhase {
    pub fn get(&self, order: Ordering) -> u8 {
        self.0.load(order)
    }

    pub fn set(&self, phase: u8, order: Ordering) {
        self.0.store(phase, order);
    }
}
