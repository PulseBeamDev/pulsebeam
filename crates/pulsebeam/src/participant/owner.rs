use std::{
    collections::HashMap,
    future::Future,
    io,
    num::{NonZeroU64, NonZeroUsize},
    pin::Pin,
    task::{Context, Poll},
};

use arc_swap::ArcSwapOption;
use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{
    net,
    rt::{
        IngressInbox, IngressRead, PendingUdpDrain, PreparedUdpWrite, Recipient, ResidentReceiver,
        ResidentSender, RunnableIo, RunnableJoin, RunnablePorts, RunnableRegistrar,
        RunnableRegistration, RunnableRetirement, RunnableService, UdpDrainObserver, UdpWritePort,
    },
    sync::{CancellationToken, oneshot},
    time::Instant,
};

use crate::{
    clock::reference::{ClockSubscription, Snapshot},
    ice_aliases::{Addressed, Target},
    ice_tcp::{FlowRoute, PreparedTcpWrite, TcpIngress, WriterRetirement},
    participant::{
        Connection, ConnectionConfig, ConnectionTurn, OwnedRtpAdmission, ParticipantInput,
        batcher::{
            AppendStatus, GsoSendBatch, Handoff, NetworkEgress, OwnedPacketQueue, TerminalUdp,
        },
        data_fabric::{DataReceiverBinding, ReceiverStage, SubscriberLease},
        effect::ApplyEffect,
        event::ReadyRtpReceiver,
        media_authority::{MediaAuthority, RtpWritePermission},
        transport::{PreparedHandoff, RtcIngress, RtcWriteResult, UdpHandoff},
    },
    socket_ingress::{SocketAddress, SocketInput},
};

pub(crate) mod sources;

use crate::fabric_node::{
    events::{EventPipeline, ParticipantBinding},
    feedback::{self, FeedbackInbox, FeedbackPort, FeedbackSender, FeedbackTarget},
    router::{FabricLocalBranch, FabricSourceHandle},
};
use crate::{entity::PublicationKey, keys::TrackHandle, media::Mid};
use pulsebeam_fabric::media::fanout::{Emission, OwnedRtpOffer};
use sources::{RtpOwnerEvent, RtpPublicationInstall, RtpSourceHandles};

pub(crate) const INPUT_CAPACITY: NonZeroUsize = NonZeroUsize::new(32).unwrap();
const INPUT_BUDGET: usize = 8;
const PUBLICATIONS_PER_TURN: usize = 128;

pub(crate) enum RtcControl {
    Input(ParticipantInput),
    Effect(ApplyEffect),
    InstallFeedback {
        track: TrackHandle,
        target: FeedbackTarget,
        applied: oneshot::Sender<FeedbackSender>,
    },
    ReceiverMembership {
        publication: PublicationKey,
        track: TrackHandle,
        admitted: bool,
    },
    AttachRtp(Box<RtpPublicationInstall>),
    ObserveDd(Box<DdObservation>),
    AttachDataPublisher(Box<DataPublisherInstall>),
    Data(Box<RtcDataControl>),
    WakeDataReceiver(PublicationKey),
    DetachRtp(RtpSourceHandles),
    Fence(FabricSourceHandle),
    Refresh {
        source: crate::fabric_node::router::FabricSourceHandle,
        ssrc: u32,
    },
    BindWhep {
        branch: FabricLocalBranch,
        mid: Mid,
        primary: u32,
        emission: Emission,
    },
    DescribeRtpReceivers {
        publication: PublicationKey,
        track: TrackHandle,
    },
    BindRtp(Box<ManagedRtpBinding>),
    ProveDownshift(Box<WanDownshiftProbe>),
    RetireRtp(FabricLocalBranch),
    DiscardRtp(FabricLocalBranch),
    Rtp(Box<RtcRtpOffer>),
}

pub(crate) enum RtcOwnerEvent {
    Notice(Box<RtcNotice>),
    Started(super::lifetimes::Ready),
    Joined(RunnableRetirement),
}

pub(crate) enum RtcMessage {
    Owner(ParticipantBinding, RtcOwnerEvent),
    Drained(
        super::lifetimes::DrainTarget,
        Result<(), crate::entity::ConnectionId>,
    ),
}

pub(crate) struct DdObservation {
    pub(crate) source: FabricSourceHandle,
    pub(crate) encoding: crate::fabric_node::fabric_owner::worker_media::RtpSourceEncoding,
    pub(crate) at: Instant,
    pub(crate) facts: Option<crate::rtp::normalize::StreamFacts>,
    pub(crate) sample: pulsebeam_fabric::media::dependency::DecodeTargetSample,
}

pub(crate) enum RtcDataControl {
    Install {
        stage: ReceiverStage,
        binding: Option<DataReceiverBinding>,
    },
    Offer(RtcDataOffer),
    PublisherAck(
        FabricSourceHandle,
        crate::participant::data_fabric::ReliableAdmission,
    ),
    PublisherClock(
        FabricSourceHandle,
        pulsebeam_rtc::DataChannelInstallation,
        pulsebeam_proto::state::NativeClockExchange,
    ),
    RetirePublisher(FabricSourceHandle, pulsebeam_rtc::DataChannelInstallation),
    Expectation(
        SubscriberLease,
        pulsebeam_fabric::media::fanout::DataExpectation,
    ),
    Delivery(
        FabricSourceHandle,
        pulsebeam_rtc::DataChannelInstallation,
        pulsebeam_fabric::media::fanout::DeliveryReport,
    ),
    Original(
        FabricSourceHandle,
        pulsebeam_rtc::DataChannelInstallation,
        pulsebeam_proto::data_control::OriginalDemand,
    ),
    ReceiptAck(
        SubscriberLease,
        pulsebeam_fabric::media::fanout::DataExpectation,
    ),
    RepairOutcome(
        SubscriberLease,
        pulsebeam_fabric::media::fanout::RepairRequest,
        pulsebeam_proto::data_control::RepairStatus,
    ),
}

