use super::{PacketError, RtpPacket};

#[derive(Clone, Copy)]
pub struct SequenceOctets(pub u8, pub u8);

#[derive(Clone, Copy)]
pub enum ExpectedOrder {
    Network,
    Reversed,
}

impl SequenceOctets {
    pub fn header(self) -> [u8; 12] {
        [0x80, 0, self.0, self.1, 0, 0, 0, 0, 0, 0, 0, 0]
    }
}

pub fn sequence_matches(
    packet: &RtpPacket<'_>,
    octets: SequenceOctets,
    order: ExpectedOrder,
) -> bool {
    let SequenceOctets(first, second) = octets;
    let (high, low) = match order {
        ExpectedOrder::Network => (first, second),
        ExpectedOrder::Reversed => (second, first),
    };
    packet.sequence() == ((u16::from(high) << 8) | u16::from(low))
}

pub fn truncated_header_rejected(header: &[u8; 12]) -> bool {
    matches!(RtpPacket::parse(&header[..11]), Err(PacketError::TooShort))
}
