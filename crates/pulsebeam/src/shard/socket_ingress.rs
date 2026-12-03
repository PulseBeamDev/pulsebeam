use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{
    net::{self, ListenerReceive, OwnedUdpDatagram, RecvPacketBatch},
    rt::{UdpIngress, UdpPort},
    time::Instant,
};

use crate::{
    ice_aliases::{IceAliases, Target as IceTarget},
    quic_routes::{QuicRoutes, Routed},
};

use super::{
    router::IngressTransport,
    worker::{LinkTransport, ShardFrame},
};

pub(crate) enum SocketPacket {
    Rtc(RecvPacketBatch),
    Ice(IceTarget, RecvPacketBatch),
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

    pub(super) fn publish(&self, packet: SocketPacket) {
        let source_shard = self.router.shard_id;
        match packet {
            SocketPacket::Ice(target, batch) if target.address.shard() != source_shard => {
                let destination = target.address.shard();
                self.router.send_frame(
                    destination,
                    ShardFrame::Ingress {
                        batch,
                        address: target.address,
                        connection: Some(target.connection),
                        source_shard,
                    },
                );
            }
            SocketPacket::Native(target, datagram) if target.shard() != source_shard => {
                self.router
                    .send_frame(target.shard(), ShardFrame::QuicIngress { target, datagram });
            }
            packet => {
                let _ = self.output.try_send(packet);
            }
        }
    }
}

impl UdpIngress for Classifier {
    fn receive(&mut self, batch: ListenerReceive<'_>) {
        use super::worker::SHARD_UDP_BATCH_BUDGET;

        let now = Instant::now();
        let mode = batch.mode();
        let routes = self.routes.as_ref();
        let mut rtc_remaining = SHARD_UDP_BATCH_BUDGET;
        let mut native_remaining = SHARD_UDP_BATCH_BUDGET;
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
                    self.aliases.resolve(0, 0, payload)
                },
                |payload| {
                    (native_remaining != 0).then_some(())?;
                    routes?.resolve(payload, now)
                },
            ) else {
                continue;
            };
            match destination {
                UdpDestination::Rtc if rtc_available => {
                    net::append_udp(&mut self.rtc, mode, datagram);
                }
                UdpDestination::Ice(Some(target)) => {
                    // Keep tuple and addressed input ordered at the mailbox.
                    rtc_remaining = rtc_remaining.saturating_sub(self.rtc.len().saturating_add(1));
                    publish_tuple(&self.output, &mut self.rtc);
                    self.publish(SocketPacket::Ice(target, RecvPacketBatch::single(datagram)));
                }
                UdpDestination::Ice(None) => {
                    net::append_udp(&mut self.rtc, net::UdpMode::Scalar, datagram);
                }
                UdpDestination::Quic(target) => {
                    native_remaining = native_remaining.saturating_sub(1);
                    self.publish(SocketPacket::Native(
                        target,
                        OwnedUdpDatagram::new(datagram),
                    ));
                }
                UdpDestination::Rtc => {}
            }
        }
        publish_tuple(&self.output, &mut self.rtc);
    }
}

fn publish_tuple(output: &mailbox::Sender<SocketPacket>, rtc: &mut Vec<RecvPacketBatch>) {
    for packet in rtc.drain(..) {
        let _ = output.try_send(SocketPacket::Rtc(packet));
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum UdpDestination {
    Rtc,
    Ice(Option<IceTarget>),
    Quic(Routed),
}

pub(super) fn classify_udp(
    packet: &[u8],
    resolve_ice: impl FnOnce(&[u8]) -> Result<Option<IceTarget>, ()>,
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
