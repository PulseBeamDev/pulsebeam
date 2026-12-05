use std::{
    future::Future,
    io,
    num::NonZeroUsize,
    pin::{Pin, pin},
    sync::atomic::Ordering,
    task::{Context, Poll},
};

use pulsebeam_agent_quic::{
    records::{Datagram, DatagramKind, Denial},
    transport::{DatagramAdmission, server::ServerAssociation},
};
use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{
    rt::{IngressInbox, IngressRead, RunnableIo, RunnableService, UdpWritePort},
    sync::oneshot,
    time::Instant,
};

use crate::{
    control::{
        api::creation::Delivery,
        controller::{AdmissionCommand, ControllerCommand, quic_redeem},
    },
    entity::{ConnectionId, ConnectionScope, ParticipantId},
    id::ShardId,
    native_quic::{
        authority::WireAuthority,
        bootstrap::{Aliases, ConnectionHandle, Started},
        output::{OutputFrontier, OutputPermit, OutputSlot},
        stream::{self, Progress, Stream},
    },
    participant::batcher::Handoff,
    quic_routes::{AssociationBinding, BootstrapId},
    route::NodeTransportAddress,
    shard::participants::QuicGrant,
    socket_ingress::SocketInput,
};

use crate::shard::quic::{
    ApplicationOutput, ApplicationProgress, Feedback, FeedbackOffer, FeedbackResult,
    OutputAuthority,
    data::{FabricInput, Ingress, IngressGrants},
    receivers::{ReceiverChange, ResidentEgress},
};

type Association = ServerAssociation<OutputAuthority>;
type Reply = oneshot::Receiver<Result<Delivery, Denial>>;

#[expect(
    clippy::disallowed_types,
    reason = "per-association redemption gate shared with the installation path, written by the resident only at admission"
)]
pub(crate) type Redemption = std::sync::Arc<std::sync::atomic::AtomicBool>;

pub(crate) struct Install {
    pub association: ConnectionHandle,
    pub bootstrap: BootstrapId,
    pub connection: ConnectionId,
    pub participant: ParticipantId,
    pub transport: NodeTransportAddress,
    pub handoff: Box<crate::control::native::handoff::EndpointHandoff>,
    pub grant: QuicGrant,
    pub scope: ConnectionScope,
    pub ack: oneshot::Sender<bool>,
}

// Authentication arrives on this association's existing activation slot.
// The resident consumes Install before Fabric can send Activate.
pub(crate) enum AdmissionStep {
    Install(Box<Install>),
    Activate(mailbox::Receiver<()>),
}

#[derive(Clone)]
pub(crate) struct InstallPort(mailbox::Sender<AdmissionStep>);

impl InstallPort {
    pub fn new(activation: &mailbox::Sender<AdmissionStep>) -> Self {
        Self(activation.clone())
    }

    pub fn offer(self, install: Box<Install>) {
        // On failure, dropping Install closes the unanswered receipt.
        let _ = self.0.try_send(AdmissionStep::Install(install));
    }
}

#[allow(
    clippy::large_enum_variant,
    reason = "Install is boxed; application work uses the existing inline queue slot without a per-turn allocation"
)]
pub(crate) enum FabricRequest {
    Install(Box<Install>),
    Application(FabricWork),
}

pub(crate) struct TransportStatus {
    pub application_ready: bool,
    pub datagram_writable: bool,
    pub admitted: bool,
    pub closing: bool,
    pub closed: bool,
    pub authorities: Vec<OutputAuthority>,
    pub applied: Option<u64>,
}

pub(crate) struct FabricWork {
    pub handle: ConnectionHandle,
    pub response: Option<Delivery>,
    pub datagrams: arrayvec::ArrayVec<FabricInput, 2>,
    pub datagram_work: bool,
    pub input: Option<stream::Input>,
    pub progress: ApplicationProgress,
    pub status: TransportStatus,
}

pub(crate) struct FabricCompletion {
    pub output: ApplicationOutput,
    pub ingress: Option<IngressGrants>,
    pub receiver_changes: Vec<ReceiverChange>,
    pub datagram_budget: usize,
    pub signaling_deadline: Option<Instant>,
    pub runnable: bool,
    pub close: bool,
    pub ack_cutoff: bool,
    pub permit: OutputPermit,
    pub grants: Vec<(OutputAuthority, WireAuthority)>,
}

pub(crate) struct Channels {
    pub ready: mailbox::Sender<()>,
    pub completion: mailbox::Sender<FabricCompletion>,
    pub binding: AssociationBinding,
    pub frontier: OutputFrontier,
    pub redeeming: Redemption,
    pub activation: mailbox::Sender<AdmissionStep>,
}