pub(crate) struct RtcDataOffer {
    pub(crate) branch: FabricLocalBranch,
    pub(crate) stage: ReceiverStage,
    pub(crate) sequence: u64,
    pub(crate) packet: pulsebeam_fabric::media::fanout::OwnedPacket,
    pub(crate) repair: Option<pulsebeam_fabric::media::fanout::RepairRequest>,
    pub(crate) expires: Instant,
    pub(crate) permission: RtpWritePermission,
}

pub(crate) enum RtcDataResult {
    Expectation {
        lease: SubscriberLease,
        unit: pulsebeam_fabric::media::fanout::DataExpectation,
        at: Instant,
    },
    Delivery {
        source: FabricSourceHandle,
        report: pulsebeam_fabric::media::fanout::DeliveryReport,
        written: pulsebeam_fabric::media::fanout::ExpectationWrite,
    },
    Install {
        stage: ReceiverStage,
        branch: FabricLocalBranch,
        installed: bool,
        reliable: Option<SubscriberLease>,
    },
    Offer {
        branch: FabricLocalBranch,
        sequence: u64,
        accepted_at: Instant,
        result: pulsebeam_fabric::media::fanout::DataWrite,
    },
}

pub(crate) struct DataPublisherInstall {
    pub(crate) preparation: crate::participant::data_fabric::PublisherPreparation,
    pub(crate) binding: Option<crate::participant::data_fabric::DataPublisherBinding>,
}

#[derive(Clone, Copy)]
pub(crate) struct RtpVideoSelection {
    pub(crate) track: TrackHandle,
    pub(crate) encoding: Option<crate::fabric_node::fabric_owner::worker_media::RtpSourceEncoding>,
    pub(crate) target: u8,
}

pub(crate) struct RtcRtpOffer {
    pub(crate) branch: FabricLocalBranch,
    pub(crate) sequence: u64,
    pub(crate) offer: OwnedRtpOffer,
    pub(crate) video: Option<RtpVideoSelection>,
    pub(crate) permission: RtpWritePermission,
}

pub(crate) struct ManagedRtpBinding {
    pub(crate) fact: ReadyRtpReceiver,
    pub(crate) branch: FabricLocalBranch,
    pub(crate) emission: Emission,
    pub(crate) requires_dd: bool,
}

pub(crate) struct RtcRtpBindingResult {
    pub(crate) branch: FabricLocalBranch,
    pub(crate) fact: ReadyRtpReceiver,
    pub(crate) installed: bool,
}

pub(crate) struct WanDownshiftProbe {
    pub(crate) fact: ReadyRtpReceiver,
    pub(crate) previous: FabricLocalBranch,
    pub(crate) next: FabricLocalBranch,
    pub(crate) old_target: u8,
    pub(crate) new_target: u8,
    pub(crate) positions: Vec<u64>,
}

pub(crate) struct WanDownshiftResult {
    pub(crate) previous: FabricLocalBranch,
    pub(crate) next: FabricLocalBranch,
    pub(crate) positions: Vec<u64>,
}

pub(crate) struct RtcRtpAdmission {
    pub(crate) branch: FabricLocalBranch,
    pub(crate) sequence: u64,
    pub(crate) settled: Result<OwnedRtpAdmission, crate::rtp::fabric_egress::AdmissionError>,
}

pub(crate) struct RtcNotice {
    who: ParticipantBinding,
    pub(crate) events: EventPipeline,
    pub(crate) rtp: Vec<RtpOwnerEvent>,
    pub(crate) admission: Option<RtcRtpAdmission>,
    pub(crate) bindings: Vec<RtcRtpBindingResult>,
    pub(crate) downshifts: Vec<WanDownshiftResult>,
    pub(crate) data: Vec<RtcDataResult>,
    pub(crate) retry_media: bool,
    pub(crate) tcp_write_completed: bool,
    pub(crate) terminal: bool,
}

impl NetworkEgress for ResidentUdp {
    fn append_udp(&mut self, packets: &mut OwnedPacketQueue) -> AppendStatus {
        if packets.transfer_to_empty(&mut self.packets) {
            AppendStatus::Drained
        } else {
            AppendStatus::Full
        }
    }

    fn append_terminal_udp(&mut self, packet: &mut Option<TerminalUdp>) {
        if self.terminal.is_none() {
            self.terminal = packet.take();
        }
    }

    fn flush(&mut self) -> bool {
        false
    }
}

#[derive(Clone)]
pub(crate) struct TrackedTcpWrite {
    pub(crate) route: FlowRoute,
    pub(crate) ticket: Handoff,
    pub(crate) writer: WriterRetirement,
}

#[derive(Clone)]
pub(crate) struct TrackedUdpWrite {
    pub(crate) handoff: Option<UdpHandoff>,
    pub(crate) drain: UdpDrainObserver,
}

#[expect(
    clippy::disallowed_types,
    reason = "the shard observes immutable write metadata for cutoffs; the RTC resident alone publishes it and owns all bytes and receipts"
)]
type SharedWrite<T> = std::sync::Arc<ArcSwapOption<T>>;

struct ResidentUdp {
    port: Option<UdpWritePort<Handoff>>,
    active: SharedWrite<TrackedUdpWrite>,
    packets: OwnedPacketQueue,
    terminal: Option<TerminalUdp>,
    arena: Option<Box<GsoSendBatch>>,
    turn: Option<PreparedUdpWrite<Handoff>>,
    receipt: Option<PendingUdpDrain<Handoff>>,
    handoff: Option<UdpHandoff>,
    #[cfg(feature = "sim")]
    held_receipt: Option<(UdpHandoff, net::UdpBinding)>,
}

pub(crate) struct RtcLink {
    pub(crate) resident_id: usize,
    ingress: SocketAddress,
    control: ResidentSender<RtcControl>,
    active_tcp: SharedWrite<TrackedTcpWrite>,
    active_udp: SharedWrite<TrackedUdpWrite>,
    stop: CancellationToken,
    writers: SharedWrite<Vec<WriterRetirement>>,
}

