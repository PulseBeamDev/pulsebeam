use pulsebeam_udp::{BindOptions, Mode};
use std::io;
use std::net::SocketAddr;

use super::UDP_PAYLOAD_BYTES;

#[derive(Debug, PartialEq, Eq)]
pub enum Flush {
    Empty,
    Sent,
    Blocked,
    PathMtu,
}

pub async fn bind(address: SocketAddr) -> io::Result<pulsebeam_udp::BoundUdpSocket> {
    if address.ip().is_unspecified() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "QUIC requires an explicit local address",
        ));
    }
    let mut options = BindOptions::new(address);
    options.max_datagram_bytes = usize::from(UDP_PAYLOAD_BYTES);
    if cfg!(all(target_os = "linux", not(feature = "portable-scalar"))) {
        options.nonfragmenting_max_datagram_bytes = std::num::NonZeroU16::new(UDP_PAYLOAD_BYTES);
        options.receive_ecn = true;
    } else {
        // Without ancillary data or a DF option, leave fragmentation policy
        // to the OS. The QUIC owner never probes a larger size.
        options.mode = Mode::Scalar;
    }
    pulsebeam_udp::bind(options).await
}
