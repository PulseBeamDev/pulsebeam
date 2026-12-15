pub(crate) mod api;
pub(crate) mod controller;
pub(crate) mod core;
mod egress;
pub(crate) mod lifecycle;
mod link;
pub(crate) mod native;
mod negotiator;
mod permissions;
pub(crate) mod placement;
mod registry;
pub(crate) mod rtp;
pub(crate) mod sdp;
pub(crate) mod topology;
pub(crate) mod ufrag;

pub(super) const MAX_NATIVE_SDP_BYTES: usize = 131_072;

pub(crate) use negotiator::{NegotiatedMedia, NegotiatedResources};
#[cfg(test)]
pub(crate) use negotiator::{
    Negotiator, application_only_test_connection, application_only_test_connection_and_binding,
};
