use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{
    net::{self, ListenerReceive, OwnedUdpDatagram, RecvPacketBatch},
    rt::{UdpIngress, UdpPort},
    time::Instant,
};

use crate::quic_routes::{QuicRoutes, Routed};

pub(crate) enum SocketPacket {
    Rtc(RecvPacketBatch),
    Native(Routed, OwnedUdpDatagram),
}

pub(crate) struct SocketInbox {
    pub port: UdpPort,
    #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
    pub service: usize,
    pub receiver: mailbox::Receiver<SocketPacket>,
}

pub(crate) struct Classifier {
    routes: Option<QuicRoutes>,
    output: mailbox::Sender<SocketPacket>,
    rtc: Vec<RecvPacketBatch>,
}

impl Classifier {
    pub(crate) fn new(routes: Option<QuicRoutes>, output: mailbox::Sender<SocketPacket>) -> Self {
        Self {
            routes,
            output,
            rtc: Vec::with_capacity(net::BATCH_SIZE),
        }
    }
}

impl UdpIngress for Classifier {
    fn receive(&mut self, batch: ListenerReceive<'_>) {
        use super::worker::SHARD_UDP_BATCH_BUDGET;

        let now = Instant::now();
        let mode = batch.mode();
        let routes = self.routes.as_ref();
        let mut native_remaining = SHARD_UDP_BATCH_BUDGET;
        for (destination, datagram) in
            batch.classify(|payload| classify_udp(payload, |payload| routes?.resolve(payload, now)))
        {
            match destination {
                UdpDestination::Rtc if self.rtc.len() < SHARD_UDP_BATCH_BUDGET => {
                    net::append_udp(&mut self.rtc, mode, datagram);
                }
                // A STUN request can name a different owner on the same tuple.
                UdpDestination::Ice if self.rtc.len() < SHARD_UDP_BATCH_BUDGET => {
                    net::append_udp(&mut self.rtc, net::UdpMode::Scalar, datagram);
                }
                UdpDestination::Quic(target) if native_remaining != 0 => {
                    native_remaining = native_remaining.saturating_sub(1);
                    let _ = self.output.try_send(SocketPacket::Native(
                        target,
                        OwnedUdpDatagram::new(datagram),
                    ));
                }
                _ => {}
            }
        }
        for packet in self.rtc.drain(..) {
            let _ = self.output.try_send(SocketPacket::Rtc(packet));
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum UdpDestination {
    Rtc,
    Ice,
    Quic(Routed),
}

pub(super) fn classify_udp(
    packet: &[u8],
    resolve_quic: impl FnOnce(&[u8]) -> Option<Routed>,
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