pub(crate) struct Owner {
    activation: mailbox::Receiver<AdmissionStep>,
    install: Option<InstallPort>,
    signaling_ready: Option<mailbox::Receiver<()>>,
    handle: ConnectionHandle,
    aliases: Aliases,
    home: ShardId,
    controller: mailbox::Sender<ControllerCommand>,
    redeeming: Redemption,
    ingress: IngressInbox<SocketInput>,
    ready: mailbox::Receiver<()>,
    completed: mailbox::Receiver<FabricCompletion>,
    fabric: mailbox::Sender<FabricRequest>,
    port: Box<Association>,
    active: bool,
    awaiting_fabric: bool,
    response: Option<Result<Delivery, Denial>>,
    input: Ingress,
    egress: ResidentEgress,
    datagram_budget: usize,
    progress: ApplicationProgress,
    grants: Vec<(OutputAuthority, WireAuthority)>,
    applied: Option<u64>,
    stream: Stream,
    output: OutputSlot,
    frontier: OutputFrontier,
    writer: UdpWritePort<Handoff>,
    again: bool,
    reply: Option<Reply>,
    app_deadline: Option<Instant>,
}

impl Owner {
    pub fn pair(
        Started(handle, aliases, port): Started<OutputAuthority>,
        fabric: mailbox::Sender<FabricRequest>,
        ingress: IngressInbox<SocketInput>,
        writer: UdpWritePort<Handoff>,
        home: ShardId,
        controller: mailbox::Sender<ControllerCommand>,
    ) -> (Channels, Self) {
        let (wake, ready) = mailbox::bounded(NonZeroUsize::MIN);
        let (completion, completed) = mailbox::bounded(NonZeroUsize::MIN);
        let (activate, activation) = mailbox::bounded(NonZeroUsize::MIN);
        let install = InstallPort::new(&activate);
        let binding = aliases.binding().clone();
        let redeeming = Redemption::default();
        let frontier = OutputFrontier::default();
        (
            Channels {
                ready: wake,
                completion,
                binding,
                frontier: frontier.clone(),
                redeeming: redeeming.clone(),
                activation: activate,
            },
            Self {
                activation,
                install: Some(install),
                signaling_ready: None,
                handle,
                aliases,
                home,
                controller,
                redeeming,
                ingress,
                ready,
                completed,
                fabric,
                port,
                active: false,
                awaiting_fabric: false,
                response: None,
                input: Ingress::default(),
                egress: ResidentEgress::default(),
                datagram_budget: 0,
                progress: ApplicationProgress::default(),
                grants: Vec::new(),
                applied: None,
                stream: Stream::default(),
                output: OutputSlot::default(),
                frontier,
                writer,
                again: true,
                reply: None,
                app_deadline: None,
            },
        )
    }

    fn flush_stream(
        &mut self,
        completion: &mut FabricCompletion,
        now: Instant,
    ) -> Result<bool, ()> {
        if self.port.is_closing() || !self.port.application_ready() {
            return Ok(false);
        }
        if completion
            .signaling_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            return Err(());
        }
        if let Some((record, tag)) = completion.output.stream.take() {
            if !live(&self.grants, tag) {
                return Err(());
            }
            self.stream.offer(&mut self.port, record, tag)?;
        }
        let progress = self
            .stream
            .flush(&mut self.port, std::time::Instant::now())?;
        if matches!(progress, Progress::Idle) {
            return Ok(false);
        }
        if matches!(progress, Progress::State) {
            self.app_deadline = None;
        }
        self.progress.stream = Some((progress, now));
        Ok(true)
    }

    fn apply_fabric(&mut self, mut completion: FabricCompletion) -> io::Result<()> {
        let now = Instant::now();
        self.grants = std::mem::take(&mut completion.grants);
        if let Some(grants) = completion.ingress.take() {
            self.input.install(grants);
        }
        for change in completion.receiver_changes.drain(..) {
            self.egress.apply(change);
        }
        self.datagram_budget = completion.datagram_budget;
        self.app_deadline = completion.signaling_deadline;
        self.port.fence_output(|tag| live(&self.grants, tag));
        if completion.close {
            self.port.close();
        }
        let progressed = match self.flush_stream(&mut completion, now) {
            Ok(progressed) => progressed,
            Err(()) => {
                self.port.close();
                true
            }
        };
        self.progress.feedback = completion.output.feedback.take().map(|offer| {
            let result = admit_feedback(&mut self.port, &self.grants, &offer, now);
            FeedbackResult { offer, result }
        });
        let report_work = self.port.datagram_writable()
            && self.egress.poll_report(now, |offer| {
                admit_feedback(&mut self.port, &self.grants, &offer, now)
            });
        if !self.port.is_closing()
            && let Some(write) = &mut completion.output.receiver
            && live(&self.grants, write.authority())
            && self.egress.admit(write, now, |sender, tag| {
                self.port
                    .offer_packet_authorized(sender, now.into_std(), tag)
            })
        {
            self.port.retire_output();
        }
        self.progress.receiver = completion.output.receiver;
        let current = completion.permit.is_current();
        self.applied = current.then(|| completion.permit.attempt());
        self.output.drive(
            &mut self.port,
            &self.writer,
            self.aliases.binding().clone(),
            completion.permit,
            self.app_deadline,
            |tag| {
                self.grants
                    .iter()
                    .find(|(granted, _)| *granted == tag)
                    .map(|(_, grant)| grant.clone())
            },
        )?;
        self.again = completion.ack_cutoff
            || !current
            || progressed
            || report_work
            || self.progress.receiver.is_some()
            || self.progress.feedback.is_some()
            || self.port.is_closed()
            || (self.port.is_admitted() && self.port.application_ready() && completion.runnable);
        self.awaiting_fabric = false;
        Ok(())
    }
}

