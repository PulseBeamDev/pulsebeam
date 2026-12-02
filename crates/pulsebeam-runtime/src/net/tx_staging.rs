use std::num::NonZeroUsize;

use crate::collections::{LocalBuffer, TrySendError};

/// Logical output accepted by an exclusive driver. Neither staging nor taking
/// an output reports physical submission or successful delivery.
pub struct TxStaging<T>(LocalBuffer<T>);

impl<T> TxStaging<T> {
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self(LocalBuffer::new(capacity))
    }

    /// Check consumer capacity before consuming input. An exclusive driver
    /// can act on this result without racing another producer.
    pub fn is_full(&self) -> bool {
        self.0.is_full()
    }

    pub fn try_stage(&mut self, output: T) -> Result<(), TrySendError<T>> {
        self.0.try_push(output)
    }

    /// Transfer ownership to the driver's next TX step.
    pub fn take_staged(&mut self) -> Option<T> {
        self.0.pop()
    }
}
