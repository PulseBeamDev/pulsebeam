use pulsebeam_runtime::rt::{ManagedIo, Service};
use std::{
    future::Future,
    task::{Context, Poll},
};

#[allow(
    clippy::disallowed_types,
    reason = "one immutable table of socket destinations per node"
)]
use std::sync::Arc;

use crate::clock::WallAnchor;

use pulsebeam_queue as mailbox;
use pulsebeam_runtime::net::{self, RecvPacketBatch};

use crate::{SocketId, entity::ParticipantId, participant::ConnectionConfig, track::Track};

use super::core::ShardCore;

/// Depth of the shard -> controller topology queue.
///
/// Deliberately large and preallocated. Every entry is one topology change
/// (publish, subscribe, teardown, participant lifecycle) — control-rate events,
/// not per-packet — so a healthy node never comes close.
pub(crate) const SHARD_EVENT_CAPACITY: usize = 65_536;

/// Depth of the controller -> shard command queue.
///
/// Both directions are non-blocking; the controller requeues a full command
/// mailbox and retries on a later tick.
///
/// Both directions read these capacities from here so the queue bounds do not
/// drift apart at their call sites.
pub(crate) const SHARD_COMMAND_CAPACITY: usize = 1024;

pub(crate) const SHARD_COMMAND_BUDGET: usize = 64;
pub(crate) const SHARD_EVENT_BUDGET: usize = 1024;
pub(crate) const SHARD_UDP_BATCH_BUDGET: usize = 256;
pub(super) const UDP_WRITE_BUDGET: usize = 64;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ShardError {
    #[error("IO error: {0}")]
    IO(#[from] std::io::Error),
    #[error("Manager hung up")]
    ManagerDisconnected,
}

/// One FIFO per socket owner orders installation, removal and drain receipts.
#[derive(Debug)]
pub(crate) enum ShardCommand {
    MaterializeParticipant {
        transport: crate::SocketBinding,
        config: Box<ConnectionConfig>,
        inbox: super::endpoint::Inbox,
        ack: pulsebeam_runtime::sync::oneshot::Sender<
            crate::control::controller::ownership::Incarnation,
        >,
    },
    Retire {
        connection: crate::entity::ConnectionId,
        address: crate::SocketBinding,
    },
    FenceSocket {
        address: crate::SocketBinding,
        ack: pulsebeam_runtime::sync::oneshot::Sender<()>,
    },
    FenceEndpoint {
        connection: crate::entity::ConnectionId,
        ack: pulsebeam_runtime::sync::oneshot::Sender<()>,
    },
    AuthenticateTransport {
        flow: super::demux::UdpFlow,
        address: crate::SocketBinding,
    },
}

/// A datagram received on another worker's socket before steering settled.
#[derive(Clone, Debug)]
pub(crate) struct ShardFrame {
    pub batch: RecvPacketBatch,
    pub address: crate::SocketBinding,
    pub source_shard: SocketId,
}

pub(crate) type ShardEventMessage = (crate::entity::ConnectionId, ShardEvent);

/// Observations from a single endpoint lifetime.
#[derive(Debug)]
pub(crate) enum ShardEvent {
    LocalFabricRtpSourceReady {
        meta: crate::track::TrackMeta,
        encoding: crate::fabric::RtpSourceEncoding,
        source: crate::fabric::Source,
    },
    TransportAuthenticated {
        flow: super::demux::UdpFlow,
        source_shard: SocketId,
    },
    ParticipantClosed {
        participant: ParticipantId,
    },
    TrackSubscribed {
        subscriber: ParticipantId,
        track: crate::track::TrackMeta,
    },
    TrackUnsubscribed {
        subscriber: ParticipantId,
        track: crate::track::TrackMeta,
    },
    OwnedSubscriptionSet {
        request: crate::control::topology::OwnedSubscription,
    },
    OwnedSubscriptionRemoved {
        source_room: crate::entity::ProjectRoomKey,
        subscriber: ParticipantId,
        reference: u64,
    },
    #[cfg(test)]
    TrackSubscriptionAdded {
        room_id: crate::entity::ProjectRoomKey,
        subscriber: ParticipantId,
        selector: crate::track::TrackSelector,
        selection: crate::track::SelectionPolicy,
    },
    TrackPublished(Track),
    TrackUnpublished(crate::track::TrackMeta),
    OwnedTrackUnpublished {
        meta: crate::track::TrackMeta,
        reference: u64,
    },
}

/// Only datagrams received on a sibling socket before steering settles.
#[allow(
    clippy::disallowed_types,
    reason = "immutable socket inputs shared once at startup; no packet-rate Arc clones"
)]
pub(crate) struct Redirects {
    destinations: Arc<[mailbox::Sender<ShardFrame>]>,
    incoming: mailbox::Receiver<ShardFrame>,
    forwarded: metrics::Counter,
    shed: metrics::Counter,
}

