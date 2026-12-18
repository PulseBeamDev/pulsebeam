#![no_std]
//! Use `classify_bootstrap` to identify a candidate socket binding from a STUN
//! USERNAME. UDP and ICE-TCP check the same cluster, node and socket group.
//! A candidate does not establish a live binding or authenticate a flow.
//!
//! `steer_flow` looks up existing UDP affinity. Missing or out-of-range mappings
//! pass to userspace. Classification never creates a flow. Callers own socket
//! lifetimes, binding validation, ICE authentication, admission and eviction.
//!
//! ## Wire format
//!
//! The v0 ICE username fragment encodes 20 big-endian bytes as 32 Crockford
//! base32 characters:
//!
//! ```text
//! version (8) | cluster (16) | node (16) | socket (16) | binding serial (64) | nonce (40)
//! ```
//!
//! Cluster IDs must fit in 12 bits. Use `IceUfrag::try_new` for untrusted
//! values. The serial identifies a reservation, not a participant or worker.
//! STUN extraction uses the token before the first `:` and stays within the
//! declared message length. `FlowKey` has a 40-byte C layout and native-endian
//! map encoding.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        clippy::cast_possible_truncation,
    )
)]

#[cfg(test)]
extern crate std;

pub mod classify;
pub mod ownership;
pub mod steer;
pub mod stun;
pub mod ufrag;

pub use classify::{Bootstrap, DropReason, NodeScope, classify_bootstrap};
pub use steer::{FlowKey, FlowLookup, Verdict, steer_flow};
pub use ufrag::{IceUfrag, UfragError};

/// An index in the node's pinned socket group, independent of service placement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SocketId(u16);

impl SocketId {
    pub const fn new(index: u16) -> Self {
        Self(index)
    }
    pub const fn index(self) -> usize {
        self.0 as usize
    }
    pub const fn get(self) -> u16 {
        self.0
    }
}
impl TryFrom<usize> for SocketId {
    type Error = core::num::TryFromIntError;
    fn try_from(index: usize) -> Result<Self, Self::Error> {
        u16::try_from(index).map(Self)
    }
}
impl From<SocketId> for usize {
    fn from(socket: SocketId) -> Self {
        socket.index()
    }
}
impl core::fmt::Display for SocketId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}

/// A bootstrap hint until the socket verifies the live binding and ICE authenticates the flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SocketBinding {
    pub socket: SocketId,
    pub serial: u64,
}

impl SocketBinding {
    pub const fn new(socket: SocketId, serial: u64) -> Self {
        Self { socket, serial }
    }
}
impl core::fmt::Display for SocketBinding {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}:{}", self.socket, self.serial)
    }
}
