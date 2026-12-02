//! Observation and bounded waiting across real SDK test callbacks.

use std::{
    ops::Deref,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

#[allow(
    clippy::disallowed_types,
    reason = "native test drivers and callbacks share one fixture identity"
)]
pub struct Shared<T>(std::sync::Arc<T>);

impl<T> Shared<T> {
    #[allow(
        clippy::disallowed_types,
        reason = "allocate one identity for the native callback fixture"
    )]
    pub fn new(value: T) -> Self {
        Self(std::sync::Arc::new(value))
    }
}

impl<T: Default> Default for Shared<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

#[derive(Default)]
#[allow(
    clippy::disallowed_types,
    reason = "native callbacks publish short, coherent test observations"
)]
pub struct CallbackState<T>(std::sync::Mutex<T>);

impl<T> CallbackState<T> {
    pub fn read<R>(&self, read: impl FnOnce(&T) -> R) -> R {
        read(&self.0.lock().expect("native callback observation poisoned"))
    }

    pub fn update<R>(&self, update: impl FnOnce(&mut T) -> R) -> R {
        update(&mut self.0.lock().expect("native callback observation poisoned"))
    }
}

/// An independent count; the previous value lets a test detect, not prevent, overlap.
#[derive(Default)]
#[allow(
    clippy::disallowed_types,
    reason = "a native callback count must not serialize the work under test"
)]
pub struct CallbackCount(std::sync::atomic::AtomicUsize);

impl CallbackCount {
    pub fn increment(&self, order: Ordering) -> usize {
        self.0.fetch_add(1, order)
    }

    pub fn decrement(&self, order: Ordering) -> usize {
        self.0.fetch_sub(1, order)
    }

    pub fn get(&self, order: Ordering) -> usize {
        self.0.load(order)
    }
}

/// Poll a real SDK callback or make driver progress without holding an observation lock.
/// This wait is for native threads, not simulated clocks or schedulers.
pub fn poll_native_until<T>(deadline: Instant, mut probe: impl FnMut() -> Option<T>) -> Option<T> {
    loop {
        if let Some(value) = probe() {
            return Some(value);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        #[allow(
            clippy::disallowed_methods,
            reason = "external native callbacks advance on real SDK threads"
        )]
        std::thread::sleep(remaining.min(Duration::from_millis(1)));
    }
}
