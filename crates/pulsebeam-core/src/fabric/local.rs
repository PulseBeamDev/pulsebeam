//! Local queue envelope. The owning worker provides its monotonic instant type.
use super::{
    OwnedPacket, Profile,
    canonical::{Dependencies, Selection},
};
use std::time::{Duration, Instant};
pub const MAX_AGE: Duration = Duration::from_millis(120);
pub const LOCAL_POSITIONS: u16 = 64;
pub const MAX_REPAIR_LIFETIME: std::time::Duration = std::time::Duration::from_secs(2);

#[allow(
    clippy::disallowed_types,
    reason = "one immutable primary shared across all outputs"
)]
pub type SharedPacket<T> = std::sync::Arc<Packet<T>>;

#[derive(Clone, Debug)]
pub struct Packet<T> {
    pub image: OwnedPacket,
    pub position: u64,
    pub arrival: T,
    remote: bool,
}

impl<T: Copy + Ord + Into<Instant> + From<Instant>> Packet<T> {
    pub fn local(image: OwnedPacket, position: u64, arrival: T) -> Self {
        Self {
            image,
            position,
            arrival,
            remote: false,
        }
    }

    pub fn member(image: OwnedPacket, position: u64, arrival: T) -> Self {
        Self {
            image,
            position,
            arrival,
            remote: true,
        }
    }
    pub fn remote(&self) -> bool {
        self.remote
    }

    pub fn selection(&self) -> Option<Selection> {
        self.image.dependencies().ok().map(Dependencies::selection)
    }

    pub fn deadline(&self, age: std::time::Duration) -> Option<T> {
        self.arrival.into().checked_add(age).map(T::from)
    }
    // A missing primary can outlive the queue residence of the packet exposing it.
    pub fn repair_deadline(&self) -> Option<T> {
        self.deadline(MAX_REPAIR_LIFETIME)
    }

    pub fn live_deadline(&self) -> Option<T> {
        self.deadline(MAX_AGE)
    }

    // Queue residence ends at admission. An admitted message can span many
    // pacing turns, but cannot outlive its first fragment's repair window.
    pub fn assembly_deadline(&self) -> Option<T> {
        self.deadline(self.assembly_budget())
    }

    pub fn assembly_budget(&self) -> std::time::Duration {
        if self.image.header().profile == Profile::Opaque
            && self
                .image
                .extensions()
                .any(|ext| ext.kind == super::ExtensionKind::DependencyDescriptor)
        {
            MAX_REPAIR_LIFETIME
        } else {
            MAX_AGE
        }
    }

    pub fn usable(&self, now: T) -> bool {
        now >= self.arrival
            && self
                .assembly_deadline()
                .is_some_and(|expires| now < expires)
    }

    pub fn live(&self, now: T) -> bool {
        now >= self.arrival && self.live_deadline().is_some_and(|expires| now < expires)
    }
}
