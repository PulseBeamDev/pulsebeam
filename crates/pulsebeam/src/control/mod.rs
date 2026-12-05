pub mod api;
pub mod controller;
pub(crate) mod core;
mod egress;
mod fabric_bindings;
mod fabric_interests;
mod fabric_workers;
pub(crate) mod lifecycle;
mod link;
pub(crate) mod native;
mod negotiator;
pub(crate) mod peer_io;
mod permissions;
pub(crate) mod placement;
mod registry;
mod router;
pub(crate) mod rtp;
pub(crate) mod sdp;
pub(crate) mod stats_aggregator;
pub mod steering;
pub(crate) mod topology;
pub mod ufrag;

const MAX_ACTIVE_PEER_LANES: usize = 64;

pub(super) const MAX_NATIVE_SDP_BYTES: usize = 131_072;

pub use negotiator::MAX_SEND_AUDIO_SLOTS;
pub(crate) use negotiator::{NegotiatedMedia, NegotiatedResources};
#[cfg(test)]
pub(crate) use negotiator::{
    Negotiator, application_only_test_connection, application_only_test_connection_and_binding,
};
