use pulsebeam_fabric::media::worker::{RoutingProjection, WorkerMedia};
use pulsebeam_runtime::rt::ManagedIo;
use std::{
    future::Future,
    task::{Context, Poll},
};

use crate::clock::WallAnchor;

use pulsebeam_queue as mailbox;
use pulsebeam_runtime::time::Instant;

use crate::{
    control::worker_metrics::WorkerStats, entity::ParticipantId, route::RoutePartition,
    track::Track,
};

use super::{core::RoutingState, updates::RevisionApplication};

/// Depth of the shard -> controller topology queue.
///
/// Deliberately large and preallocated. Every entry is one topology change
/// (publish, subscribe, teardown, participant lifecycle) — control-rate events,
/// not per-packet — so a healthy node never comes close.
pub(crate) const SHARD_EVENT_CAPACITY: usize = 65_536;

pub(crate) const SHARD_UPDATE_OP_BUDGET: usize = 256;
pub(crate) const SHARD_RECEIVER_UPDATE_BUDGET: usize = 256;
pub(crate) const SHARD_PIPELINE_BUDGET: usize = 512;
pub(crate) const SHARD_EVENT_BUDGET: usize = 1024;

fn describe_routing_metrics() {
    crate::control::native::handoff::describe_metrics();
    metrics::describe_counter!(
        "routing_drop",
        "recoverable packet or topology drops by lane, stage, and origin"
    );
    metrics::describe_counter!(
        "fabric_rtp_branch_admissions",
        "Fabric RTP branches committed by their first successful bounded RTC enqueue"
    );
    metrics::describe_counter!(
        "routing_budget_hit",
        "Routing turns that exhausted a bounded work phase before its queue drained"
    );
    metrics::describe_counter!(
        "upstream_route_miss",
        "incoming media with no matching upstream SSRC route"
    );
    metrics::describe_counter!(
        "upstream_route_table_full",
        "incoming media whose upstream SSRC route table could not accept a new entry"
    );
}

pub(crate) struct RenewalToken(pub(crate) String);

impl std::fmt::Debug for RenewalToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

pub(crate) type RoutingFactMessage = (RoutePartition, RoutingFact);

