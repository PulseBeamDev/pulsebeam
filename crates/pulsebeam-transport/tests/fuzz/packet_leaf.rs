// Keep the shipped leaf in a module so its parent-only API remains private.
#[path = "../../src/dtls_srtp/packet.rs"]
mod packet;

pub use packet::{PacketError, RtcpCompound, RtcpPacket, RtpPacket};
