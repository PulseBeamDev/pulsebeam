//! Native QUIC HTTPS bootstrap. The attach secret is sent only after pinned TLS.

use alloc::{string::String, vec::Vec};
use core::net::SocketAddr;

use serde::{Deserialize, Serialize};

pub const PROFILE: &str = "pulsebeam-rt-v1";
pub const ATTACH_BYTES: usize = 32;
pub const FABRIC_OFFER_BYTES: usize = 6;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    pub profile: String,
    pub fabric: [u8; FABRIC_OFFER_BYTES],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor_receipt: Option<alloc::vec::Vec<u8>>,
}

#[derive(Serialize, Deserialize)]
pub struct Bootstrap {
    pub profile: String,
    pub endpoints: Vec<SocketAddr>,
    pub valid_for_ms: u32,
    pub initial_dcid: [u8; super::NATIVE_QUIC_INITIAL_CID_BYTES],
    pub leaf_sha256: [u8; 32],
    pub attach_ticket: [u8; ATTACH_BYTES],
    pub fabric: [u8; FABRIC_OFFER_BYTES],
}

/// The RTC advertisement has at most one concrete address per family.
pub fn valid_endpoints(endpoints: &[SocketAddr]) -> bool {
    let Some(first) = endpoints.first() else {
        return false;
    };
    (endpoints.len() == 1
        || endpoints.len() == 2 && first.is_ipv4() != endpoints[1].is_ipv4())
        && first.port() != 0
        && endpoints.iter().all(|addr| {
            let ip = addr.ip();
            addr.port() == first.port()
                && !ip.is_unspecified()
                && !ip.is_multicast()
                && ip != core::net::Ipv4Addr::BROADCAST
                && !matches!(addr, SocketAddr::V6(v6) if v6.scope_id() != 0 || v6.ip().to_ipv4_mapped().is_some())
        })
}
