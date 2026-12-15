#![forbid(unsafe_code)]

//! Authenticated peer control, WAN media and binding lifetimes.

use std::collections::HashMap;

mod control;
mod network;
pub mod wan;
pub use control::{CONTROL_FRAME_BYTES, PeerControl, StreamControl, StreamInbound, StreamOutbound};
pub use network::{CodecError, LinkError, NetworkId, NetworkPeer, NodeRouteKey};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceiveTime {
    pub monotonic: LinkTime,
    pub wall: Option<std::time::SystemTime>,
}

#[allow(
    clippy::disallowed_types,
    reason = "one shared fence per installation; packet paths only read existing handles"
)]
mod lifecycle {
    pub(super) use std::sync::Arc;
    pub(super) use std::sync::atomic::Ordering;
    pub(super) type Live = std::sync::atomic::AtomicBool;
    pub(super) type Shared<T> = Arc<T>;
    pub(super) type Fence = std::sync::atomic::AtomicU64;
}
use lifecycle::{Fence, Ordering, Shared};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindError {
    Closed,
    Capacity,
    UnsupportedProfile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendErrorKind {
    Full,
    Closed,
    NotReady,
    TooLarge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FabricIngress {
    pub association: NetworkId,
    pub key: NodeRouteKey,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BindingId {
    peer: NetworkId,
    serial: u64,
}

#[derive(Clone, Debug)]
pub struct BindingCutoff {
    binding: BindingId,
    live: Shared<lifecycle::Live>,
}

impl BindingCutoff {
    pub fn id(&self) -> BindingId {
        self.binding
    }

    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    pub fn fence(&self) {
        self.live.store(false, Ordering::Release);
    }
}

// A host can fence early. Removing the owning record also fences every
// outstanding image, including when the whole control plane is dropped.
struct Installation(BindingCutoff);

impl Drop for Installation {
    fn drop(&mut self) {
        self.0.fence();
    }
}

pub struct LinkControl {
    owner: u64,
    next_network: u64,
    next_binding: u64,
    bindings: HashMap<BindingId, Installation>,
}

impl LinkControl {
    pub fn new() -> Result<Self, BindError> {
        static NEXT_OWNER: Fence = Fence::new(1);
        let owner = NEXT_OWNER
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map_err(|_| BindError::Capacity)?;
        Ok(Self {
            owner,
            next_network: 0,
            next_binding: 0,
            bindings: HashMap::new(),
        })
    }

    pub fn reserve_wan_binding(&mut self, peer: NetworkId) -> Result<BindingCutoff, BindError> {
        const MAX_BINDINGS: usize = 65_536;
        if peer.owner != self.owner {
            return Err(BindError::Closed);
        }
        if self.bindings.len() >= MAX_BINDINGS {
            return Err(BindError::Capacity);
        }
        let serial = self
            .next_binding
            .checked_add(1)
            .ok_or(BindError::Capacity)?;
        self.next_binding = serial;
        let cutoff = BindingCutoff {
            binding: BindingId { peer, serial },
            live: Shared::new(lifecycle::Live::new(true)),
        };
        self.bindings
            .insert(cutoff.id(), Installation(cutoff.clone()));
        Ok(cutoff)
    }

    pub fn unbind(&mut self, binding: BindingId) {
        self.bindings.remove(&binding);
    }

    pub fn close_network(&mut self, peer: NetworkId) {
        self.bindings.retain(|binding, _| binding.peer != peer);
    }
}

#[cfg(test)]
mod tests;
