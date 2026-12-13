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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    Reliable,
    Unreliable,
    Latest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    delivery: Delivery,
    sctp_rtp: Option<SctpRtpScope>,
}

impl Format {
    pub fn negotiate(packet_format: u32, delivery: Delivery) -> Option<Self> {
        (packet_format == FABRIC_PACKET).then_some(Self {
            delivery,
            sctp_rtp: None,
        })
    }

    pub(crate) fn with_sctp_rtp(mut self, scope: SctpRtpScope) -> Self {
        self.sctp_rtp = Some(scope);
        self
    }

    pub const fn sctp_rtp(self) -> Option<SctpRtpScope> {
        self.sctp_rtp
    }

    pub const fn delivery(self) -> Delivery {
        self.delivery
    }
}
