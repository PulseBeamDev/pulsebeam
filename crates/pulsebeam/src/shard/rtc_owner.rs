use std::{
    future::Future,
    io,
    num::NonZeroUsize,
    pin::Pin,
    task::{Context, Poll},
};

use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{
    rt::{
        PreparedUdpWrite, ResidentReceiver, ResidentSender, RunnableIo, RunnableJoin,
        RunnablePorts, RunnableRegistrar, RunnableService,
    },
    sync::CancellationToken,
    time::Instant,
};

use crate::{
    clock::reference::Snapshot,
    ice_tcp::{PreparedTcpWrite, WriterRetirement},
    participant::{
        Connection, ConnectionTurn, ParticipantInput,
        batcher::{AppendStatus, Handoff, NetworkEgress, OwnedPacketQueue},
        effect::ApplyEffect,
        media_authority::MediaAuthority,
        transport::{PreparedHandoff, RtcIngress, RtcWriteResult, UdpHandoff},
    },
};

use super::{
    events::{EventPipeline, ParticipantBinding},
    router::{FabricLocalBranch, FabricSourceHandle},
    rtc_sources::{RtpOwnerEvent, RtpPublicationInstall, RtpSourceHandles},
};
use crate::{
    entity::PublicationKey,
    keys::TrackHandle,
    media::Mid,
    route::fabric::local::{Emission, OwnedRtpOffer},
};

pub(super) const INPUT_CAPACITY: NonZeroUsize = NonZeroUsize::new(32).unwrap();
const INPUT_BUDGET: usize = 8;
const PUBLICATIONS_PER_TURN: usize = 128;

pub(super) enum RtcControl {
    Input(ParticipantInput),
    Effect(ApplyEffect),
    ReceiverMembership {
        publication: PublicationKey,
        track: TrackHandle,
        admitted: bool,
    },
    AttachRtp(Box<RtpPublicationInstall>),
    AttachDataPublisher(Box<DataPublisherInstall>),
    DetachRtp(RtpSourceHandles),
    Fence(FabricSourceHandle),
    Refresh {
        source: crate::shard::router::FabricSourceHandle,
        ssrc: u32,
    },
    BindWhep {
        branch: FabricLocalBranch,
        mid: Mid,
        primary: u32,
        emission: Emission,
    },
    RetireWhep(FabricLocalBranch),
    Rtp(Box<WhepOffer>),
    Clock(Snapshot),
}

pub(super) enum RtcMessage {
    Batch(Box<RtcOutput>),
    Joined(ParticipantBinding),
}

pub(super) struct DataPublisherInstall {
    pub(super) preparation: crate::participant::data_fabric::PublisherPreparation,
    pub(super) binding: Option<crate::participant::data_fabric::DataPublisherBinding>,
}

pub(super) struct WhepOffer {
    pub(crate) branch: FabricLocalBranch,
    pub(crate) sequence: u64,
    pub(crate) offer: OwnedRtpOffer,
}

pub(super) struct WhepAdmission {
    pub(crate) branch: FabricLocalBranch,
    pub(crate) sequence: u64,
    pub(crate) settled:
        Result<Option<FabricLocalBranch>, crate::rtp::fabric_egress::AdmissionError>,
}

pub(super) struct RtcOutput {
    pub(super) who: ParticipantBinding,
    pub(super) events: EventPipeline,
    pub(super) rtp: Vec<RtpOwnerEvent>,
    pub(super) udp: OwnedPacketQueue,
    pub(super) udp_handoff: Option<UdpHandoff>,
    pub(super) admission: Option<WhepAdmission>,
    pub(super) tcp: Option<Box<PreparedTcpWrite>>,
    pub(super) terminal: bool,
}

impl NetworkEgress for RtcOutput {
    fn append_udp(&mut self, packets: &mut OwnedPacketQueue) -> AppendStatus {
        if packets.transfer_to_empty(&mut self.udp) {
            AppendStatus::Drained
        } else {
            AppendStatus::Full
        }
    }

    fn flush(&mut self) -> bool {
        false
    }
}

enum OutputCredit {
    Recycle(Box<RtcOutput>),
    Submit(PreparedUdpWrite<Handoff>),
}

pub(super) struct RtcLink {
    ingress: ResidentSender<RtcIngress>,
    control: ResidentSender<RtcControl>,
    writes: mailbox::Sender<RtcWriteResult>,
    recycle: mailbox::Sender<OutputCredit>,
    stop: CancellationToken,
    writers: Vec<WriterRetirement>,
}

