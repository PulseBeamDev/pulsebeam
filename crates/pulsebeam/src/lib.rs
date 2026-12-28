#![cfg_attr(not(test), forbid(unsafe_code))]
#![cfg_attr(
    test,
    allow(
        clippy::unreachable,
        clippy::string_slice,
        clippy::disallowed_types,
        clippy::disallowed_methods,
        clippy::float_cmp,
        clippy::arithmetic_side_effects,
    )
)]

//! Pinned socket owners exchange bounded inputs and write receipts with movable
//! endpoint services. Publication services own fanout independently of placement.
//!
//! Review shared-state primitives and blocking calls against the dataplane
//! ownership contract in `design/service-ownership.md` at the repository root and `clippy.toml`.

#[cfg(not(target_os = "linux"))]
compile_error!(
    "pulsebeam server currently requires Linux. Portable crates (protocol, core, \
     simulator) build elsewhere; the server binary does not."
);

mod bitrate;
mod clock;
pub mod cluster;
mod control;
pub mod entity;
mod fabric;
mod ice_tcp;
use pulsebeam_steer::{SocketBinding, SocketId};
pub(crate) mod keys;
pub mod link;
pub(crate) mod log;
use pulsebeam_endpoint::client::media;
pub mod node;
mod participant;
mod rtp;
#[cfg(feature = "sim")]
pub mod sim_metrics;
mod socket;
mod track;

#[cfg(all(test, feature = "transport-conformance"))]
#[path = "../../pulsebeam-rtc/tests/support/mod.rs"]
mod stock_rtc;

#[cfg(test)]
#[ctor::ctor(unsafe)]
fn init() {
    assert!(
        pulsebeam_rtc::init_ice_entropy(),
        "install entropy before test peers"
    );
    let subscriber = tracing_subscriber::fmt().with_test_writer();
    #[cfg(feature = "transport-conformance")]
    let subscriber = subscriber.with_env_filter(concat!(
        "warn,pulsebeam::node=info,pulsebeam::ice_tcp=debug,",
        "pulsebeam::participant::core::native_data=debug,",
        "pulsebeam::participant::direct_rtp::selected=debug",
    ));
    #[cfg(not(feature = "transport-conformance"))]
    let subscriber = subscriber.with_max_level(tracing::Level::DEBUG);
    let _ = subscriber.try_init();
}
