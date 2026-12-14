use std::net::SocketAddr;
use std::num::NonZeroU64;

use crate::{BindError, BindingCutoff, BindingTarget, LinkControl, wan};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NetworkId {
    owner: u64,
    serial: NonZeroU64,
}

impl NetworkId {
    /// Local association epoch. Never use it as a remote routing key.
    pub const fn epoch(self) -> u64 {
        self.serial.get()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NodeRouteKey(u32);

impl NodeRouteKey {
    pub const fn to_bytes(self) -> [u8; 4] {
        self.0.to_be_bytes()
    }

    pub const fn from_bytes(bytes: [u8; 4]) -> Self {
        Self(u32::from_be_bytes(bytes))
    }
}

#[derive(Clone)]
pub struct NetworkPeer {
    pub endpoint: SocketAddr,
    pub credential: wan::LocalIdentity,
    pub expected_peer: wan::Fingerprint,
    pub role: wan::Role,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError {
    Capacity,
    Security,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecError {
    Malformed,
    TooLarge,
}

impl<P> LinkControl<P> {
    pub fn reserve_network_id(&mut self) -> Result<NetworkId, LinkError> {
        let serial = self
            .next_network
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(LinkError::Capacity)?;
        self.next_network = serial.get();
        Ok(NetworkId {
            owner: self.owner,
            serial,
        })
    }

    pub fn reserve_wan_binding(&mut self, peer: NetworkId) -> Result<BindingCutoff, BindError> {
        if peer.owner != self.owner {
            return Err(BindError::Closed);
        }
        let binding = self.allocate_binding(BindingTarget::Peer(peer))?;
        Ok(BindingCutoff {
            table: self.table.clone(),
            binding,
        })
    }

    pub fn close_network(&mut self, peer: NetworkId) {
        self.retire(BindingTarget::Peer(peer));
    }
}
