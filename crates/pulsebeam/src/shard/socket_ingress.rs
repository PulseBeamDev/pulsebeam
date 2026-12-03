use pulsebeam_runtime::{
    net::{self, RecvPacketBatch},
    rt::ManagedIo,
    time::Instant,
};
use pulsebeam_udp::ReceivedDatagram;

use crate::quic_routes::{QuicRoutes, Target};

pub(super) fn receive(
    io: &mut ManagedIo,
    routes: Option<&QuicRoutes>,
    now: Instant,
    rtc: &mut Vec<RecvPacketBatch>,
    native_budget: usize,
    mut native: impl FnMut(Target, ReceivedDatagram<'_>),
) -> bool {
    let Ok(Some(batch)) = io.receive_udp() else {
        return false;
    };
    let mode = batch.mode();
    let mut remaining = native_budget;
    for (destination, datagram) in
        batch.classify(|payload| classify_udp(payload, |payload| routes?.resolve(payload, now)))
    {
        match destination {
            UdpDestination::Rtc => net::append_udp(rtc, mode, datagram),
            // A STUN request may name a different owner than another packet
            // on the same tuple, even when their wire lengths match.
            UdpDestination::Ice => net::append_udp(rtc, net::UdpMode::Scalar, datagram),
            UdpDestination::Quic(target) if remaining != 0 => {
                remaining = remaining.saturating_sub(1);
                native(target, datagram);
            }
            UdpDestination::Quic(_) => {}
        }
    }
    remaining == 0
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum UdpDestination {
    Rtc,
    Ice,
    Quic(Target),
}

pub(super) fn classify_udp(
    packet: &[u8],
    resolve_quic: impl FnOnce(&[u8]) -> Option<Target>,
) -> Option<UdpDestination> {
    use pulsebeam_transport::{PacketKind, classify};
    // This server is an ICE endpoint, not a TURN client. A relay forwards
    // the unwrapped peer datagram here, not a ChannelData response.
    match classify(packet, false) {
        PacketKind::Stun if pulsebeam_steer::stun::is_stun(packet) => Some(UdpDestination::Ice),
        PacketKind::Dtls if packet.len() >= 13 => Some(UdpDestination::Rtc),
        PacketKind::RtpRtcp
            if pulsebeam_transport::dtls_srtp::Transport::classify(packet).is_some() =>
        {
            Some(UdpDestination::Rtc)
        }
        PacketKind::Quic => resolve_quic(packet).map(UdpDestination::Quic),
        _ => None,
    }
}