impl Redirects {
    #[allow(
        clippy::disallowed_types,
        reason = "build the immutable socket input list once per node"
    )]
    pub(crate) fn for_sockets(count: usize) -> impl Iterator<Item = Self> {
        // The readiness prefetch consumes one of the 1024 holders.
        let (senders, receivers): (Vec<_>, Vec<_>) = (0..count)
            .map(|_| mailbox::bounded(const { std::num::NonZeroUsize::new(1023).unwrap() }))
            .unzip();
        let destinations: Arc<[_]> = senders.into();
        receivers.into_iter().map(move |incoming| Self {
            incoming,
            destinations: destinations.clone(),
            forwarded: metrics::counter!("socket_redirect"),
            shed: metrics::counter!("socket_redirect_shed"),
        })
    }

    fn offer(&self, frame: ShardFrame) {
        if let Some(socket) = self.destinations.get(frame.address.socket.index())
            && socket.try_send(frame).is_ok()
        {
            self.forwarded.increment(1);
        } else {
            self.shed.increment(1);
        }
    }
}

pub(crate) struct ShardWorker {
    core: ShardCore,
    udp_send_batch: crate::participant::batcher::UdpBatch,
    recv_batch: Vec<RecvPacketBatch>,
    tcp_inbox: Option<crate::ice_tcp::Inbox>,
    command_rx: mailbox::Receiver<ShardCommand>,
    shard_id: SocketId,
    redirects: Redirects,
    commands_full: metrics::Counter,
    udp_full: metrics::Counter,
}

impl Service for ShardWorker {
    const KIND: pulsebeam_runtime::rt::ServiceKind = pulsebeam_runtime::rt::ServiceKind::Pinned;

    fn poll_service(
        &mut self,
        io: &mut ManagedIo,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        let ready = {
            let wait = self.wait_for_inputs(io);
            pulsebeam_runtime::pin!(wait);
            wait.as_mut().poll(cx)
        };
        match ready {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(error)) => return Poll::Ready(Err(std::io::Error::other(error))),
            Poll::Ready(Ok(())) => {}
        }
        let at = pulsebeam_runtime::net::ReceiveTime::now();
        if let Err(error) = self.tick(at, io.socket(), cx) {
            return Poll::Ready(Err(error));
        }
        // End every bounded tick at an explicit poll boundary, even under permanent readiness.
        io.yield_after_tick(cx);
        Poll::Pending
    }
}

