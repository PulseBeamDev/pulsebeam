pub(crate) mod api;
pub(crate) mod controller;
pub(crate) mod core;
mod egress;
#[cfg(test)]
pub(crate) mod fixture;
pub(crate) mod lifecycle;
mod negotiator;
pub(crate) mod placement;
mod registry;
#[cfg(test)]
mod rtp_tests;
#[cfg(test)]
mod selector_tests;
pub(crate) mod topology;
pub(crate) mod ufrag;

pub(super) const MAX_NATIVE_SDP_BYTES: usize = 131_072;

pub(crate) use negotiator::NegotiatedResources;
#[cfg(test)]
pub(crate) use negotiator::{
    Negotiator, application_only_test_connection, application_only_test_connection_and_binding,
};
