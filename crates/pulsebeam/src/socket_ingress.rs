use pulsebeam_runtime::{
    net::{self, ListenerReceive, OwnedUdpDatagram, RecvPacketBatch},
    rt::{UdpIngress, UdpPort},
    time::Instant,
};

use crate::{
    ice_aliases::{Addressed as IceIngress, IceAliases},
    id::ShardId,
    quic_routes::{QuicRoutes, Routed},
};

pub(crate) enum SocketInput {
    Tcp(crate::ice_tcp::TcpIngress),
    Rtc {
        target: crate::ice_aliases::Target,
        batch: RecvPacketBatch,
        socket: ShardId,
    },
    Native {
        target: crate::quic_routes::Target,
        datagram: OwnedUdpDatagram,
        #[cfg(feature = "sim")]
        socket: ShardId,
    },
}

pub(crate) type SocketAddress = pulsebeam_runtime::rt::IngressAddress<SocketInput>;

pub(crate) struct SocketOutput {
    pub port: UdpPort,
    pub protected_udp:
        Option<pulsebeam_runtime::rt::UdpWritePort<crate::participant::batcher::Handoff>>,
    #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
    pub service: usize,
}

pub(crate) struct Classifier {
    routes: Option<QuicRoutes>,
    aliases: IceAliases,
    socket: ShardId,
    rtc: Vec<RecvPacketBatch>,
}

impl Classifier {
    pub(crate) fn new(routes: Option<QuicRoutes>, aliases: IceAliases, socket: ShardId) -> Self {
        Self {
            routes,
            aliases,
            socket,
            rtc: Vec::with_capacity(net::BATCH_SIZE),
        }
    }

    fn flush_rtc(&mut self, target: Option<IceIngress>) -> usize {
        let Some(target) = target else {
            debug_assert!(self.rtc.is_empty());
            return 0;
        };
        let count = self.rtc.len();
        for batch in self.rtc.drain(..) {
            let _ = target.port.offer(SocketInput::Rtc {
                target: target.target,
                batch,
                socket: self.socket,
            });
        }
        count
    }
}

impl UdpIngress for Classifier {
    fn receive(&mut self, batch: ListenerReceive<'_>) {
        use crate::shard::worker::SHARD_UDP_BATCH_BUDGET;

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
                    let _ = target.port.offer(SocketInput::Native {
                        target: target.target,
                        datagram: OwnedUdpDatagram::new(datagram),
                        #[cfg(feature = "sim")]
                        socket: self.socket,
                    });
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
            if buffered.as_ref() != Some(&target) {
                rtc_remaining = rtc_remaining.saturating_sub(self.flush_rtc(buffered.take()));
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
