#![forbid(unsafe_code)]

//! Bounded ownership control over independently authenticated streams.

mod control;
pub use control::{CONTROL_FRAME_BYTES, PeerControl, StreamControl, StreamInbound, StreamOutbound};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError {
    Capacity,
    Closed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct LinkTime(pub u64);

impl LinkTime {
    pub const fn from_nanos(ticks: u64) -> Self {
        Self(ticks)
    }
    pub const fn as_nanos(self) -> u64 {
        self.0
    }
}

#[allow(
    clippy::disallowed_types,
    reason = "one shared fence per installation; packet paths only read existing handles"
)]
mod lifecycle {
    pub(super) use std::sync::Arc;
    pub(super) use std::sync::atomic::Ordering;
    pub(super) type Shared<T> = Arc<T>;
    pub(super) type Fence = std::sync::atomic::AtomicU64;
}
use lifecycle::{Fence, Ordering, Shared};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendErrorKind {
    Full,
    Closed,
    TooLarge,
}
