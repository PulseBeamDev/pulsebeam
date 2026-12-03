use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{
    net::{self, ListenerReceive, OwnedUdpDatagram, RecvPacketBatch},
    rt::{UdpIngress, UdpPort},
    time::Instant,
};

use crate::{
    ice_aliases::{Addressed as IceIngress, IceAliases},
    quic_routes::{QuicRoutes, Routed},
};

use super::{
    router::IngressTransport,
    worker::{LinkTransport, ShardFrame},
};

pub(crate) enum SocketPacket {
    Rtc(IceIngress, RecvPacketBatch),
    Native(Routed, OwnedUdpDatagram),
}

pub(crate) struct SocketInbox {
    pub port: UdpPort,
    pub remote_udp:
        Option<pulsebeam_runtime::rt::RemoteUdpPort<crate::participant::batcher::Handoff>>,
    #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
    pub service: usize,
    pub receiver: mailbox::Receiver<SocketPacket>,
}

pub(crate) struct Classifier {
    routes: Option<QuicRoutes>,
    aliases: IceAliases,
    output: mailbox::Sender<SocketPacket>,
    router: LinkTransport,
    rtc: Vec<RecvPacketBatch>,
}

impl Classifier {
    pub(crate) fn new(
        routes: Option<QuicRoutes>,
        aliases: IceAliases,
        output: mailbox::Sender<SocketPacket>,
        router: LinkTransport,
    ) -> Self {
        Self {
            routes,
            aliases,
            output,
            router,
            rtc: Vec::with_capacity(net::BATCH_SIZE),
        }
    }

    #[cfg(test)]
    pub(super) fn publish(&self, packet: SocketPacket) {
        publish(&self.router, &self.output, packet);
    }

    fn flush_rtc(&mut self, target: Option<IceIngress>) -> usize {
        let Some(target) = target else {
            debug_assert!(self.rtc.is_empty());
            return 0;
        };
        let count = self.rtc.len();
        for batch in self.rtc.drain(..) {
            publish(&self.router, &self.output, SocketPacket::Rtc(target, batch));
        }
        count
    }
}

fn publish(router: &LinkTransport, output: &mailbox::Sender<SocketPacket>, packet: SocketPacket) {
    let source_shard = router.shard_id;
    match packet {
        SocketPacket::Rtc(target, batch) if target.receiver != source_shard => {
            router.send_frame(
                target.receiver,
                ShardFrame::Ingress {
                    batch,
                    target,
                    source_shard,
                },
            );
        }
        SocketPacket::Native(target, datagram) if target.shard() != source_shard => {
            router.send_frame(target.shard(), ShardFrame::QuicIngress { target, datagram });
        }
        packet => {
            let _ = output.try_send(packet);
        }
    }
}

impl UdpIngress for Classifier {
    fn receive(&mut self, batch: ListenerReceive<'_>) {
        use super::worker::SHARD_UDP_BATCH_BUDGET;

        let now = Instant::now();
        let mode = batch.mode();
        let mut rtc_remaining = SHARD_UDP_BATCH_BUDGET;
        let mut native_remaining = SHARD_UDP_BATCH_BUDGET;
        let mut buffered = None;
        for datagram in batch.datagrams() {
            let rtc_available = self.rtc.len() < rtc_remaining;
            if !rtc_available && native_remaining == 0 {
                break;
            }
            #[cfg(feature = "sim")]
            crate::sim_metrics::record_routing_work("stun_sniffs", 1);
            let Some(destination) = classify_udp(
                datagram.payload,
                |payload| {
                    if !rtc_available {
                        return Err(());
                    }
                    #[cfg(feature = "sim")]
                    crate::sim_metrics::record_routing_work("stun_parses", 1);
                    self.aliases.resolve_addressed(0, 0, payload)
                },
                |payload| {
                    (native_remaining != 0).then_some(())?;
                    self.routes.as_ref()?.resolve(payload, now)
                },
            ) else {
                continue;
            };
            let (target, mode) = match destination {
                UdpDestination::Quic(target) => {
                    native_remaining = native_remaining.saturating_sub(1);
                    publish(
                        &self.router,
                        &self.output,
                        SocketPacket::Native(target, OwnedUdpDatagram::new(datagram)),
                    );
                    continue;
                }
                UdpDestination::Ice(Some(target)) => (Some(target), net::UdpMode::Scalar),
                UdpDestination::Ice(None) => (
                    self.aliases
                        .resolve_addressed_tuple(datagram.source, datagram.destination),
                    net::UdpMode::Scalar,
                ),
                UdpDestination::Rtc if rtc_available => (
                    self.aliases
                        .resolve_addressed_tuple(datagram.source, datagram.destination),
                    mode,
                ),
                UdpDestination::Rtc => continue,
            };
            let Some(target) = target else { continue };
            if buffered != Some(target) {
                rtc_remaining = rtc_remaining.saturating_sub(self.flush_rtc(buffered));
                buffered = Some(target);
            }
            net::append_udp(&mut self.rtc, mode, datagram);
        }
        self.flush_rtc(buffered);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum UdpDestination {
    Rtc,
    Ice(Option<IceIngress>),
    Quic(Routed),
}

pub(super) fn classify_udp(
    packet: &[u8],
    resolve_ice: impl FnOnce(&[u8]) -> Result<Option<IceIngress>, ()>,
    resolve_quic: impl FnOnce(&[u8]) -> Option<Routed>,
) -> Option<UdpDestination> {
    use pulsebeam_transport::{PacketKind, classify};
    // This server is an ICE endpoint, not a TURN client. A relay forwards
    // the unwrapped peer datagram here, not a ChannelData response.
    match classify(packet, false) {
        PacketKind::Stun if pulsebeam_steer::stun::is_stun(packet) => {
            resolve_ice(packet).ok().map(UdpDestination::Ice)
        }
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
