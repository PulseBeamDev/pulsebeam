//! Negotiated RTP carriage on a WebRTC data channel.

/// Browser byte-record RTP profile. The protected SCTP path qualifies this
/// message size; it is not the SRTP plaintext limit for Lite.
pub const SCTP_RTP_PAYLOAD_TYPE: u8 = 110;
pub const SCTP_DD_ID: u8 = 1;
pub const SCTP_ACT_ID: u8 = 2;
pub const SCTP_RTP_PLAINTEXT_BYTES: u16 = 1_058;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SctpRtpScope {
    pub stream_id: u16,
    pub ssrc: core::num::NonZeroU32,
    pub rtcp_sender: core::num::NonZeroU32,
    pub payload_type: u8,
    pub plaintext_bytes: u16,
}
