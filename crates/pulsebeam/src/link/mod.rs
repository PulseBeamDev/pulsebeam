//! Provisioned peer sockets and trusted regional media operations.

mod control;
pub(crate) mod fabric_codec;
pub use control::Control;
pub(crate) mod wan_host;

pub(crate) const PEERS: usize = 64;