impl ShardWorker {
    #[allow(
        clippy::too_many_arguments,
        reason = "the socket owns these independent inputs for its lifetime"
    )]
    pub(crate) fn new(
        shard_id: SocketId,
        max_gso_segments: usize,
        tcp_inbox: Option<crate::ice_tcp::Inbox>,
        command_rx: mailbox::Receiver<ShardCommand>,
        event_tx: mailbox::Sender<ShardEventMessage>,
        launcher: pulsebeam_runtime::rt::ServiceLauncher,
        fabric: crate::fabric::Control,
        redirects: Redirects,
        wall: WallAnchor,
        clock: crate::clock::reference::ClockFeed,
    ) -> Self {
        let shard_count = redirects.destinations.len();
        let mut core = ShardCore::new(shard_id, shard_count, wall);
        core.set_clock_feed(clock);
        core.launch_endpoints(fabric, launcher, event_tx);
        Self {
            core,
            udp_send_batch: crate::participant::batcher::UdpBatch::new(max_gso_segments),
            recv_batch: Vec::with_capacity(net::BATCH_SIZE),
            tcp_inbox,
            command_rx,
            shard_id,
            redirects,
            commands_full: metrics::counter!("socket_turn_budget_hit","phase"=>"commands"),
            udp_full: metrics::counter!("socket_turn_budget_hit","phase"=>"udp"),
        }
    }

    async fn wait_for_inputs(&mut self, io: &mut ManagedIo) -> Result<(), ShardError> {
        // Block until at least one source is ready.
        pulsebeam_runtime::select! {
            biased;
            () = self.core.wait_for_work() => {}
            ready = io.udp_ready(None, false) => { ready?; }
            true = self.redirects.incoming.readable() => {}
            true = async {
                match self.tcp_inbox.as_mut() {
                    Some(inbox) => inbox.receiver.readable().await,
                    None => false,
                }
            }, if self.tcp_inbox.is_some() => {}
            true = self.command_rx.readable() => {}
            else => return Err(ShardError::ManagerDisconnected),
        }
        Ok(())
    }

    fn tick(
        &mut self,
        at: pulsebeam_runtime::net::ReceiveTime,
        udp_socket: &mut pulsebeam_udp::UdpSocket,
        cx: &mut Context<'_>,
    ) -> std::io::Result<()> {
        self.core.observe_execution_time(at);
        // phase 1: input
        if self
            .core
            .apply_commands(&mut self.command_rx, SHARD_COMMAND_BUDGET, cx)
            == SHARD_COMMAND_BUDGET
        {
            self.commands_full.increment(1);
        }
        for _ in 0..SHARD_UDP_BATCH_BUDGET {
            let Ok(frame) = self.redirects.incoming.try_recv() else {
                break;
            };
            self.core.deliver_udp(frame);
        }
        if self.recv_batch.is_empty() {
            let mode = if udp_socket.capabilities().max_batch_messages > 1 {
                net::UdpMode::Batch
            } else {
                net::UdpMode::Scalar
            };
            if let Ok(batch) = udp_socket.try_recv_batch() {
                for datagram in batch.iter() {
                    if super::demux::is_rtc_datagram(datagram.payload) {
                        append_owned_udp(&mut self.recv_batch, mode, datagram);
                    }
                }
            }
        }
        let received = self.recv_batch.len();
        for batch in self
            .recv_batch
            .drain(..SHARD_UDP_BATCH_BUDGET.min(received))
        {
            let Some(frame) = self.core.classify_udp(batch) else {
                continue;
            };
            if frame.address.socket == self.shard_id {
                self.core.deliver_udp(frame);
            } else {
                self.redirects.offer(frame);
            }
        }
        if received >= SHARD_UDP_BATCH_BUDGET {
            self.udp_full.increment(1);
        }

        self.write_udp(udp_socket);
        // TCP is deliberately last. Charge every item at its configured maximum
        // so even hostile full-size frames fit the fixed 64 KiB per-tick budget.
        if let Some(inbox) = &mut self.tcp_inbox {
            let budget = usize::from(u16::MAX)
                .checked_div(inbox.max_frame_bytes)
                .unwrap_or_default()
                .min(8);
            for _ in 0..budget {
                let Ok(event) = inbox.receiver.try_recv() else {
                    break;
                };
                self.core.adopt_tcp(event);
            }
        }
        Ok(())
    }

    fn write_udp(&mut self, socket: &mut pulsebeam_udp::UdpSocket) {
        for _ in 0..UDP_WRITE_BUDGET {
            let Some(mut work) = self.core.next_udp() else {
                break;
            };
            while !self.udp_send_batch.fill(&mut work) {
                self.udp_send_batch.flush_checked(socket);
            }
        }
        if !self.udp_send_batch.is_empty() {
            self.udp_send_batch.flush_checked(socket);
        }
    }
}

