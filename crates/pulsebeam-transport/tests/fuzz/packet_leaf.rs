// Keep the shipped leaf in a module so its parent-only API remains private.
#[path = "../../../pulsebeam-core/src/packet.rs"]
mod packet;

pub use packet::{PacketError, RtcpCompound, RtcpPacket, RtpPacket};