/// Runtime facts observed by a shard. The controller converts these facts into
/// canonical state and publishes the resulting execution image.
#[derive(Debug)]
pub(crate) enum RoutingFact {
    LocalFabricRtpSourceReady {
        meta: crate::track::TrackMeta,
        encoding: crate::fabric_node::fabric_owner::worker_media::RtpSourceEncoding,
        incarnation: std::num::NonZeroU64,
        emission: pulsebeam_fabric::media::fanout::Emission,
    },
    WorkerMediaInstalled(crate::fabric_node::fabric_owner::worker_media::WorkerMediaInstallReceipt),
    WorkerMediaDrained(crate::fabric_node::fabric_owner::worker_media::WorkerMediaRetirement),
    ShardDataReceiverReady(crate::fabric_node::fabric_owner::worker_media::ShardDataReady),
    OrderedReceiverDrained(crate::fabric_node::fabric_owner::worker_media::OrderedReceiverPermit),
    PublicationResidenceDrained(crate::route::publication::PublicationResidence),
    PublisherDataExpectation(crate::link::routing::PublisherExpectation),
    NetworkDataRepair(Box<crate::link::routing::repair::InterestEvent>),
    NetworkMediaRepair(Box<crate::link::routing::repair::MediaInterest>),
    NetworkMediaRefresh(Box<crate::link::routing::repair::MediaInterest>),
    TransportAuthenticated {
        source: std::net::SocketAddr,
        destination: std::net::SocketAddr,
        source_shard: RoutePartition,
        target: crate::ice_aliases::Target,
    },
    ParticipantClosed {
        participant: ParticipantId,
        connection_id: crate::entity::ConnectionId,
    },
    RenewAuthorization {
        participant: ParticipantId,
        connection_id: crate::entity::ConnectionId,
        request: std::num::NonZeroU64,
        token: RenewalToken,
    },
    TrackSubscribed {
        subscriber: ParticipantId,
        connection_id: crate::entity::ConnectionId,
        track: crate::track::TrackMeta,
    },
    TrackUnsubscribed {
        subscriber: ParticipantId,
        connection_id: crate::entity::ConnectionId,
        track: crate::track::TrackMeta,
    },
    OwnedSubscriptionSet {
        connection_id: crate::entity::ConnectionId,
        request: crate::control::topology::OwnedSubscription,
    },
    OwnedSubscriptionRemoved {
        source_room: crate::entity::ProjectRoomKey,
        subscriber: ParticipantId,
        connection_id: crate::entity::ConnectionId,
        reference: u64,
    },
    #[cfg(test)]
    TrackSubscriptionAdded {
        room_id: crate::entity::ProjectRoomKey,
        subscriber: ParticipantId,
        connection_id: crate::entity::ConnectionId,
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

struct RoutingPort {
    core: RoutingState,
    topology: RevisionApplication,
    media_ready: pulsebeam_fabric::media::worker::ReadyPort,
    media_feedback: pulsebeam_fabric::media::worker::ReadyPort,
    quic: Option<crate::native_quic::projection::NativeProjection>,
    fabric_owner: super::fabric_owner::FabricOwnerReceiver,
    wan_receive: crate::link::receive::ReceivePort,
    clock_rx: pulsebeam_runtime::sync::watch::Receiver<crate::clock::reference::Snapshot>,
    event_tx: mailbox::Sender<RoutingFactMessage>,
    retry_event: Option<RoutingFact>,
    shard_id: RoutePartition,
}

pub(crate) struct Binding {
    pub(crate) id: RoutePartition,
    pub(crate) owner: super::fabric_owner::ResidentInbox,
    pub(crate) events: mailbox::Sender<RoutingFactMessage>,
    pub(crate) wan: pulsebeam_link::LinkRx<crate::link::WanDelivery>,
    pub(crate) clock: pulsebeam_runtime::sync::watch::Receiver<crate::clock::reference::Snapshot>,
    pub(crate) rtc: Option<crate::participant::lifetimes::Residence>,
    pub(crate) native: Option<crate::native_quic::projection::NativeProjection>,
}

pub(crate) struct RoutingPorts {
    ports: Vec<RoutingPort>,
    next: usize,
    stats: Option<WorkerStats>,
}

impl RoutingPorts {
    pub(crate) fn attach(
        bindings: Vec<Binding>,
        origin: Instant,
        wall: WallAnchor,
        worker: WorkerMedia,
        stats: Option<WorkerStats>,
    ) -> Self {
        if let Some(stats) = &stats {
            stats.register(describe_routing_metrics);
        }
        Self {
            ports: bindings
                .into_iter()
                .map(|binding| RoutingPort::attach(binding, origin, wall, worker.clone()))
                .collect(),
            next: 0,
            stats,
        }
    }
}

impl RoutingProjection for RoutingPorts {
    fn drive(&mut self, io: &mut ManagedIo, cx: &mut Context<'_>) -> std::io::Result<bool> {
        let count = self.ports.len();
        let now = Instant::now();
        let mut earliest = self.stats.as_mut().map(|stats| {
            stats.report(now, || {
                self.ports.iter().fold(0usize, |count, port| {
                    count.saturating_add(port.core.participant_count())
                })
            });
            stats.deadline()
        });
        let (before, after) = self
            .ports
            .split_at_mut_checked(self.next)
            .ok_or_else(|| std::io::Error::other("invalid Fabric routing cursor"))?;
        for (offset, port) in after.iter_mut().chain(before).enumerate() {
            let deadline = port.next_wait_deadline();
            let ready = if deadline.is_some_and(|at| at <= now) {
                true
            } else {
                if let Some(at) = deadline {
                    earliest = Some(earliest.map_or(at, |other| other.min(at)));
                }
                let wait = port.wait_for_inputs();
                pulsebeam_runtime::pin!(wait);
                match wait.as_mut().poll(cx) {
                    Poll::Ready(result) => {
                        result?;
                        true
                    }
                    Poll::Pending => false,
                }
            };
            if ready {
                let next = self.next.saturating_add(offset).saturating_add(1);
                self.next = if next < count {
                    next
                } else {
                    next.saturating_sub(count)
                };
                if let Some(stats) = &mut self.stats {
                    stats.record_turn(|| port.drive())?;
                } else {
                    port.drive()?;
                }
                return Ok(true);
            }
        }
        Ok(io.poll_deadline(cx, earliest).is_ready())
    }
}

impl RoutingPort {
    fn drive(&mut self) -> std::io::Result<()> {
        self.media_ready.begin_turn();
        self.media_feedback.begin_turn();
        let at = pulsebeam_runtime::net::ReceiveTime::now();
        self.tick(at)?;
        if let Some(quic) = &mut self.quic {
            quic.poll(Instant::now(), &mut self.core)?;
        }
        self.flush_shard_events()
    }

    fn attach(
        Binding {
            id: shard_id,
            owner:
                super::fabric_owner::ResidentInbox {
                    revisions,
                    requests: fabric_owner,
                },
            events: event_tx,
            wan: wan_rx,
            clock: mut clock_rx,
            rtc,
            native,
        }: Binding,
        clock_origin: Instant,
        wall: WallAnchor,
        media: WorkerMedia,
    ) -> Self {
        let mut core = RoutingState::with_media(shard_id, wall, media);
        let topology = RevisionApplication::new(shard_id, revisions);
        core.set_global_clock(clock_rx.borrow_and_update().clone());
        if let Some(rtc) = rtc {
            core.enable_registered_rtc(rtc);
        }
        core.set_wan_receive(crate::link::receive::ReceiveAddress::new(shard_id, &wan_rx));
        let wan_receive = crate::link::receive::ReceivePort::new(shard_id, wan_rx, clock_origin);

        Self {
            media_ready: core.media_ready_port().clone(),
            media_feedback: core.media_feedback_port().clone(),
            core,
            topology,
            quic: native,
            fabric_owner,
            wan_receive,
            clock_rx,
            event_tx,
            retry_event: None,
            shard_id,
        }
    }

    fn next_wait_deadline(&mut self) -> Option<Instant> {
        self.core.next_timer_deadline()
    }

    async fn wait_for_inputs(&mut self) -> std::io::Result<()> {
        if self.retry_event.is_some() || self.core.has_pending_events() {
            return Ok(());
        }
        let quic_enabled = self.quic.is_some();

        // Block until at least one source is ready.
        let clock_changed = {
            pulsebeam_runtime::select! {
                biased;
                true = self.core.topology_readable(&mut self.topology) => false,
                true = self.fabric_owner.readable() => false,
                Ok(()) = self.clock_rx.changed() => true,
                () = std::future::poll_fn(|cx| self.media_ready.poll_readable(cx)) => false,
                () = std::future::poll_fn(|cx| self.media_feedback.poll_readable(cx)) => false,
                () = async {
                    if let Some(quic) = &mut self.quic { quic.ready().await; }
                }, if quic_enabled => false,
                true = self.wan_receive.readable() => false,
                else => return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "Fabric routing inputs closed")),
            }
        };
        if clock_changed {
            self.core
                .set_global_clock(self.clock_rx.borrow_and_update().clone());
        }

        Ok(())
    }