impl RtcLink {
    pub(super) fn register(
        registrar: &RunnableRegistrar,
        worker: usize,
        reserved: &mut Option<pulsebeam_runtime::rt::ResidentReservation>,
        who: ParticipantBinding,
        clock: Option<Snapshot>,
        output: mailbox::Sender<RtcMessage>,
        take: impl FnOnce() -> Option<(Connection, MediaAuthority)>,
    ) -> io::Result<(Self, RunnableJoin, MediaAuthority)> {
        let ports = RunnablePorts::new(NonZeroUsize::new(3).unwrap());
        let (ingress, inbox) = ports.mailbox(INPUT_CAPACITY)?;
        let (control, commands) = ports.mailbox(INPUT_CAPACITY)?;
        // RTC offers at most one protected handoff at a time.
        let (writes, write_results) = mailbox::bounded(NonZeroUsize::MIN);
        let (recycle, return_path) = mailbox::bounded(NonZeroUsize::MIN);
        let stop = CancellationToken::new();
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
        let (registration, (authority, writers)) =
            registrar.try_register_reserved(reserved, || {
                let (connection, authority) = take()
                    .ok_or_else(|| io::Error::other("inline RTC connection no longer present"))?;
                let writers = connection.tcp_writers();
                Ok((
                    RtcOwner {
                        connection,
                        ports,
                        inbox,
                        commands,
                        write_results,
                        return_path,
                        output,
                        prepared_udp: None,
                        batch: Some(Box::new(RtcOutput {
                            who,
                            events: EventPipeline::with_capacity(PUBLICATIONS_PER_TURN),
                            rtp: Vec::new(),
                            udp: OwnedPacketQueue::with_capacity(1),
                            udp_handoff: None,
                            admission: None,
                            tcp: None,
                            terminal: false,
                        })),
                        clock,
                        stopped: Box::pin(stop.clone().cancelled_owned()),
                        wake: Some(Instant::now()),
                        exited: false,
                    },
                    (authority, writers),
                ))
            })?;
        Ok((
            Self {
                ingress,
                control,
                writes,
                recycle,
                stop,
                writers,
            },
            registration.into_join(),
            authority,
        ))
    }

    pub(super) fn ingress(&mut self, input: RtcIngress) -> bool {
        if let RtcIngress::Write(result) = input {
            let accepted = self.writes.try_send(result).is_ok();
            if !accepted {
                self.stop();
            }
            return accepted;
        }
        let discardable = matches!(&input, RtcIngress::Udp { .. } | RtcIngress::AdoptTcp { .. });
        let retirement = match &input {
            RtcIngress::AdoptTcp { flow, .. } => Some(flow.retirement()),
            _ => None,
        };
        if self.ingress.try_send(input).is_ok() {
            if let Some(retirement) = retirement {
                self.writers.retain(|writer| !writer.is_retired());
                self.writers.push(retirement);
            }
            true
        } else {
            if !discardable {
                self.stop();
            }
            false
        }
    }

    pub(super) fn send(&self, control: RtcControl) -> bool {
        if self.control.try_send(control).is_ok() {
            true
        } else {
            self.stop();
            false
        }
    }

    pub(super) fn recycle(&self, batch: Box<RtcOutput>) {
        let _ = self.recycle.try_send(OutputCredit::Recycle(batch));
    }

    pub(super) fn submit_udp(&self, turn: PreparedUdpWrite<Handoff>) {
        if self.recycle.try_send(OutputCredit::Submit(turn)).is_err() {
            self.stop();
        }
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.stop.is_cancelled()
    }

    pub(super) fn stop(&self) {
        self.stop.cancel();
        self.ingress.close();
        self.control.close();
        self.writes.close();
        self.recycle.close();
        for writer in &self.writers {
            writer.cancel();
        }
    }

    pub(super) fn writer(&self) -> Option<&WriterRetirement> {
        self.writers.iter().find(|writer| !writer.is_retired())
    }
}

struct RtcOwner {
    connection: Connection,
    ports: RunnablePorts,
    inbox: ResidentReceiver<RtcIngress>,
    commands: ResidentReceiver<RtcControl>,
    write_results: mailbox::Receiver<RtcWriteResult>,
    return_path: mailbox::Receiver<OutputCredit>,
    output: mailbox::Sender<RtcMessage>,
    prepared_udp: Option<PreparedUdpWrite<Handoff>>,
    batch: Option<Box<RtcOutput>>,
    clock: Option<Snapshot>,
    stopped: Pin<Box<dyn Future<Output = ()> + Send>>,
    wake: Option<Instant>,
    exited: bool,
}

