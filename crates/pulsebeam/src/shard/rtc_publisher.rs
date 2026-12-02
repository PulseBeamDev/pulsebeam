use std::{
    future::Future,
    io,
    num::NonZeroUsize,
    task::{Context, Poll},
};

use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{
    rt::{RunnableIo, RunnableJoin, RunnableRegistrar, RunnableService},
    sync::CancellationToken,
    time::Instant,
};

use crate::{
    clock::reference::Snapshot,
    ice_tcp::WriterRetirement,
    participant::{
        Connection, ConnectionTurn, ParticipantInput,
        batcher::{AppendStatus, Handoff, NetworkEgress, OwnedPacketQueue},
        effect::ApplyEffect,
        transport::RtcIngress,
    },
};

use super::{
    events::{EventPipeline, ParticipantBinding},
    router::FabricLocalBranch,
};
use crate::{
    media::Mid,
    route::fabric::local::{Emission, OwnedRtpOffer},
};

const INPUT_CAPACITY: NonZeroUsize = NonZeroUsize::new(32).unwrap();
const INPUT_BUDGET: usize = 8;
const PUBLICATIONS_PER_TURN: usize = 128;

pub(super) enum PublisherControl {
    Input(ParticipantInput),
    Effect(ApplyEffect),
    Fence(crate::shard::router::FabricSourceHandle),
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

pub(super) enum PublisherMessage {
    Batch(Box<PublisherOutput>),
    Joined(ParticipantBinding),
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

pub(super) struct PublisherOutput {
    pub(super) who: ParticipantBinding,
    pub(super) events: EventPipeline,
    pub(super) udp: OwnedPacketQueue,
    pub(super) ticket: Option<Handoff>,
    pub(super) admission: Option<WhepAdmission>,
}

impl NetworkEgress for PublisherOutput {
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

pub(super) struct PublisherLink {
    ingress: mailbox::Sender<RtcIngress>,
    control: mailbox::Sender<PublisherControl>,
    recycle: mailbox::Sender<Box<PublisherOutput>>,
    stop: CancellationToken,
    writers: Vec<WriterRetirement>,
}

impl PublisherLink {
    pub(super) fn register(
        registrar: &RunnableRegistrar,
        worker: usize,
        who: ParticipantBinding,
        clock: Option<Snapshot>,
        output: mailbox::Sender<PublisherMessage>,
        take: impl FnOnce() -> Option<Connection>,
    ) -> io::Result<(Self, RunnableJoin)> {
        let (ingress, inbox) = mailbox::bounded(INPUT_CAPACITY);
        let (control, commands) = mailbox::bounded(INPUT_CAPACITY);
        let (recycle, return_path) = mailbox::bounded(NonZeroUsize::MIN);
        let stop = CancellationToken::new();
        let mut writers = Vec::new();
        let registration = registrar.try_register_on_prepared(worker, || {
            let connection =
                take().ok_or_else(|| io::Error::other("inline RTC publisher no longer present"))?;
            writers = connection.tcp_writers();
            Ok(PublisherOwner {
                connection,
                inbox,
                commands,
                return_path,
                output,
                batch: Some(Box::new(PublisherOutput {
                    who,
                    events: EventPipeline::with_capacity(PUBLICATIONS_PER_TURN),
                    udp: OwnedPacketQueue::with_capacity(1),
                    ticket: None,
                    admission: None,
                })),
                clock,
                stop: stop.clone(),
                wake: Some(Instant::now()),
                exited: false,
            })
        })?;
        Ok((
            Self {
                ingress,
                control,
                recycle,
                stop,
                writers,
            },
            registration.into_join(),
        ))
    }

