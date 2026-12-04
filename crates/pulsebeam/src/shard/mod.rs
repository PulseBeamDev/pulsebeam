#![deny(clippy::manual_find, clippy::manual_flatten)]

pub(crate) mod core;
mod dirty;
pub(crate) mod events;
pub(crate) mod fabric_owner;
pub mod metrics;
pub(crate) mod participants;
pub(crate) mod quic;
pub(crate) mod recorder;
pub(crate) mod router;
mod rtc_owner;
mod rtc_sources;
pub(crate) mod socket_ingress;
mod timer;
mod updates;
pub(crate) mod worker;
pub(crate) use worker::ShardContext;
