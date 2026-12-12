use crate::records::Datagram;

pub const ALPN: &[u8] = b"pulsebeam-rt-v1";
pub const UDP_PAYLOAD_BYTES: u16 = 1200;
const MAX_V1_CID_BYTES: usize = 20;
// 1-RTT short header, maximum CID and packet number, AEAD tag, and a
// conservative DATAGRAM frame bound (one type byte and an eight-byte varint).
const DATAGRAM_OVERHEAD: usize = 1 + MAX_V1_CID_BYTES + 4 + 16 + 9;
pub const APPLICATION_DATAGRAM_BYTES: usize = (UDP_PAYLOAD_BYTES as usize) - DATAGRAM_OVERHEAD;
const CONNECTION_ID_BYTES: usize = 8;
pub(crate) const CONTROL_WINDOW: u32 = 32 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum Readiness {
    Handshaking,
    Closed,
    WrongAlpn,
    InsufficientDatagramBudget,
    Ready,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DatagramAdmission {
    Unsupported,
    Size,
    Full,
    ControlTurn,
}

fn datagram_capacity(capacity: Option<usize>) -> Result<(), DatagramAdmission> {
    match capacity {
        None => Err(DatagramAdmission::Unsupported),
        Some(size) if size < APPLICATION_DATAGRAM_BYTES => Err(DatagramAdmission::Size),
        Some(_) => Ok(()),
    }
}

#[cfg(test)]
#[test]
fn peer_datagram_capacity_is_an_admission_check_not_a_sizing_input() {
    assert_eq!(datagram_capacity(None), Err(DatagramAdmission::Unsupported));
    assert_eq!(datagram_capacity(Some(1149)), Err(DatagramAdmission::Size));
    assert_eq!(datagram_capacity(Some(1150)), Ok(()));
    assert_eq!(datagram_capacity(Some(1162)), Ok(()));
}

/// Dispatch an admitted association's DATAGRAM to the binding owner without
/// copying its bytes. A frame prefix is not proof that the binding is live.
pub enum NativeDatagram<'a> {
    Packet {
        binding: std::num::NonZeroU16,
        wire: &'a [u8],
    },
    Endpoint(Datagram<'a>),
}

/// Classify one application datagram; the caller still authorizes its binding.
pub fn decode_native_datagram<T>(
    packet: &[u8],
    receive: impl FnOnce(NativeDatagram<'_>) -> T,
) -> Result<T, crate::frame::Error> {
    if let Some(binding) = crate::records::PacketFrame::binding(packet) {
        return Ok(receive(NativeDatagram::Packet {
            binding,
            wire: packet,
        }));
    }
    Datagram::decode(packet, APPLICATION_DATAGRAM_BYTES)
        .map(|datagram| receive(NativeDatagram::Endpoint(datagram)))
}

pub mod client;
pub mod control;
pub mod framing;
pub mod server;
pub mod server_tls;
#[cfg(feature = "executor")]
pub mod socket;

pub use server_tls::ServerTls;

pub mod routing;

pub fn equal_ticket_digest(expected: &[u8; 32], received: &[u8; 32]) -> bool {
    boring::memcmp::eq(expected, received)
}