fn admit_feedback(
    port: &mut Association,
    grants: &[(OutputAuthority, WireAuthority)],
    offer: &FeedbackOffer,
    now: Instant,
) -> Result<(), DatagramAdmission> {
    if now >= offer.deadline || port.is_closing() || !live(grants, offer.authority) {
        return Err(DatagramAdmission::Unsupported);
    }
    let pli;
    let report;
    let payload: &[u8] = match offer.body {
        Feedback::Refresh(value) => {
            pli = value.encode();
            &pli
        }
        Feedback::SenderReport(value) => {
            report = value.encode();
            &report
        }
    };
    port.offer_datagram_authorized(
        Datagram {
            kind: DatagramKind::Rtcp,
            binding: offer.binding,
            payload,
        },
        offer.authority,
    )
}

fn live(grants: &[(OutputAuthority, WireAuthority)], tag: OutputAuthority) -> bool {
    grants
        .iter()
        .any(|(granted, grant)| *granted == tag && grant.is_live())
}

impl RunnableService for Owner {
    fn poll_runnable(&mut self, io: &mut RunnableIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.awaiting_fabric {
            let Some(completion) = std::task::ready!(pin!(self.completed.recv()).poll(cx)) else {
                return Poll::Ready(Ok(()));
            };
            self.apply_fabric(completion)?;
        }
        self.again |= std::task::ready!(self.output.poll_settle(&mut self.port, io, cx))?;
        self.frontier.finish()?;
        let kicked = match pin!(self.ready.recv()).poll(cx) {
            Poll::Ready(None) => return Poll::Ready(Ok(())),
            Poll::Ready(Some(())) => true,
            Poll::Pending => false,
        };
        let packet = match pin!(self.ingress.recv()).poll(cx) {
            Poll::Ready(Some(packet)) => Some(packet),
            Poll::Pending => None,
            Poll::Ready(None) => return Poll::Ready(Ok(())),
        };
        let response = self.reply.as_mut().and_then(|reply| {
            if let Poll::Ready(result) = Pin::new(reply).poll(cx) {
                Some(result.unwrap_or(Err(Denial::AttemptUnavailable)))
            } else {
                None
            }
        });
        if response.is_some() {
            self.reply = None;
            self.redeeming.store(false, Ordering::Release);
        }
        let port = &mut self.port;
        let has_response = response.is_some();
        if let Some(response) = response {
            self.response = Some(response);
        }
        let mut install = None;
        let control_work = if let Some(ready) = &mut self.signaling_ready {
            let ready = pin!(ready.recv()).poll(cx);
            match ready {
                Poll::Ready(Some(())) => true,
                Poll::Ready(None) => {
                    self.signaling_ready = None;
                    false
                }
                Poll::Pending => false,
            }
        } else if !self.active {
            match pin!(self.activation.recv()).poll(cx) {
                Poll::Ready(Some(AdmissionStep::Install(request))) => {
                    install = Some(request);
                    true
                }
                Poll::Ready(Some(AdmissionStep::Activate(ready))) => {
                    self.signaling_ready = Some(ready);
                    self.active = true;
                    true
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => false,
            }
        } else {
            false
        };
        let transport_now = std::time::Instant::now();
        let runtime_now = Instant::now();
        // The runtime timer and the QUIC clock can disagree in simulation.
        // Arm from the remaining time so an early wake cannot spin the owner.
        let transport_deadline = port.next_deadline().and_then(|deadline| {
            runtime_now.checked_add(deadline.saturating_duration_since(transport_now))
        });
        let timer = io
            .poll_deadline(
                cx,
                transport_deadline
                    .into_iter()
                    .chain(self.app_deadline)
                    .min(),
            )
            .is_ready();
        if !(self.again || kicked || control_work || packet.is_some() || has_response || timer) {
            return Poll::Pending;
        }
        let received = match packet {
            Some(IngressRead::Ready(
                _,
                SocketInput::Native {
                    target,
                    datagram,
                    #[cfg(feature = "sim")]
                    socket,
                },
            )) => {
                #[cfg(feature = "sim")]
                if socket != self.home {
                    crate::sim_metrics::record_routing_counter("quic_wrong_ingress_received");
                }
                self.aliases.receive(port, target, datagram, runtime_now)
            }
            _ => false,
        };
        port.tick(transport_now);
        if let Some(install) = install
            && !port.is_closing()
            && self.reply.is_some()
            && install.association == self.handle
            && install.bootstrap == self.aliases.binding().bootstrap()
            && install.transport.shard() == self.home
        {
            // A rejected enqueue drops the install receipt; the controller
            // settles the reservation and replies with a denial.
            let _ = self.fabric.try_send(FabricRequest::Install(install));
        }
        if port.is_closing() && !self.active {
            self.redeeming.store(false, Ordering::Release);
        }
        if !port.is_closing() {
            match port.take_admit(transport_now) {
                Ok(Some(body)) => {
                    let Some(install) = self.install.take() else {
                        return Poll::Ready(Err(io::Error::other("repeated QUIC redemption")));
                    };
                    let (reply, receipt) = oneshot::channel();
                    self.redeeming.store(true, Ordering::Release);
                    let command = AdmissionCommand::redeem_quic(quic_redeem::Command {
                        shard: self.home,
                        association: self.handle,
                        bootstrap: self.aliases.binding().bootstrap(),
                        body,
                        install,
                        reply,
                    });
                    if self.controller.try_send(command.into()).is_ok() {
                        self.reply = Some(receipt);
                    } else {
                        self.redeeming.store(false, Ordering::Release);
                        port.close();
                    }
                }
                Ok(None) => {}
                Err(_) => port.close(),
            }
        }
        port.fence_output(|tag| live(&self.grants, tag));
        self.aliases.maintain(port, runtime_now);
        if !port.is_closing()
            && port.application_ready()
            && matches!(self.response, Some(Err(_)))
            && let Some(Err(denial)) = self.response.take()
            && self.stream.deny(port, denial).is_err()
        {
            port.close();
        }
        if !self.active {
            if !port.is_closing()
                && port.application_ready()
                && self.stream.flush(port, transport_now).is_err()
            {
                port.close();
            }
            if port.is_closed() {
                return Poll::Ready(Ok(()));
            }
            let permit = self.frontier.offer()?;
            self.output.drive(
                port,
                &self.writer,
                self.aliases.binding().clone(),
                permit,
                None,
                |_| None,
            )?;
            self.again = false;
            io.yield_after_tick(cx);
            return Poll::Pending;
        }
        let mut datagrams = arrayvec::ArrayVec::new();
        let mut datagram_work = false;
        if port.is_admitted() && !port.is_closing() {
            let budget = self.datagram_budget.min(if received { 2 } else { 1 });
            for _ in 0..budget {
                let Some(datagram) =
                    port.read_native_datagram(|datagram| self.input.qualify(datagram, runtime_now))
                else {
                    break;
                };
                datagram_work = true;
                if let Ok(Some(datagram)) = datagram {
                    datagrams.push(datagram);
                }
            }
        }
        let input = if port.is_closing() {
            None
        } else {
            match self.stream.read(port, transport_now) {
                Ok(input) => input,
                Err(()) => {
                    port.close();
                    None
                }
            }
        };
        let mut authorities = Vec::new();
        let mut remember = |tag| {
            if !authorities.contains(&tag) {
                authorities.push(tag);
            }
        };
        port.with_send_authorities(&mut remember);
        self.egress.report_authorities(&mut remember);
        let response = if port.application_ready() && matches!(self.response, Some(Ok(_))) {
            self.response.take().and_then(Result::ok)
        } else {
            None
        };
        let work = FabricWork {
            handle: self.handle,
            response,
            datagrams,
            datagram_work,
            input,
            progress: std::mem::take(&mut self.progress),
            status: TransportStatus {
                application_ready: port.application_ready(),
                datagram_writable: port.datagram_writable(),
                admitted: port.is_admitted(),
                closing: port.is_closing(),
                closed: port.is_closed(),
                authorities,
                applied: self.applied.take(),
            },
        };
        match self.fabric.try_send(FabricRequest::Application(work)) {
            Ok(()) => {
                self.awaiting_fabric = true;
                io.yield_after_tick(cx);
                Poll::Pending
            }
            Err(mailbox::TrySendError::Closed(_)) => Poll::Ready(Ok(())),
            Err(mailbox::TrySendError::Full(_)) => {
                Poll::Ready(Err(io::Error::other("native Fabric work queue exhausted")))
            }
        }
    }
}
