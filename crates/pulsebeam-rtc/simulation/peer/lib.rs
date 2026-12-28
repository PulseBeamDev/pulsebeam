//! Test-only WebRTC peers for controlled networks and loopback witnesses.
#![forbid(unsafe_code)]
pub use agent_core;
mod http_client;
pub use http_client::{AsyncHttpClient, HttpRequest, HttpResult};
#[expect(
    clippy::disallowed_types,
    reason = "loopback tests share agent-core command handles and lease signals with threaded libwebrtc callbacks; the driver alone owns the peer"
)]
mod driver;
pub mod media;
mod observation_types;
#[expect(
    clippy::disallowed_types,
    reason = "test tasks retain independent observation cursors across reconnect and publication retirement"
)]
pub mod observations;
mod packet_diagnostics;
mod peer;
mod receiver;
mod source;

pub use driver::*;
pub use observation_types::*;
pub use packet_diagnostics::capture_webrtc_transport;
