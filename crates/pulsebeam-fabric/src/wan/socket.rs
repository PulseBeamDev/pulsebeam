//! Physical WAN datagram submission. Link retains the protected packet until UDP accepts it.

use std::{io, net::SocketAddr, num::NonZeroU16};

use pulsebeam_core::fabric::wan::Window;
use pulsebeam_link::wan::{self, Driver, Prepared, SocketOutcome, Submission};
use pulsebeam_runtime::net::{self, BindOptions, SendDatagram, SendReport, SendStop, UdpSocket};

use super::codec::FabricWanCodec;

pub async fn bind_socket(address: SocketAddr) -> io::Result<UdpSocket> {
    let mut options = BindOptions::new(address);
    options.max_datagram_bytes = wan::MAX_DATAGRAM_BYTES;
    options.receive_ecn = true;
    options.nonfragmenting_max_datagram_bytes = u16::try_from(wan::MAX_DATAGRAM_BYTES)
        .ok()
        .and_then(NonZeroU16::new);
    net::bind_directed_udp_socket(options).await?.activate()
}

pub fn send(
    socket: &mut UdpSocket,
    destination: SocketAddr,
    payload: &[u8],
    ect0: bool,
) -> SocketOutcome {
    let report = if ect0 {
        socket.try_send_ect0(destination, payload)
    } else {
        socket.try_send_batch(&[SendDatagram {
            destination,
            payload,
            gso_segment_size: None,
        }])
    };
    socket_outcome(report, payload.len(), ect0)
}

pub fn submit(
    driver: &mut Driver<FabricWanCodec, Window>,
    socket: &mut UdpSocket,
    now: std::time::Instant,
    prepared: Prepared,
    reserve_bytes: usize,
) -> Submission {
    let ect0 = socket.supports_ect0() && driver.ecn_marking_allowed();
    driver.submit_with_reserve(now, prepared, reserve_bytes, &mut |destination, bytes| {
        send(socket, destination, bytes, ect0)
    })
}

fn socket_outcome(report: SendReport, bytes: usize, ect0: bool) -> SocketOutcome {
    match (report.accepted, report.stop) {
        (1, _) if ect0 => SocketOutcome::AcceptedEct0 { bytes },
        (1, _) => SocketOutcome::Accepted { bytes },
        (0, Some(SendStop::Blocked)) => SocketOutcome::WouldBlock,
        (0, Some(stop)) if stop.is_path_mtu_error() => SocketOutcome::Mtu,
        (0, Some(SendStop::Error(_))) => SocketOutcome::Failed,
        _ => SocketOutcome::Unknown,
    }
}
