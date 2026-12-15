use super::{ChannelPacket, PrimaryRtp, RTP_HEADER_BYTES};

pub const SCTP_RESOURCE_CHANNEL: u16 = 1;
pub const SCTP_RESOURCE_LABEL: &str = "v1/sys/resource";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResourceSender {
    Client,
    Edge,
}

/// One complete control payload in one RTP packet on the authenticated SCTP
/// channel. Only the matching direction's primary is accepted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SctpResourceRtp(PrimaryRtp);

impl SctpResourceRtp {
    pub fn new(sender: ResourceSender, max_payload_bytes: usize) -> Option<Self> {
        let ssrc = match sender {
            ResourceSender::Client => 1,
            ResourceSender::Edge => 2,
        };
        let wire_bytes = u16::try_from(max_payload_bytes.checked_add(RTP_HEADER_BYTES)?).ok()?;
        Some(Self(PrimaryRtp::new(ssrc, 111, wire_bytes)?))
    }

    pub fn opposite(self) -> Self {
        Self(PrimaryRtp {
            ssrc: if self.0.ssrc == 1 { 2 } else { 1 },
            ..self.0
        })
    }

    pub fn wire_budget(self) -> usize {
        self.0.wire_budget()
    }

    pub fn packet(self, sequence: u16, timestamp: u32, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.is_empty() || payload.len() > self.0.payload_budget() {
            return None;
        }
        let mut packet = Vec::with_capacity(payload.len().checked_add(RTP_HEADER_BYTES)?);
        self.0
            .write(
                ChannelPacket {
                    sequence,
                    timestamp,
                    marker: true,
                    payload,
                    ..Default::default()
                },
                &mut packet,
            )
            .then_some(packet)
    }

    pub fn payload(self, bytes: &[u8]) -> Option<&[u8]> {
        let packet = self.0.parse(bytes).ok()?;
        (packet.marker
            && packet.payload.len().checked_add(RTP_HEADER_BYTES) == Some(bytes.len())
            && !packet.payload.is_empty())
        .then_some(packet.payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_direction_and_bounded_unpadded_packet() {
        let client = SctpResourceRtp::new(ResourceSender::Client, 1024).unwrap();
        let edge = SctpResourceRtp::new(ResourceSender::Edge, 1024).unwrap();
        assert_eq!(client.opposite(), edge);
        assert_eq!(edge.opposite(), client);
        let body = [0x42; 1024];
        let packet = client.packet(u16::MAX, 1, &body).unwrap();
        assert_eq!(packet.len(), 1036);
        assert_eq!(client.payload(&packet), Some(body.as_slice()));
        assert!(edge.payload(&packet).is_none());
        assert!(client.packet(0, 2, &[0; 1025]).is_none());
        assert!(client.packet(0, 2, &[]).is_none());

        let mut packet = edge.packet(0, 2, &[42]).unwrap();
        assert_eq!(edge.payload(&packet), Some([42].as_slice()));
        let [first, ..] = packet.as_mut_slice() else {
            panic!()
        };
        *first |= 0x20;
        packet.push(1);
        assert!(edge.payload(&packet).is_none());
    }
}
