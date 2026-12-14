//! Shared-state exception, crate-wide: Shared codec and protocol helpers, used from both sides of the wire.
//! The thread-per-core restriction in `crates/pulsebeam/docs/thread-per-core.md` applies to the
//! `pulsebeam` SFU crate.
#![allow(clippy::disallowed_types)]
#![cfg_attr(
    test,
    allow(
        clippy::unreachable,
        clippy::string_slice,
        clippy::disallowed_methods,
        clippy::float_cmp,
        clippy::arithmetic_side_effects,
    )
)]

#[cfg(not(target_arch = "wasm32"))]
pub mod auth;
pub mod dd;
pub use pulsebeam_auth::{disclosure, grants};
pub mod fabric;
pub mod framing;
pub mod h264;
#[cfg(not(target_arch = "wasm32"))]
pub mod identity;
pub mod media;
#[cfg(not(target_arch = "wasm32"))]
pub mod net;
/// Transport-independent RTP and compound RTCP wire views.
#[cfg_attr(test, allow(clippy::indexing_slicing, clippy::unwrap_used))]
pub mod packet;
pub mod rtcp;
pub mod rtp_nack;
pub mod rtp_serial;
pub mod rtp_window;
pub mod rtp_wire;
pub mod simulcast;
pub mod vla;

pub mod prelude {
    #[cfg(not(target_arch = "wasm32"))]
    pub use super::net::AsyncHttpClient;
    pub use super::simulcast::LayerQuality;
}
