//! Provisioned peer sockets and trusted regional media operations.

mod control;
pub use control::Control;
pub(crate) mod wan_host;

pub(crate) const PEERS: usize = 64;
