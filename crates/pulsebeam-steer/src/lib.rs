#![no_std]
#![doc = include_str!("../README.md")]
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
