use std::num::NonZeroUsize;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExecutionConfig {
    pub(super) workers: NonZeroUsize,
    pub(super) resident_capacity: NonZeroUsize,
    pub(super) current_runtime: bool,
}

impl ExecutionConfig {
    pub const fn new(workers: NonZeroUsize, resident_capacity: NonZeroUsize) -> Self {
        Self {
            workers,
            resident_capacity,
            current_runtime: false,
        }
    }

    /// Run independent logical workers on the caller's current local runtime.
    /// This keeps simulated resources within their host's thread and clock.
    pub const fn on_current_runtime(
        workers: NonZeroUsize,
        resident_capacity: NonZeroUsize,
    ) -> Self {
        Self {
            current_runtime: true,
            ..Self::new(workers, resident_capacity)
        }
    }
}
