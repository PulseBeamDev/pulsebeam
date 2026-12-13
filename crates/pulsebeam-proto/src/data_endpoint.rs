//! Negotiated RTP carriage on a WebRTC data channel.

pub const FABRIC_PACKET: u32 = 1;

/// Browser byte-record RTP profile. The protected SCTP path qualifies this
/// message size; it is not the SRTP plaintext limit for Lite.
pub const SCTP_RTP_PAYLOAD_TYPE: u8 = 110;
pub const SCTP_RTP_PLAINTEXT_BYTES: u16 = 1_058;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SctpRtpScope {
    pub ssrc: core::num::NonZeroU32,
    pub payload_type: u8,
    pub plaintext_bytes: u16,
}
