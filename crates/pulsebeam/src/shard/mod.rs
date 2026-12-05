#![deny(clippy::manual_find, clippy::manual_flatten)]

pub(crate) mod core;
mod dirty;
pub(crate) mod events;
pub(crate) mod fabric_owner;
pub(crate) mod feedback;
pub(crate) mod metrics;
pub(crate) mod participants;
pub(crate) mod quic;
pub(crate) mod recorder;
pub(crate) mod router;
pub(crate) mod rtc_install;
#[cfg(test)]
mod timer;
mod updates;
pub(crate) mod worker;