fn append_owned_udp(
    out: &mut Vec<RecvPacketBatch>,
    mode: net::UdpMode,
    datagram: pulsebeam_udp::ReceivedDatagram<'_>,
) {
    let len = datagram.payload.len();
    if mode == net::UdpMode::Batch
        && len > 0
        && let Some(previous) = out.last_mut()
        && previous.src == datagram.source
        && previous.dst == datagram.destination
        && previous.transport == net::Transport::Udp(mode)
        && previous.received_at == datagram.received_at
        && previous.ecn == datagram.ecn
        && previous.offset == 0
        && previous.stride == len
        // A binding request can change the owner even on an existing tuple.
        && !pulsebeam_steer::stun::is_stun(datagram.payload)
        && !pulsebeam_steer::stun::is_stun(previous.data())
        && previous.len.div_ceil(previous.stride) < pulsebeam_udp::MAX_GSO_SEGMENTS
        && previous.len.saturating_add(len) <= pulsebeam_udp::MAX_AGGREGATE_BYTES
    {
        previous.buf.extend_from_slice(datagram.payload);
        previous.len = previous.len.saturating_add(len);
        return;
    }
    out.push(RecvPacketBatch {
        src: datagram.source,
        dst: datagram.destination,
        buf: datagram.payload.to_vec(),
        stride: len.max(1),
        len,
        transport: net::Transport::Udp(mode),
        received_at: datagram.received_at,
        ecn: datagram.ecn,
        offset: 0,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_udp_handoff_preserves_bounded_batches_and_receive_metadata() {
        let mut out = Vec::new();
        let payload = [7; 800];
        let datagram = pulsebeam_udp::ReceivedDatagram {
            source: "127.0.0.1:1000".parse().unwrap(),
            destination: "127.0.0.1:2000".parse().unwrap(),
            payload: &payload,
            received_at: net::ReceiveTime::now(),
            ecn: Some(net::Ecn::Ect0),
        };
        for _ in 0..=pulsebeam_udp::MAX_GSO_SEGMENTS {
            append_owned_udp(&mut out, net::UdpMode::Batch, datagram);
        }
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].len, payload.len() * pulsebeam_udp::MAX_GSO_SEGMENTS);
        assert_eq!(out[1].len, payload.len());
        assert_eq!(out[0].received_at, datagram.received_at);
        assert_eq!(out[0].ecn, datagram.ecn);
        for _ in 0..pulsebeam_udp::MAX_GSO_SEGMENTS {
            assert_eq!(out[0].next_packet().unwrap(), payload);
        }
        assert!(out[0].next_packet().is_none());
        let later = pulsebeam_udp::ReceivedDatagram {
            received_at: net::ReceiveTime {
                monotonic: datagram.received_at.monotonic + std::time::Duration::from_nanos(1),
                ..datagram.received_at
            },
            ..datagram
        };
        append_owned_udp(&mut out, net::UdpMode::Batch, later);
        assert_eq!(out.len(), 3);
        append_owned_udp(
            &mut out,
            net::UdpMode::Batch,
            pulsebeam_udp::ReceivedDatagram {
                destination: "127.0.0.1:3000".parse().unwrap(),
                ..later
            },
        );
        assert_eq!(out.len(), 4);
        let ce = pulsebeam_udp::ReceivedDatagram {
            destination: out[3].dst,
            ecn: Some(net::Ecn::Ce),
            ..later
        };
        append_owned_udp(&mut out, net::UdpMode::Batch, ce);
        assert_eq!(out.len(), 5);
        assert_eq!(out[3].ecn, later.ecn);
        assert_eq!(out[4].ecn, ce.ecn);
        append_owned_udp(&mut out, net::UdpMode::Scalar, later);
        append_owned_udp(&mut out, net::UdpMode::Scalar, later);
        assert_eq!(out.len(), 7);
        let mut stun = [0; 800];
        stun[4..8].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
        for bytes in [&payload, &stun, &stun, &payload] {
            append_owned_udp(
                &mut out,
                net::UdpMode::Batch,
                pulsebeam_udp::ReceivedDatagram {
                    payload: bytes,
                    ..datagram
                },
            );
        }
        assert_eq!(out.len(), 11);
    }

    #[test]
    fn rtc_ingress_rejects_short_and_unknown_datagrams() {
        use super::super::demux::is_rtc_datagram;
        let mut rtp = [0; 12];
        rtp[0] = 0x80;
        assert!(is_rtc_datagram(&rtp));
        for packet in [&[][..], &[0], &[22], &[0x80], &[0x40; 32], &[0xc0; 32]] {
            assert!(!is_rtc_datagram(packet));
        }
    }
}
