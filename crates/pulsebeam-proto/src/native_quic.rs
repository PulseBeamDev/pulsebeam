//! Native QUIC HTTPS bootstrap. The attach secret is sent only after pinned TLS.

use alloc::string::String;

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
    pub host: String,
    pub port: u16,
    pub valid_for_ms: u32,
    pub initial_dcid: [u8; super::NATIVE_QUIC_INITIAL_CID_BYTES],
    pub leaf_sha256: [u8; 32],
    pub attach_ticket: [u8; ATTACH_BYTES],
    pub fabric: [u8; FABRIC_OFFER_BYTES],
}