    pub(super) fn ingress(&mut self, input: RtcIngress) -> bool {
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

    pub(super) fn send(&self, control: PublisherControl) -> bool {
        if self.control.try_send(control).is_ok() {
            true
        } else {
            self.stop();
            false
        }
    }

    pub(super) fn recycle(&self, batch: Box<PublisherOutput>) {
        let _ = self.recycle.try_send(batch);
    }

    pub(super) fn stop(&self) {
        self.stop.cancel();
        self.ingress.close();
        self.control.close();
        self.recycle.close();
        for writer in &self.writers {
            writer.cancel();
        }
    }

    pub(super) fn writer(&self) -> Option<&WriterRetirement> {
        self.writers.iter().find(|writer| !writer.is_retired())
    }
}

struct PublisherOwner {
    connection: Connection,
    inbox: mailbox::Receiver<RtcIngress>,
    commands: mailbox::Receiver<PublisherControl>,
    return_path: mailbox::Receiver<Box<PublisherOutput>>,
    output: mailbox::Sender<PublisherMessage>,
    batch: Option<Box<PublisherOutput>>,
    clock: Option<Snapshot>,
    stop: CancellationToken,
    wake: Option<Instant>,
    exited: bool,
}

impl PublisherOwner {
    fn publish(&mut self, cx: &mut Context<'_>, io: &mut RunnableIo) -> Poll<io::Result<()>> {
        let Some(batch) = self.batch.take() else {
            return Poll::Ready(Err(io::Error::other("RTC publisher lost its output slot")));
        };
        match self.output.try_send(PublisherMessage::Batch(batch)) {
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

impl RunnableService for PublisherOwner {
    fn poll_runnable(&mut self, io: &mut RunnableIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.stop.is_cancelled() {
            return Poll::Ready(Ok(()));
        }
        if self.batch.is_none() {
            let ready = std::pin::pin!(self.return_path.readable()).poll(cx);
            match ready {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(false) => return Poll::Ready(Ok(())),
                Poll::Ready(true) => self.batch = self.return_path.try_recv().ok(),
            }
        }
        let control_ready = std::pin::pin!(self.commands.readable()).poll(cx);
        let network_ready = std::pin::pin!(self.inbox.readable()).poll(cx);
        if control_ready.is_pending()
            && network_ready.is_pending()
            && io.poll_deadline(cx, self.wake).is_pending()
        {
            return Poll::Pending;
        }
        if matches!(control_ready, Poll::Ready(false))
            || matches!(network_ready, Poll::Ready(false))
        {
            return Poll::Ready(Ok(()));
        }
        for _ in 0..INPUT_BUDGET {
            let Ok(command) = self.commands.try_recv() else {
                break;
            };
            match command {
                PublisherControl::Input(input) => self.connection.input(input),
                PublisherControl::Effect(effect) => {
                    if self.connection.apply_routed_effect(effect).is_some() {
                        return Poll::Ready(Err(io::Error::other(
                            "registered WHIP publisher was reconfigured",
                        )));
                    }
                }
                PublisherControl::Fence(source) => {
                    self.connection.fence_fabric_media(source);
                }
                PublisherControl::BindWhep {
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
                PublisherControl::RetireWhep(branch) => {
                    self.connection.retire_fabric_rtp_scope(branch);
                }
                PublisherControl::Rtp(offer) => {
                    let Some(batch) = self.batch.as_mut() else {
                        return Poll::Ready(Err(io::Error::other(
                            "WHEP admission requires an output credit",
                        )));
                    };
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
                PublisherControl::Clock(clock) => self.clock = Some(clock),
            }
        }
        for _ in 0..INPUT_BUDGET {
            let Ok(input) = self.inbox.try_recv() else {
                break;
            };
            self.connection.accept_ingress(input);
        }
        let Some(batch) = self.batch.as_mut() else {
            return Poll::Ready(Err(io::Error::other(
                "RTC publisher output slot was not returned",
            )));
        };
        let mut sink = batch.events.participant_sink(batch.who);
        sink.media_clock = self.clock.as_ref();
        match self.connection.poll(Instant::now(), &mut sink) {
            ConnectionTurn::WakeAt(deadline) => self.wake = Some(deadline),
            ConnectionTurn::Exited => self.exited = true,
            ConnectionTurn::ProtectedWrite { ticket, .. } => {
                // Staging UDP does not submit it. The shard checks the
                // ticket at the socket; scoped TCP stays inline.
                self.wake = if self.connection.stage_udp_handoff(ticket) {
                    batch.ticket = Some(ticket);
                    None
                } else {
                    Some(Instant::now())
                };
            }
            ConnectionTurn::WaitingForWrite => self.wake = None,
        }
        self.connection.drain_network(batch.as_mut());
        if self.exited
            || batch.admission.is_some()
            || batch.events.has_pending()
            || !batch.udp.is_empty()
        {
            return self.publish(cx, io);
        }
        io.yield_after_tick(cx);
        Poll::Pending
    }
}