pub(crate) struct RtcStart {
    registration: RunnableRegistration,
    activate: oneshot::Sender<()>,
}

pub(crate) struct RtcActivation(oneshot::Sender<()>);

impl RtcActivation {
    pub(crate) fn activate(self) -> io::Result<()> {
        self.0.send(()).map_err(|()| {
            io::Error::new(
                io::ErrorKind::Interrupted,
                "RTC owner stopped before activation",
            )
        })
    }
}

impl RtcStart {
    pub(crate) async fn wait_ready(self) -> (RunnableJoin, io::Result<RtcActivation>) {
        let Self {
            mut registration,
            activate,
        } = self;
        let outcome = registration
            .wait_started()
            .await
            .map(|()| RtcActivation(activate));
        (registration.into_join(), outcome)
    }

    #[cfg(test)]
    pub(crate) async fn confirm(self) -> (RunnableJoin, io::Result<()>) {
        let (join, ready) = self.wait_ready().await;
        (join, ready.and_then(RtcActivation::activate))
    }
}

pub(crate) struct RtcRegistration {
    pub(crate) who: ParticipantBinding,
    pub(crate) ingress: Addressed,
    pub(crate) clock: pulsebeam_runtime::sync::watch::Receiver<Snapshot>,
    pub(crate) output: mailbox::Sender<RtcMessage>,
    pub(crate) udp_port: Option<UdpWritePort<Handoff>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct WhepOutput {
    pub(crate) publication: PublicationKey,
    pub(crate) profile: pulsebeam_core::fabric::Profile,
    pub(crate) mid: Mid,
    pub(crate) primary: u32,
}

pub(crate) struct RtcAdmission {
    pub(crate) link: RtcLink,
    pub(crate) start: RtcStart,
    pub(crate) authority: MediaAuthority,
    pub(crate) whep: Option<WhepOutput>,
}

impl RtcLink {
    pub(crate) fn register(
        registrar: &RunnableRegistrar,
        worker: usize,
        registration: RtcRegistration,
        mut config: ConnectionConfig,
    ) -> io::Result<RtcAdmission> {
        let address = registration.ingress.target.address;
        let mut reserved = config.residence.take();
        let mut whep = None;
        let (link, start, authority) = Self::register_with(
            registrar,
            worker,
            &mut reserved,
            registration,
            |max_gso_segments| {
                let mut connection = Connection::new(config, address, max_gso_segments);
                let authority = connection.acquire_rtc_authority()?;
                whep = connection.negotiated_whep_output();
                Some((connection, authority))
            },
        )?;
        Ok(RtcAdmission {
            link,
            start,
            authority,
            whep,
        })
    }

    pub(crate) fn register_with(
        registrar: &RunnableRegistrar,
        worker: usize,
        reserved: &mut Option<pulsebeam_runtime::rt::ResidentReservation>,
        RtcRegistration {
            who,
            ingress: Addressed { target, port },
            clock,
            output,
            udp_port,
        }: RtcRegistration,
        take: impl FnOnce(usize) -> Option<(Connection, MediaAuthority)>,
    ) -> io::Result<(Self, RtcStart, MediaAuthority)> {
        debug_assert_eq!(target.connection, who.connection_id);
        let (activate, activation) = oneshot::channel();
        // One registered producer for control and one for the movable UDP writer.
        const CONTROL_CAPACITY: NonZeroUsize = NonZeroUsize::new(2).unwrap();
        let ports = RunnablePorts::new(CONTROL_CAPACITY);
        let (control, commands) = ports.mailbox(INPUT_CAPACITY)?;
        let writers = SharedWrite::default();
        let stop = CancellationToken::new();
        let active_tcp = SharedWrite::default();
        let active_udp = SharedWrite::default();
        if reserved
            .as_ref()
            .is_some_and(|slot| slot.worker() != worker)
        {
            return Err(io::Error::other(
                "RTC reservation targets a different worker",
            ));
        }
        if reserved.is_none() {
            *reserved = Some(registrar.reserve(worker)?);
        }
        let (registration, authority) = registrar.try_register_reserved(reserved, || {
            let inbox = port.install_inbox()?;
            let max_gso_segments = udp_port.as_ref().map_or(1, UdpWritePort::max_gso_segments);
            let (connection, authority) = take(max_gso_segments)
                .ok_or_else(|| io::Error::other("RTC admission lost its execution authority"))?;
            writers.store(Some(connection.tcp_writers().into()));
            Ok((
                RtcOwner {
                    connection,
                    activation: Some(activation),
                    ports,
                    inbox,
                    target,
                    commands,
                    feedback: None,
                    writers: writers.clone(),
                    active_tcp: active_tcp.clone(),
                    output,
                    sending: None,
                    media_deferred: false,
                    media_unblocked: false,
                    who,
                    udp: ResidentUdp {
                        port: udp_port,
                        active: active_udp.clone(),
                        packets: OwnedPacketQueue::with_capacity(1),
                        terminal: None,
                        arena: Some(Box::new(GsoSendBatch::with_reserved_bytes(
                            net::MAX_UDP_PAYLOAD_SIZE,
                        ))),
                        turn: None,
                        receipt: None,
                        handoff: None,
                        #[cfg(feature = "sim")]
                        held_receipt: None,
                    },
                    authority: authority.clone(),
                    stop: stop.clone(),
                    permissions: HashMap::new(),

                    clock: ClockSubscription::new(clock),
                    stopped: Box::pin(stop.clone().cancelled_owned()),
                    wake: Some(Instant::now()),
                    exited: false,
                },
                authority,
            ))
        })?;
        Ok((
            Self {
                ingress: port,
                control,
                active_tcp,
                active_udp,
                stop,
                writers,
                resident_id: registration.id(),
            },
            RtcStart {
                registration,
                activate,
            },
            authority,
        ))
    }

    pub(crate) fn send(&self, control: RtcControl) -> bool {
        if self.control.try_send(control).is_ok() {
            true
        } else {
            self.stop();
            false
        }
    }

