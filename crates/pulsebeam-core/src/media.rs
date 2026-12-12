//! Portable packetization stages. Sequence here is an input cursor, never a wire identity.
pub mod descriptor;

/// Packetized RTP, with independent frame boundaries (the Opus marker is not
/// a frame end). Keep this value if the raw sender asks you to retry.
#[derive(Debug, PartialEq, Eq)]
pub struct Packet<P> {
    pub sequence: u32,
    pub timestamp: u32,
    pub marker: bool,
    pub first: bool,
    pub last: bool,
    pub payload: P,
}