impl RtcOwner {
    fn publish(&mut self, cx: &mut Context<'_>, io: &mut RunnableIo) -> Poll<io::Result<()>> {
        let Some(batch) = self.batch.take() else {
            return Poll::Ready(Err(io::Error::other("RTC owner lost its output slot")));
        };
        match self.output.try_send(RtcMessage::Batch(batch)) {
            Ok(()) if self.exited => return Poll::Ready(Ok(())),
            Ok(()) => {}
            Err(mailbox::TrySendError::Full(_)) => {
                return Poll::Ready(Err(io::Error::other(
                    "RTC output lane exhausted its reserved credits",
                )));
            }
            Err(mailbox::TrySendError::Closed(_)) => return Poll::Ready(Ok(())),
        }
        io.yield_after_tick(cx);
        Poll::Pending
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
        while self.batch.is_none() {
            if let Some(turn) = &mut self.prepared_udp {
                std::task::ready!(turn.poll_submit(io, cx))?;
                self.prepared_udp = None;
            }
            let Some(credit) = std::task::ready!(std::pin::pin!(self.return_path.recv()).poll(cx))
            else {
                return Poll::Ready(Ok(()));
            };
            match credit {
                OutputCredit::Recycle(batch) => self.batch = Some(batch),
                OutputCredit::Submit(turn) => self.prepared_udp = Some(turn),
            }
        }
        let write_ready = std::pin::pin!(self.write_results.readable()).poll(cx);
        let completed_write = self
            .write_results
            .try_recv()
            .ok()
            .is_some_and(|result| self.connection.accept_ingress(RtcIngress::Write(result)));
        let control_ready = std::pin::pin!(self.commands.readable()).poll(cx);
        let network_ready = std::pin::pin!(self.inbox.readable()).poll(cx);
        if !completed_write
            && control_ready.is_pending()
            && network_ready.is_pending()
            && io.poll_deadline(cx, self.wake).is_pending()
        {
            return Poll::Pending;
        }
        if matches!(control_ready, Poll::Ready(false))
            || matches!(network_ready, Poll::Ready(false))
            || matches!(write_ready, Poll::Ready(false))
        {
            return Poll::Ready(Ok(()));
        }
        let Some(batch) = self.batch.as_mut() else {
            return Poll::Ready(Err(io::Error::other("RTC output slot was not returned")));
        };
        for _ in 0..INPUT_BUDGET {
            let Ok(entry) = self.commands.try_recv() else {
                break;
            };
            let (command, _admission) = entry.into_parts();
            match command {
                RtcControl::Input(input) => self.connection.input(input),
                RtcControl::Effect(effect) => {
                    if let Some(offers) = self.connection.apply_routed_effect(effect) {
                        batch.rtp.push(RtpOwnerEvent::Offered(Box::new(offers)));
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
                RtcControl::RetireWhep(branch) => {
                    self.connection.retire_fabric_rtp_scope(branch);
                }
                RtcControl::Rtp(offer) => {
                    if batch.admission.is_some() {
                        return Poll::Ready(Err(io::Error::other("overlapping WHEP admission")));
                    }
                    let WhepOffer {
                        branch,
                        sequence,
                        offer,
                    } = *offer;
                    batch.admission = Some(WhepAdmission {
                        branch,
                        sequence,
                        settled: self.connection.accept_owned_whep_rtp(
                            branch,
                            offer,
                            Instant::now(),
                        ),
                    });
                }
                RtcControl::Clock(clock) => self.clock = Some(clock),
            }
        }
        for _ in 0..INPUT_BUDGET {
            let Ok(entry) = self.inbox.try_recv() else {
                break;
            };
            let (input, _admission) = entry.into_parts();
            self.connection.accept_ingress(input);
        }
        let mut sink = batch.events.participant_sink(batch.who);
        sink.media_clock = self.clock.as_ref();
        match self.connection.poll(Instant::now(), &mut sink) {
            ConnectionTurn::WakeAt(deadline) => self.wake = Some(deadline),
            ConnectionTurn::Exited => {
                self.exited = true;
                batch.terminal = true;
            }
            ConnectionTurn::ProtectedWrite { ticket, .. } => {
                // The execution owner prepares bytes; the shard still authorizes submission.
                self.wake = None;
                match self.connection.prepare_handoff(ticket) {
                    Some(PreparedHandoff::Udp(handoff)) => batch.udp_handoff = Some(handoff),
                    Some(PreparedHandoff::Tcp(write)) => batch.tcp = Some(write),
                    None => self.wake = Some(Instant::now()),
                }
            }
            ConnectionTurn::WaitingForWrite => self.wake = None,
        }
        self.connection.drain_network(batch.as_mut());
        if self.exited
            || batch.admission.is_some()
            || !batch.rtp.is_empty()
            || batch.events.has_pending()
            || batch.tcp.is_some()
            || !batch.udp.is_empty()
        {
            return self.publish(cx, io);
        }
        io.yield_after_tick(cx);
        Poll::Pending
    }
}