    pub(crate) fn install_feedback(
        &self,
        track: TrackHandle,
        target: FeedbackTarget,
        applied: oneshot::Sender<FeedbackSender>,
    ) {
        let _ = self.control.try_send(RtcControl::InstallFeedback {
            track,
            target,
            applied,
        });
    }

    pub(crate) fn try_data(&self, control: RtcDataControl) -> bool {
        self.control
            .try_send(RtcControl::Data(Box::new(control)))
            .is_ok()
    }

    pub(crate) fn active_tcp(&self) -> Option<TrackedTcpWrite> {
        self.active_tcp.load().as_deref().cloned()
    }

    pub(crate) fn active_udp(&self) -> Option<TrackedUdpWrite> {
        self.active_udp
            .load()
            .as_deref()
            .filter(|write| !write.drain.is_settled())
            .cloned()
    }

    #[cfg(test)]
    pub(crate) fn track_udp_fixture(&self, handoff: UdpHandoff, drain: UdpDrainObserver) {
        self.active_udp.store(Some(
            TrackedUdpWrite {
                handoff: Some(handoff),
                drain,
            }
            .into(),
        ));
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stop.is_cancelled()
    }

    pub(crate) fn stop(&self) {
        self.stop.cancel();
        if let Some(write) = self.active_udp() {
            write.drain.request_cutoff();
        }
        self.ingress.withdraw();
        self.control.close();
        if let Some(writers) = self.writers.load().as_deref() {
            for writer in writers {
                writer.cancel();
            }
        }
    }

    pub(crate) fn extend_retiring_writers(&self, retiring: &mut Vec<WriterRetirement>) {
        if let Some(writers) = self.writers.load().as_deref() {
            retiring.extend(
                writers
                    .iter()
                    .filter(|writer| !writer.is_retired())
                    .cloned(),
            );
        }
    }
}

struct RtcOwner {
    connection: Connection,
    activation: Option<oneshot::Receiver<()>>,
    ports: RunnablePorts,
    inbox: IngressInbox<SocketInput>,
    target: Target,
    commands: ResidentReceiver<RtcControl>,
    feedback: Option<(FeedbackPort, FeedbackInbox)>,
    writers: SharedWrite<Vec<WriterRetirement>>,
    active_tcp: SharedWrite<TrackedTcpWrite>,
    output: mailbox::Sender<RtcMessage>,
    sending: Option<Pin<Box<dyn Future<Output = bool> + Send>>>,
    media_deferred: bool,
    media_unblocked: bool,
    who: ParticipantBinding,
    udp: ResidentUdp,
    authority: MediaAuthority,
    stop: CancellationToken,
    permissions: HashMap<(FabricLocalBranch, Option<NonZeroU64>), RtpWritePermission>,
    clock: ClockSubscription,
    stopped: Pin<Box<dyn Future<Output = ()> + Send>>,
    wake: Option<Instant>,
    exited: bool,
}

impl RtcOwner {
    fn handle_data_control(&mut self, control: RtcDataControl, notice: &mut RtcNotice) {
        use pulsebeam_fabric::media::fanout::DataWrite;
        match control {
            RtcDataControl::Install { stage, binding } => {
                let mut sink = notice.events.participant_sink(notice.who);
                let installed = self.connection.prepared_native_fabric_receiver(stage.work)
                    == Some(stage)
                    && self
                        .connection
                        .complete_native_fabric_receiver(stage.work, binding, &mut sink);
                if let Some((branch, _)) = binding {
                    notice.data.push(RtcDataResult::Install {
                        stage,
                        branch,
                        installed,
                        reliable: installed
                            .then(|| self.connection.reliable_subscriber_branch(branch))
                            .flatten(),
                    });
                }
            }
            RtcDataControl::Offer(offer) => {
                let at = Instant::now();
                let result = if at < offer.expires
                    && offer.permission.route.key().0 == offer.branch
                    && offer.permission.is_live()
                    && let Some(packet) = offer.packet.arrival_view(offer.packet.remaining_hops())
                {
                    self.connection.accept_resident_fabric_data(
                        offer.branch,
                        offer.stage,
                        packet,
                        offer.repair.map(|repair| repair.fragment),
                    )
                } else {
                    DataWrite::Rejected
                };
                notice.data.push(RtcDataResult::Offer {
                    branch: offer.branch,
                    sequence: offer.sequence,
                    accepted_at: at,
                    result,
                });
            }
            RtcDataControl::PublisherAck(source, admission) => {
                if Instant::now() < admission.expires {
                    self.connection
                        .acknowledge_fabric_admission(source, admission);
                }
            }
            RtcDataControl::PublisherClock(source, installation, response) => {
                self.connection
                    .write_native_clock_challenge(source, installation, response);
            }
            RtcDataControl::RetirePublisher(source, installation) => {
                self.connection
                    .retire_fabric_data_input(source, installation);
            }
            RtcDataControl::Expectation(lease, unit) => {
                if self.connection.reliable_subscriber_branch(lease.branch) == Some(lease)
                    && self.connection.write_fabric_expectation(
                        lease.branch,
                        unit,
                        lease.endpoint.branch,
                    ) == pulsebeam_fabric::media::fanout::ExpectationWrite::Queued
                {
                    notice.data.push(RtcDataResult::Expectation {
                        lease,
                        unit,
                        at: Instant::now(),
                    });
                }
            }
            RtcDataControl::Delivery(source, installation, report) => {
                let written =
                    self.connection
                        .write_fabric_delivery_report(source, installation, report);
                notice.data.push(RtcDataResult::Delivery {
                    source,
                    report,
                    written,
                });
            }
            RtcDataControl::Original(source, installation, request) => {
                if let Some((owned, endpoint)) = self
                    .connection
                    .authorize_fabric_original_request(source, installation)
                {
                    self.connection
                        .send_fabric_original_request(owned, endpoint, request);
                }
            }
            RtcDataControl::ReceiptAck(lease, unit) => {
                if self.connection.write_fabric_receipt_ack(lease, unit) {
                    #[cfg(feature = "sim")]
                    crate::sim_metrics::record_wan_data_receipt_ack(
                        lease.endpoint.source.get(),
                        unit.unit_seq,
                    );
                }
            }
            RtcDataControl::RepairOutcome(lease, request, status) => {
                self.connection
                    .write_fabric_repair_outcome(lease, request, status);
            }
        }
    }

