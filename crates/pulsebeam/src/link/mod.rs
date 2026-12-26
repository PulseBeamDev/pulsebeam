//! Provisioned peer sockets and trusted regional media operations.

mod control;
pub use control::Control;

pub(crate) const PEERS: usize = 64;