    fn tick(&mut self, at: pulsebeam_runtime::net::ReceiveTime) -> std::io::Result<()> {
        let now = self.core.observe_execution_time(at).monotonic;
        if self.clock_rx.has_changed().unwrap_or(false) {
            self.core
                .set_global_clock(self.clock_rx.borrow_and_update().clone());
        }
        // phase 1: input
        self.core.apply_rtc_bindings();
        let quic = &mut self.quic;
        if self.topology.apply_with_retirement(
            &mut self.core,
            SHARD_UPDATE_OP_BUDGET,
            Some(&mut self.fabric_owner),
            |update, execution| {
                let quic = quic.as_mut()?;
                match update {
                    super::updates::QuicUpdate::Retire(connection, transport) => {
                        quic.retire(connection, transport)
                    }
                    super::updates::QuicUpdate::FenceOutput => quic.fence_output(execution),
                }
            },
        ) >= SHARD_UPDATE_OP_BUDGET
        {
            self.tick_budget_hit("shard_update");
        }
        if self
            .fabric_owner
            .drain_through(&mut self.core, self.topology.generation())
        {
            self.tick_budget_hit("fabric_owner");
        }
        if self
            .wan_receive
            .drain(|arrival| self.core.receive_wan(arrival, now))
        {
            self.tick_budget_hit("frames");
        }
        self.core.drain_worker_fabric_readiness(now);
        self.core.poll_registered_rtc();
        if self
            .core
            .flush_stream_buffers(Instant::now(), SHARD_PIPELINE_BUDGET)
            == SHARD_PIPELINE_BUDGET
        {
            self.tick_budget_hit("pipeline");
        }
        self.core.poll_registered_rtc();
        if self.core.flush_participant_events(SHARD_PIPELINE_BUDGET) == SHARD_PIPELINE_BUDGET {
            self.tick_budget_hit("participant_events");
        }

        self.core.rtc_owner_health()
    }