    fn poll_udp(&mut self, io: &mut RunnableIo, cx: &mut Context<'_>) -> io::Result<bool> {
        #[cfg(feature = "sim")]
        if let Some((handoff, binding)) = self.udp.held_receipt {
            use crate::sim_metrics::rtc;
            if !rtc::rtc_udp_release_ready(self.who.connection_id, cx.waker()) {
                return Ok(false);
            }
            self.udp.held_receipt = None;
            assert_eq!(
                self.udp.port.as_ref().map(UdpWritePort::binding),
                Some(binding)
            );
            let receipt = || {
                RtcIngress::Write(RtcWriteResult::Udp {
                    handoff,
                    outcome: net::UdpOutcome::Submitted,
                })
            };
            assert!(self.connection.owns_handoff(handoff.permit));
            assert!(self.connection.accept_ingress(receipt()));
            assert!(!self.connection.owns_handoff(handoff.permit));
            assert!(!self.connection.accept_ingress(receipt()));
            rtc::record_rtc_udp_settled(self.who.connection_id, handoff, binding);
            return Ok(true);
        }
        if let Some(turn) = &mut self.udp.turn {
            #[cfg(feature = "sim")]
            if let Some(handoff) = self.udp.handoff
                && crate::sim_metrics::rtc::pending_write::poll_hold(
                    self.who.connection_id,
                    handoff,
                    || {
                        let active = self.udp.active.load();
                        let Some(write) = active.as_ref() else {
                            pulsebeam_runtime::fatal!("prepared UDP writer is not active");
                        };
                        assert_eq!(write.handoff, Some(handoff));
                        write.drain.clone()
                    },
                    cx.waker(),
                )
            {
                return Ok(false);
            }
            if turn.poll_submit(io, cx)?.is_pending() {
                return Ok(false);
            }
            self.udp.turn = None;
        }
        if let Some(receipt) = &mut self.udp.receipt {
            let Poll::Ready(drain) = Pin::new(receipt).poll(cx) else {
                return Ok(false);
            };
            let drain = drain.map_err(io::Error::other)?;
            self.udp.receipt = None;
            let tracked = self.udp.active.swap(None);
            let handoff = tracked.and_then(|tracked| tracked.handoff);
            let actual = drain
                .submission
                .completions
                .iter()
                .filter_map(|completion| {
                    (completion.permit.is_some() || completion.ticket.is_some())
                        .then_some((completion.permit, completion.ticket))
                });
            if Some(drain.binding) != self.udp.port.as_ref().map(UdpWritePort::binding)
                || !drain.batch.is_empty()
                || drain.submission.completions.is_empty()
                || !actual.eq(handoff.map(|value| (Some(value.permit), Some(value.ticket))))
            {
                return Err(io::Error::other(
                    "RTC UDP drain did not match its submission",
                ));
            }
            self.udp.arena = Some(drain.batch);
            if let Some(handoff) = handoff {
                self.udp.handoff = None;
                for completion in drain.submission.completions {
                    if completion.ticket == Some(handoff.ticket) {
                        #[cfg(feature = "sim")]
                        crate::sim_metrics::rtc::pending_write::record_settlement(
                            self.who.connection_id,
                            handoff,
                            completion.outcome,
                        );
                        #[cfg(feature = "sim")]
                        if completion.outcome == net::UdpOutcome::Submitted {
                            crate::sim_metrics::record_fabric_udp_submission(
                                completion.segment_size,
                            );
                            crate::sim_metrics::record_routing_counter(if drain.via_lane {
                                "rtc_whep_udp_writer_submitted"
                            } else {
                                "rtc_whep_udp_fused_submitted"
                            });
                            if crate::sim_metrics::rtc::hold_rtc_udp_receipt(
                                self.who.connection_id,
                                handoff,
                                drain.binding,
                            ) {
                                self.udp.held_receipt = Some((handoff, drain.binding));
                                // The physical lane has completed; only the owner's receipt is held.
                                continue;
                            }
                        }
                        self.connection
                            .accept_ingress(RtcIngress::Write(RtcWriteResult::Udp {
                                handoff,
                                outcome: completion.outcome,
                            }));
                    }
                }
            }
            #[cfg(feature = "sim")]
            if self.udp.held_receipt.is_some() {
                return Ok(false);
            }
            return Ok(true);
        }
        if self.udp.packets.is_empty() && self.udp.terminal.is_none() {
            return Ok(false);
        }
        let port = self
            .udp
            .port
            .as_ref()
            .ok_or_else(|| io::Error::other("RTC UDP port is missing"))?;
        let mut arena = self
            .udp
            .arena
            .take()
            .ok_or_else(|| io::Error::other("RTC UDP arena is missing"))?;
        // A terminal packet must never share an arena with unclassified
        // control or protected media, even for the same path.
        let terminal_deadline = if let Some(packet) = self.udp.terminal.take() {
            if !arena.stage_image(packet.path, &packet.payload, Default::default()) {
                return Err(io::Error::other(
                    "RTC terminal UDP could not enter its arena",
                ));
            }
            Some(packet.deadline)
        } else {
            while !arena.is_full() && arena.append_from(&mut self.udp.packets) {}
            None
        };
        let handoff = self
            .udp
            .handoff
            .filter(|value| arena.tickets().any(|ticket| ticket == value.ticket));
        if arena.is_empty() || !arena.tickets().eq(handoff.map(|value| value.ticket)) {
            return Err(io::Error::other("RTC UDP batch did not match its handoff"));
        }
        let permission = handoff
            .and_then(|value| {
                self.permissions
                    .get(&(value.permit.branch, value.permit.ingress))
            })
            .cloned();
        let authority = self.authority.clone();
        let stop = self.stop.clone();
        let expiry = Instant::now()
            .checked_add(std::time::Duration::from_millis(100))
            .ok_or_else(|| io::Error::other("RTC UDP write expiry overflow"))?;
        let expiry = terminal_deadline.map_or(expiry, |deadline| deadline.min(expiry));
        let (turn, receipt) = port
            .prepare_scoped(arena, Some(expiry), move |check| {
                if stop.is_cancelled() {
                    return false;
                }
                if terminal_deadline.is_some() {
                    return check.is_none() && authority.is_retiring();
                }
                authority.authorizes_now()
                    && match check {
                        None => true,
                        Some(permit) => {
                            handoff.is_some_and(|value| value.permit == permit)
                                && permission
                                    .as_ref()
                                    .is_some_and(|grant| grant.authorizes(permit))
                        }
                    }
            })
            .map_err(|_| io::Error::other("RTC UDP batch cannot use its bound port"))?;
        self.udp.active.store(Some(
            TrackedUdpWrite {
                handoff,
                drain: receipt.observer(),
            }
            .into(),
        ));
        self.udp.receipt = Some(receipt);
        self.udp.turn = Some(turn);
        io.yield_after_tick(cx);
        Ok(false)
    }

