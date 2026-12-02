//! Observation and bounded waiting across real SDK test callbacks.

mod signals;
pub use signals::{CallbackFlag, CallbackPhase};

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

    /// Transfer ownership to an SDK callback API that accepts an `Arc`.
    #[allow(
        clippy::disallowed_types,
        reason = "SDK callback APIs accept standard shared ownership"
    )]
    pub fn into_arc(self) -> std::sync::Arc<T> {
        self.0
    }

    /// Observe SDK provider retention without keeping the provider alive.
    #[allow(
        clippy::disallowed_types,
        reason = "check the SDK's actual shared provider lifetime"
    )]
    pub fn downgrade(&self) -> std::sync::Weak<T> {
        std::sync::Arc::downgrade(&self.0)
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
    #[allow(
        clippy::disallowed_types,
        reason = "fixture identifiers may need a process-wide independent counter"
    )]
    pub const fn new(value: usize) -> Self {
        Self(std::sync::atomic::AtomicUsize::new(value))
    }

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

/// An independent native callback value, not part of a coherent snapshot.
#[derive(Default)]
#[allow(
    clippy::disallowed_types,
    reason = "publishing one native callback value must not serialize the work under test"
)]
pub struct CallbackU32(std::sync::atomic::AtomicU32);

impl CallbackU32 {
    pub fn set(&self, value: u32, order: Ordering) {
        self.0.store(value, order);
    }

    pub fn get(&self, order: Ordering) -> u32 {
        self.0.load(order)
    }
}

/// A one-shot claim that never waits for the claimant to finish.
#[derive(Default)]
#[allow(
    clippy::disallowed_types,
    reason = "only the first native callback initiates the request without blocking others"
)]
pub struct CallbackOnce(std::sync::atomic::AtomicBool);

impl CallbackOnce {
    pub fn claim(&self, order: Ordering) -> bool {
        !self.0.swap(true, order)
    }
}

/// Wait one native polling interval in a driver loop that keeps its own deadline.
pub fn pause_for_native_callback() {
    pause_for_native_progress(Duration::from_millis(1));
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
        pause_for_native_progress(remaining.min(Duration::from_millis(1)));
    }
}

/// Give a native SDK thread or local fixture process time to advance.
#[allow(
    clippy::disallowed_methods,
    reason = "external native threads and processes progress independently of virtual time"
)]
pub fn pause_for_native_progress(duration: Duration) {
    std::thread::sleep(duration);
}
