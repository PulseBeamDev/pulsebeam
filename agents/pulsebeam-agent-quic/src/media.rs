//! Socket-free stages for producing logical RTP packets from encoded units.

use pulsebeam_core::fabric::Extension;

pub mod av1;
pub use pulsebeam_agent_core::jitter;
pub use pulsebeam_core::media::{H264, Opus, Packet, PacketBudget, PacketizeError, descriptor};
pub mod units;
pub mod vp8;
pub mod vp9;

/// Source packet coordinates. The installed publication supplies the SSRC,
/// payload type and codec profile.
pub struct SendPacket<'a> {
    /// Extended RTP sequence; its low 16 bits are the RTP sequence number.
    pub sequence: u32,
    pub timestamp: u32,
    pub marker: bool,
    /// Semantic extensions, not SDP numeric IDs. Unnegotiated advisory
    /// metadata may be omitted; unnegotiated dependency/timing facts fail.
    pub extensions: &'a [Extension<'a>],
    pub payload: &'a [u8],
}

impl<'a> SendPacket<'a> {
    pub fn new(packet: &'a Packet<impl AsRef<[u8]>>, extensions: &'a [Extension<'a>]) -> Self {
        Self {
            sequence: packet.sequence,
            timestamp: packet.timestamp,
            marker: packet.marker,
            extensions,
            payload: packet.payload.as_ref(),
        }
    }
}