    fn submit_tcp(&mut self, write: PreparedTcpWrite) -> bool {
        use net::tcp::{WriteCompletion, WriteOutcome};
        let route = write.route;
        let ticket = write.ticket;
        let permission = self
            .permissions
            .get(&(ticket.branch, ticket.ingress))
            .cloned();
        let authority = self.authority.clone();
        let stop = self.stop.clone();
        if authority.authorizes_now()
            && permission
                .as_ref()
                .is_some_and(|grant| grant.authorizes(ticket))
        {
            self.active_tcp.store(Some(
                TrackedTcpWrite {
                    route,
                    ticket,
                    writer: write.retirement(),
                }
                .into(),
            ));
            if write
                .authorize_with(move || {
                    !stop.is_cancelled()
                        && authority.authorizes_now()
                        && permission
                            .as_ref()
                            .is_some_and(|grant| grant.authorizes(ticket))
                })
                .submit()
                .is_some()
            {
                #[cfg(feature = "sim")]
                crate::sim_metrics::record_routing_counter("rtc_whep_tcp_enqueued");
                return false;
            }
            self.active_tcp.store(None);
        }
        self.connection
            .accept_ingress(RtcIngress::Write(RtcWriteResult::Tcp {
                route,
                completion: WriteCompletion {
                    ticket,
                    outcome: WriteOutcome::Cancelled,
                },
            }))
    }

    fn settle_tcp(
        &mut self,
        route: FlowRoute,
        completion: net::tcp::WriteCompletion<Handoff>,
    ) -> bool {
        if !self
            .active_tcp
            .load()
            .as_ref()
            .is_some_and(|active| active.route == route && active.ticket == completion.ticket)
        {
            return false;
        }
        self.active_tcp.store(None);
        self.connection
            .accept_ingress(RtcIngress::Write(RtcWriteResult::Tcp { route, completion }))
    }

    fn accept_socket(&mut self, recipient: Recipient, input: SocketInput) -> bool {
        match input {
            SocketInput::Rtc {
                target,
                batch,
                socket,
            } if target == self.target => {
                if socket != target.address.partition() {
                    metrics::counter!("shard_ingress_forwarded").increment(1);
                    #[cfg(feature = "sim")]
                    crate::sim_metrics::record_routing_counter("shard_ingress_forwarded");
                }
                self.connection.accept_ingress(RtcIngress::Udp {
                    destination: target.address,
                    batch,
                    source_shard: socket,
                });
            }
            SocketInput::Tcp(event) => {
                let route = event.route();
                if route.address != self.target.address
                    || route.connection != Some(self.target.connection)
                    || route.recipient != Some(recipient)
                {
                    if let TcpIngress::Adopt { reply, .. } = event {
                        let _ = reply.send(false);
                    }
                    return false;
                }
                match event {
                    TcpIngress::Adopt {
                        ref first_stun,
                        reply,
                        ..
                    } if first_stun.route != route => {
                        let _ = reply.send(false);
                    }
                    TcpIngress::Adopt { ref flow, .. } => {
                        let mut writers: Vec<_> = self
                            .writers
                            .load()
                            .iter()
                            .flat_map(|writers| writers.iter())
                            .filter(|writer| !writer.is_retired())
                            .cloned()
                            .collect();
                        writers.push(flow.retirement());
                        // Publish before checking stop: a concurrent cutoff either sees this
                        // writer, or adoption sees the cutoff and drops the flow without an ack.
                        self.writers.store(Some(writers.into()));
                        if !self.stop.is_cancelled() {
                            self.connection.accept_ingress(event.into());
                        }
                    }
                    TcpIngress::Frame(_) => {
                        self.connection.accept_ingress(event.into());
                    }
                    TcpIngress::WriteCompleted { completion, .. } => {
                        return self.settle_tcp(route, completion);
                    }
                    TcpIngress::Closed { completions, .. } => {
                        let mut settled = false;
                        for completion in completions {
                            settled |= self.settle_tcp(route, completion);
                        }
                        self.connection.accept_ingress(RtcIngress::TcpClosed {
                            route,
                            completions: Vec::new(),
                        });
                        return settled;
                    }
                }
            }
            _ => {}
        }
        false
    }
}

impl RunnableService for RtcOwner {
    fn resident_ports(&self) -> Option<RunnablePorts> {
        Some(self.ports.clone())
    }

