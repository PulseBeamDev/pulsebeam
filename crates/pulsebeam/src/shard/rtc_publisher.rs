use std::{
    future::Future,
    io,
    num::NonZeroUsize,
    task::{Context, Poll},
    time::Duration,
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
        batcher::{AppendStatus, NetworkEgress, OwnedPacketQueue},
        effect::ApplyEffect,
        transport::RtcIngress,
    },
};

use super::events::{EventPipeline, ParticipantBinding};

const INPUT_CAPACITY: NonZeroUsize = NonZeroUsize::new(32).unwrap();
const INPUT_BUDGET: usize = 8;
const PUBLICATIONS_PER_TURN: usize = 128;

pub(super) enum PublisherControl {
    Input(ParticipantInput),
    Effect(ApplyEffect),
    Fence(crate::shard::router::FabricSourceHandle),
    Clock(Snapshot),
}

pub(super) struct PublisherOutput {
    pub(super) who: ParticipantBinding,
    pub(super) events: EventPipeline,
    pub(super) udp: OwnedPacketQueue,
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
    recycle: mailbox::Sender<PublisherOutput>,
    stop: CancellationToken,
    writers: Vec<WriterRetirement>,
    join: RunnableJoin,
    joined: bool,
}

impl PublisherLink {
    pub(super) fn register(
        registrar: &RunnableRegistrar,
        worker: usize,
        who: ParticipantBinding,
        clock: Option<Snapshot>,
        output: mailbox::Sender<PublisherOutput>,
        take: impl FnOnce() -> Option<Connection>,
    ) -> io::Result<Self> {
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
                batch: Some(PublisherOutput {
                    who,
                    events: EventPipeline::with_capacity(PUBLICATIONS_PER_TURN),
                    udp: OwnedPacketQueue::with_capacity(1),
                }),
                clock,
                stop: stop.clone(),
                wake: Some(Instant::now()),
                retry_output: None,
                exited: false,
            })
        })?;
        Ok(Self {
            ingress,
            control,
            recycle,
            stop,
            writers,
            join: registration.into_join(),
            joined: false,
        })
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

    pub(super) fn send(&self, control: PublisherControl) {
        if self.control.try_send(control).is_err() {
            self.stop();
        }
    }

    pub(super) fn recycle(&self, batch: PublisherOutput) {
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

    pub(super) fn joined(&mut self) -> bool {
        if !self.joined
            && let Some(result) = self.join.try_join()
        {
            if let Err(error) = result {
                tracing::warn!(%error, "RTC publisher owner's execution ended");
            }
            self.joined = true;
        }
        self.joined
    }

    pub(super) async fn wait_join(&mut self) {
        if !self.joined {
            if let Err(error) = self.join.wait().await {
                tracing::warn!(%error, "RTC publisher owner's execution ended");
            }
            self.joined = true;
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
    return_path: mailbox::Receiver<PublisherOutput>,
    output: mailbox::Sender<PublisherOutput>,
    batch: Option<PublisherOutput>,
    clock: Option<Snapshot>,
    stop: CancellationToken,
    wake: Option<Instant>,
    retry_output: Option<Instant>,
    exited: bool,
}

impl PublisherOwner {
    fn publish(&mut self, cx: &mut Context<'_>, io: &mut RunnableIo) -> Poll<io::Result<()>> {
        let Some(batch) = self.batch.take() else {
            return Poll::Ready(Err(io::Error::other("RTC publisher lost its output slot")));
        };
        match self.output.try_send(batch) {
            Ok(()) if self.exited => return Poll::Ready(Ok(())),
            Ok(()) => self.retry_output = None,
            Err(mailbox::TrySendError::Full(batch)) => {
                self.batch = Some(batch);
                let now = Instant::now();
                self.retry_output = Some(now.checked_add(Duration::from_millis(1)).unwrap_or(now));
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
        if self.retry_output.is_some() {
            if io.poll_deadline(cx, self.retry_output).is_pending() {
                return Poll::Pending;
            }
            return self.publish(cx, io);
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
            ConnectionTurn::ProtectedWrite { .. } | ConnectionTurn::WaitingForWrite => {
                return Poll::Ready(Err(io::Error::other(
                    "registered WHIP publisher produced scoped media",
                )));
            }
        }
        self.connection.drain_network(batch);
        if self.exited || batch.events.has_pending() || !batch.udp.is_empty() {
            return self.publish(cx, io);
        }
        io.yield_after_tick(cx);
        Poll::Pending
    }
}