    /// Hand this tick's topology events to the controller without dropping
    /// lifecycle state when the controller mailbox is temporarily full.
    fn flush_shard_events(&mut self) -> std::io::Result<()> {
        for _ in 0..SHARD_EVENT_BUDGET {
            let event = self
                .retry_event
                .take()
                .or_else(|| self.core.pop_shard_event());
            let Some(event) = event else {
                break;
            };
            match self.event_tx.try_send((self.shard_id, event)) {
                Ok(()) => {}
                Err(mailbox::TrySendError::Closed(_)) => {
                    tracing::warn!("shard event channel is closed, exiting");
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "Fabric topology event channel closed",
                    ));
                }
                Err(mailbox::TrySendError::Full(ev)) => {
                    self.retry_event = Some(ev.1);
                    break;
                }
            }
        }

        if self.retry_event.is_some() || self.core.has_pending_events() {
            self.tick_budget_hit("shard_events");
        }

        Ok(())
    }

    fn tick_budget_hit(&self, phase: &'static str) {
        metrics::counter!("routing_budget_hit", "phase" => phase).increment(1);
        #[cfg(feature = "sim")]
        crate::sim_metrics::record_routing_counter("routing_budget_hit");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_udp_classifies_headers_and_uses_the_exact_live_cid_recipient() {
        use crate::quic_routes::{AssociationBinding, BootstrapId, QuicRoutes, Target};
        use crate::socket_ingress::{UdpDestination, classify_udp};
        use pulsebeam_agent_quic::quiche_edge::ServerCid;
        use std::num::NonZeroU64;

        let now = Instant::now();
        let routes = QuicRoutes::new();
        let classify = |payload: &[u8]| {
            classify_udp(payload, |_| Ok(None), |bytes| routes.resolve(bytes, now))
        };
        let mut rtp = [0; 12];
        rtp[0] = 0x80;
        assert_eq!(classify(&rtp), Some(UdpDestination::Rtc));
        for short in [&[][..], &[0], &[22], &[0x80], &[0x40], &[0xc0]] {
            assert_eq!(classify(short), None);
        }
        let cid = ServerCid::parse(&[0xa5; 16]).unwrap();
        let binding =
            AssociationBinding::new(NonZeroU64::MIN, BootstrapId::new(NonZeroU64::MIN)).unwrap();
        let mut header = vec![0x40];
        header.extend_from_slice(cid.as_quiche().as_ref());
        header.extend([0; 20]);
        assert_eq!(classify(&header), None);
        assert!(routes.insert_live(cid, &binding, now));
        let Some(UdpDestination::Quic(target)) = classify(&header) else {
            panic!("live CID did not resolve");
        };
        assert_eq!(target.port.key(), binding.ingress().key());
        assert_eq!(
            target.target,
            Target::Live {
                cid,
                owner: binding.target()
            }
        );
        assert!(routes.retire(cid, binding.target(), now));
        assert_eq!(classify(&header), None);
    }
}