    fn poll_runnable(&mut self, io: &mut RunnableIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.stopped.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Ok(()));
        }
        if let Some(activation) = &mut self.activation {
            if std::task::ready!(Pin::new(activation).poll(cx)).is_err() {
                return Poll::Ready(Ok(()));
            }
            self.activation = None;
        }
        let completed_udp = self.poll_udp(io, cx)?;
        if completed_udp {
            self.wake = Some(Instant::now());
            self.media_unblocked |= self.media_deferred;
        }
        if let Some(sending) = &mut self.sending {
            if !std::task::ready!(sending.as_mut().poll(cx)) || self.exited {
                return Poll::Ready(Ok(()));
            }
            self.sending = None;
        }
        let control_ready = std::pin::pin!(self.commands.readable()).poll(cx);
        let feedback_ready = self.feedback.as_mut().is_some_and(|(_, inbox)| {
            matches!(std::pin::pin!(inbox.readable()).poll(cx), Poll::Ready(true))
        });
        // Withdrawing the socket alias does not stop the resident; cutoff does.
        let network_ready = std::pin::pin!(self.inbox.readable()).poll(cx);
        let clock_ready = self.clock.poll_refresh(cx);
        let native_ready = self.connection.poll_native_wakeup(cx);
        if !completed_udp
            && !clock_ready
            && !native_ready
            && control_ready.is_pending()
            && !feedback_ready
            && !matches!(network_ready, Poll::Ready(true))
            && io.poll_deadline(cx, self.wake).is_pending()
        {
            return Poll::Pending;
        }
        if matches!(control_ready, Poll::Ready(false)) {
            return Poll::Ready(Ok(()));
        }
        let mut batch = RtcNotice {
            who: self.who,
            events: EventPipeline::new_bounded(PUBLICATIONS_PER_TURN),
            rtp: Vec::new(),
            admission: None,
            bindings: Vec::new(),
            downshifts: Vec::new(),
            data: Vec::new(),
            retry_media: false,
            tcp_write_completed: false,
            terminal: false,
        };
        for _ in 0..INPUT_BUDGET {
            let Ok(entry) = self.commands.try_recv() else {
                break;
            };
            let (command, _admission) = entry.into_parts();
            match command {
                RtcControl::Input(input) => self.connection.input(input),
                RtcControl::Effect(effect) => {
                    if matches!(
                        effect.effect,
                        crate::participant::ParticipantEffect::TrackUnpublished { .. }
                    ) && let Some((_, inbox)) = &mut self.feedback
                    {
                        inbox.retire(effect.track);
                    }
                    if let Some(offers) = self.connection.apply_routed_effect(effect) {
                        batch.rtp.push(RtpOwnerEvent::Offered(Box::new(offers)));
                    }
                }
                RtcControl::InstallFeedback {
                    track,
                    target,
                    applied,
                } => {
                    if self.authority.authorizes_now()
                        && !applied.is_closed()
                        && self.connection.owns_feedback_source(track, &target)
                    {
                        let (port, inbox) = self.feedback.get_or_insert_with(feedback::channel);
                        let sender = port.bind(track, target);
                        if inbox.install(&sender) {
                            let _ = applied.send(sender);
                        }
                    }
                }
                RtcControl::ReceiverMembership {
                    publication,
                    track,
                    admitted,
                } => {
                    self.connection
                        .set_receiver_membership(publication, track, admitted);
                }
                RtcControl::AttachRtp(install) => {
                    let installed = install.attach(&mut self.connection);
                    batch.rtp.push(RtpOwnerEvent::Attached(Box::new(installed)));
                }
                RtcControl::ObserveDd(observation) => {
                    let DdObservation {
                        source,
                        encoding,
                        at,
                        facts,
                        sample,
                    } = *observation;
                    self.connection
                        .measure_fabric_dd(source, encoding, at, facts, sample);
                }
                RtcControl::Data(control) => self.handle_data_control(*control, &mut batch),
                RtcControl::WakeDataReceiver(publication) => {
                    self.connection.wake_fabric_receiver(publication);
                }
                RtcControl::AttachDataPublisher(install) => {
                    let DataPublisherInstall {
                        preparation,
                        binding,
                    } = *install;
                    let mut sink = batch.events.participant_sink(batch.who);
                    let committed = self.connection.complete_native_fabric_publisher(
                        preparation,
                        binding,
                        &mut sink,
                    );
                    batch.events.settle_fabric_publisher(
                        batch.who.handle,
                        crate::participant::data_fabric::PublisherSettlement {
                            preparation,
                            committed,
                        },
                    );
                }
                RtcControl::DetachRtp(sources) => {
                    for source in sources {
                        self.connection.detach_fabric_media_source(source);
                    }
                }
                RtcControl::Fence(source) => {
                    self.connection.fence_fabric_media(source);
                }
                RtcControl::Refresh { source, ssrc } => {
                    self.connection
                        .request_registered_fabric_refresh(source, ssrc);
                }
                RtcControl::BindWhep {
                    branch,
                    mid,
                    primary,
                    emission,
                } => {
                    if !self
                        .connection
                        .bind_local_rtp_output(branch, mid, primary, emission, false)
                    {
                        return Poll::Ready(Err(io::Error::other(
                            "could not bind registered WHEP output",
                        )));
                    }
                }
                RtcControl::DescribeRtpReceivers { publication, track } => {
                    let mut sink = batch.events.participant_sink(batch.who);
                    self.connection
                        .report_ready_rtp_receivers(publication, track, &mut sink);
                }
                RtcControl::BindRtp(binding) => {
                    let ManagedRtpBinding {
                        fact,
                        branch,
                        emission,
                        requires_dd,
                    } = *binding;
                    let current = self.connection.ready_rtp_receiver(fact.reference);
                    let installed = current.is_some_and(|current| {
                        current.track == fact.track
                            && current.mid == fact.mid
                            && current.primary == fact.primary
                            && current.profile == fact.profile
                            && current.selected == fact.selected
                    }) && self.connection.bind_local_rtp_output(
                        branch,
                        fact.mid,
                        fact.primary,
                        emission,
                        requires_dd,
                    );
                    batch.bindings.push(RtcRtpBindingResult {
                        branch,
                        fact,
                        installed,
                    });
                    if !installed
                        && let Some(current) =
                            current.filter(|current| current.selected != fact.selected)
                    {
                        use crate::participant::event::ParticipantSink;
                        batch
                            .events
                            .participant_sink(batch.who)
                            .stage_local_rtp_receiver(current);
                    }
                }
                RtcControl::ProveDownshift(probe) => {
                    let WanDownshiftProbe {
                        fact,
                        previous,
                        next,
                        old_target,
                        new_target,
                        mut positions,
                    } = *probe;
                    let still_staged = self.connection.staged_fabric_predecessor(next)
                        == Some(previous)
                        && self
                            .connection
                            .ready_rtp_receiver(fact.reference)
                            .is_some_and(|current| {
                                current.track == fact.track
                                    && current.mid == fact.mid
                                    && current.selected == fact.selected
                            });
                    let forces_switch = self
                        .connection
                        .wan_allowed_targets(fact.track, Instant::now())
                        .is_some_and(|(allowed, _)| {
                            allowed & (1 << old_target) == 0 && allowed & (1 << new_target) != 0
                        });
                    if still_staged && forces_switch {
                        positions.retain(|&position| {
                            self.connection
                                .fabric_rtp_forwarded(fact.mid, previous, position)
                        });
                        positions.sort_unstable();
                    } else {
                        positions.clear();
                    }
                    batch.downshifts.push(WanDownshiftResult {
                        previous,
                        next,
                        positions,
                    });
                }
                RtcControl::RetireRtp(branch) => {
                    self.permissions
                        .retain(|(installed, _), _| *installed != branch);
                    self.connection.retire_fabric_rtp_scope(branch);
                }
                RtcControl::DiscardRtp(branch) => {
                    if let Some(scope) = branch.scope() {
                        self.connection.discard_pending_fabric_rtp(scope);
                    }
                }
                RtcControl::Rtp(offer) => {
                    if batch.admission.is_some() {
                        return Poll::Ready(Err(io::Error::other("overlapping WHEP admission")));
                    }
                    let RtcRtpOffer {
                        branch,
                        sequence,
                        offer,
                        video,
                        permission,
                    } = *offer;
                    let key = (branch, offer.evidence.ingress);
                    let settled = if permission.route.key() == key && permission.is_live() {
                        let settled = self.connection.accept_owned_fabric_rtp(
                            branch,
                            offer,
                            video,
                            Instant::now(),
                        );
                        if matches!(&settled, Ok(OwnedRtpAdmission::Queued { .. })) {
                            if !self.permissions.contains_key(&key) {
                                self.permissions
                                    .retain(|_, permission| permission.is_live());
                            }
                            self.permissions.insert(key, permission);
                        }
                        settled
                    } else {
                        Err(crate::rtp::fabric_egress::AdmissionError::Rtc(
                            pulsebeam_rtc::WriteError::InvalidState,
                        ))
                    };
                    self.media_deferred |= matches!(
                        &settled,
                        Err(crate::rtp::fabric_egress::AdmissionError::Rtc(
                            pulsebeam_rtc::WriteError::WouldBlock
                        ))
                    );
                    batch.admission = Some(RtcRtpAdmission {
                        branch,
                        sequence,
                        settled,
                    });
                }
            }
        }
        for _ in 0..INPUT_BUDGET {
            match self.inbox.try_take() {
                IngressRead::Empty => break,
                IngressRead::Revoked => {}
                IngressRead::Ready(recipient, input) => {
                    batch.tcp_write_completed |= self.accept_socket(recipient, input);
                }
            }
        }
        let now = Instant::now();
        if feedback_ready && let Some((_, inbox)) = &mut self.feedback {
            let authorized = self.authority.authorizes_now();
            inbox.drain(INPUT_BUDGET, now, |track, target, packet| {
                if authorized {
                    self.connection.on_reverse(track, target, packet);
                }
            });
        }
        let mut sink = batch.events.participant_sink(batch.who);
        let data_time =
            crate::participant::data_fabric::DataTime::from_reference(self.clock.now(now));
        sink.set_clock(data_time, Some(self.clock.snapshot()));
        let mut tcp = None;
        match self.connection.poll(now, &mut sink) {
            ConnectionTurn::WakeAt(deadline) => self.wake = Some(deadline),
            ConnectionTurn::Exited => {
                self.exited = true;
                batch.terminal = true;
            }
            ConnectionTurn::ProtectedWrite { ticket, .. } => {
                self.wake = None;
                match self.connection.prepare_handoff(ticket) {
                    Some(PreparedHandoff::Udp(handoff)) => {
                        debug_assert!(self.udp.handoff.is_none());
                        self.udp.handoff = Some(handoff);
                    }
                    Some(PreparedHandoff::Tcp(write)) => tcp = Some(write),
                    None => self.wake = Some(Instant::now()),
                }
            }
            ConnectionTurn::WaitingForWrite => self.wake = None,
        }
        self.connection.drain_network(&mut self.udp);
        if let Some(write) = tcp
            && self.submit_tcp(*write)
        {
            self.wake = Some(Instant::now());
        }
        self.media_unblocked |= batch.tcp_write_completed && self.media_deferred;
        batch.retry_media = std::mem::take(&mut self.media_unblocked) && self.media_deferred;
        if batch.retry_media {
            self.media_deferred = false;
        }
        if self.exited
            || batch.retry_media
            || batch.tcp_write_completed
            || batch.admission.is_some()
            || !batch.rtp.is_empty()
            || !batch.bindings.is_empty()
            || !batch.downshifts.is_empty()
            || !batch.data.is_empty()
            || batch.events.has_pending()
        {
            let output = self.output.clone();
            let mut sending = Box::pin(async move {
                output
                    .send(RtcMessage::Owner(
                        batch.who,
                        RtcOwnerEvent::Notice(Box::new(batch)),
                    ))
                    .await
                    .is_ok()
            });
            match sending.as_mut().poll(cx) {
                Poll::Pending => self.sending = Some(sending),
                Poll::Ready(accepted) if !accepted || self.exited => return Poll::Ready(Ok(())),
                Poll::Ready(_) => {}
            }
        }
        io.yield_after_tick(cx);
        Poll::Pending
    }
}
