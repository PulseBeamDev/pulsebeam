use std::{collections::VecDeque, num::NonZeroUsize};

use super::TrySendError;

/// Bounded storage owned by a driver. All admission and consumption require
/// exclusive access; there are no producer endpoints or wakeups.
pub struct LocalBuffer<T> {
    values: VecDeque<T>,
    capacity: NonZeroUsize,
}

impl<T> LocalBuffer<T> {
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            values: VecDeque::with_capacity(capacity.get()),
            capacity,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn is_full(&self) -> bool {
        self.values.len() == self.capacity.get()
    }

    pub fn try_push(&mut self, value: T) -> Result<(), TrySendError<T>> {
        if self.is_full() {
            return Err(TrySendError::Full(value));
        }
        self.values.push_back(value);
        Ok(())
    }

    pub fn pop(&mut self) -> Option<T> {
        self.values.pop_front()
    }
}
