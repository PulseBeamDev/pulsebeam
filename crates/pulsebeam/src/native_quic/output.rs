use std::{
    future::Future,
    io,
    num::NonZeroU64,
    pin::Pin,
    task::{Context, Poll},
};

use parking_lot::Mutex;
use pulsebeam_agent_quic::{
    quiche_driver::{Output, OutputId, PreparedDatagram, Submission},
    transport::server::ServerAssociation,
};
use pulsebeam_runtime::{
    net::{TxPath, UdpBinding, UdpOutcome, UdpWindow},
    rt::{PendingUdpDrain, PreparedUdpWrite, RunnableIo, UdpDrainObserver, UdpWritePort},
    time::{Duration, Instant},
};

use crate::{
    participant::batcher::{GsoSendBatch, Handoff},
    quic_routes::AssociationBinding,
};

use super::authority::WireAuthority;

// A blocked writer cannot retain a sealed image indefinitely. On expiry the
// driver observes a local loss and quiche, not the writer, handles recovery.
const MAX_WRITE_AGE: Duration = Duration::from_secs(1);

#[expect(
    clippy::disallowed_types,
    reason = "the resident and its lifecycle owner share one exact UDP admission and drain frontier"
)]
type SharedFrontier = std::sync::Arc<Mutex<Frontier>>;

#[derive(Default)]
struct Frontier {
    last: u64,
    offered: Option<NonZeroU64>,
    active: Option<UdpDrainObserver>,
}

#[derive(Clone, Default)]
pub(crate) struct OutputFrontier(SharedFrontier);

pub(crate) struct OutputPermit {
    frontier: SharedFrontier,
    attempt: NonZeroU64,
}

impl OutputFrontier {
    pub(crate) fn offer(&self) -> io::Result<OutputPermit> {
        let mut frontier = self.0.lock();
        if frontier.offered.is_some() || frontier.active.is_some() {
            return Err(io::Error::other(
                "previous QUIC output offer is not settled",
            ));
        }
        let attempt = frontier
            .last
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or_else(|| io::Error::other("QUIC output offer identities exhausted"))?;
        frontier.last = attempt.get();
        frontier.offered = Some(attempt);
        Ok(OutputPermit {
            frontier: self.0.clone(),
            attempt,
        })
    }

    pub(crate) fn fence(&self) -> Option<UdpDrainObserver> {
        let active = {
            let mut frontier = self.0.lock();
            frontier.offered = None;
            frontier.active.clone()
        };
        if let Some(observer) = &active {
            observer.request_cutoff();
        }
        active
    }

    pub(crate) fn last_offer(&self) -> u64 {
        self.0.lock().last
    }

    pub(crate) fn observer(&self) -> Option<UdpDrainObserver> {
        self.0.lock().active.clone()
    }

    pub(crate) fn finish(&self) -> io::Result<()> {
        let mut frontier = self.0.lock();
        if frontier
            .active
            .as_ref()
            .is_some_and(|observer| !observer.is_settled())
        {
            return Err(io::Error::other(
                "QUIC returned before its UDP writer drained",
            ));
        }
        frontier.offered = None;
        frontier.active = None;
        Ok(())
    }
}

impl OutputPermit {
    pub(crate) fn is_current(&self) -> bool {
        self.frontier.lock().offered == Some(self.attempt)
    }

    pub(crate) fn attempt(&self) -> u64 {
        self.attempt.get()
    }

    #[cfg(test)]
    pub(crate) fn activate_fixture(self, observer: UdpDrainObserver) -> bool {
        self.activate(observer)
    }

    fn activate(self, observer: UdpDrainObserver) -> bool {
        let mut frontier = self.frontier.lock();
        if frontier.offered != Some(self.attempt) || frontier.active.is_some() {
            return false;
        }
        frontier.offered = None;
        frontier.active = Some(observer);
        true
    }
}

/// One sealed output slot delegated to the bound socket. The writer has only
/// bytes and revocable rights; it cannot advance the quiche engine.
struct BoundWrite {
    id: OutputId,
    binding: UdpBinding,
    turn: Option<PreparedUdpWrite<Handoff>>,
    receipt: PendingUdpDrain<Handoff>,
}

struct OutputDrain {
    id: OutputId,
    outcome: UdpOutcome,
    arena: Box<GsoSendBatch>,
}

impl BoundWrite {
    fn prepare(
        port: &UdpWritePort<Handoff>,
        packet: PreparedDatagram<'_>,
        mut arena: Box<GsoSendBatch>,
        deadline: Instant,
        mut live: impl FnMut() -> bool + Send + 'static,
    ) -> io::Result<Self> {
        if !arena.stage_image(
            TxPath::from_tuple(packet.from, packet.to),
            packet.payload,
            UdpWindow {
                send_at: Some(Instant::from_std(packet.at)),
                deadline: Some(deadline),
            },
        ) {
            return Err(io::Error::other("invalid sealed QUIC image for UDP writer"));
        }
        let (turn, receipt) = port
            .prepare_scoped(arena, Some(deadline), move |permit| {
                permit.is_none() && live()
            })
            .map_err(|_| io::Error::other("bound UDP writer rejected the sealed QUIC image"))?;
        Ok(Self {
            id: packet.id,
            binding: port.binding(),
            turn: Some(turn),
            receipt,
        })
    }

    fn poll_drain(
        &mut self,
        io: &mut RunnableIo,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<OutputDrain>> {
        if let Some(turn) = &mut self.turn {
            std::task::ready!(turn.poll_submit(io, cx))?;
            self.turn = None;
        }
        let observer = self.receipt.observer();
        std::task::ready!(observer.poll_disposition(cx));
        if observer.is_lost() {
            return Poll::Ready(Err(io::Error::other(
                "QUIC UDP writer lost its physical disposition",
            )));
        }
        let mut drain =
            std::task::ready!(Pin::new(&mut self.receipt).poll(cx)).map_err(io::Error::other)?;
        let valid = drain.binding == self.binding
            && drain.batch.is_empty()
            && drain.submission.completions.len() == 1;
        let Some(completion) = drain.submission.completions.pop().filter(|completion| {
            valid && completion.ticket.is_none() && completion.permit.is_none()
        }) else {
            return Poll::Ready(Err(io::Error::other(
                "QUIC UDP drain did not match the sealed image",
            )));
        };
        Poll::Ready(Ok(OutputDrain {
            id: self.id,
            outcome: completion.outcome,
            arena: drain.batch,
        }))
    }
}

/// The resident's half of one physical submission. While a write is active,
/// the resident may receive input but may not purge, reseal, or reuse the
/// driver's output slot. Even a revoked write must return its actual result.
#[derive(Default)]
pub(crate) struct OutputSlot {
    write: Option<BoundWrite>,
    arena: Option<Box<GsoSendBatch>>,
}

impl OutputSlot {
    pub(crate) fn drive<A: Copy + Eq>(
        &mut self,
        association: &mut ServerAssociation<A>,
        writer: &UdpWritePort<Handoff>,
        binding: AssociationBinding,
        permit: OutputPermit,
        expires: Option<Instant>,
        mut bind: impl FnMut(A) -> Option<WireAuthority>,
    ) -> io::Result<bool> {
        if self.write.is_some() {
            return Err(io::Error::other(
                "QUIC already has an outstanding UDP receipt",
            ));
        }
        if let Output::Invalidated(id) = association.output() {
            association
                .settle_output(id, Submission::Cancelled)
                .map_err(io::Error::other)?;
        }
        if association.is_closed() || !permit.is_current() {
            return Ok(false);
        }
        if association.prepare_output().is_err() {
            association.close();
        }
        let Output::Ready(packet) = association.output() else {
            return Ok(false);
        };
        let id = packet.id;
        if binding.ingress().is_retired() {
            association
                .settle_output(id, Submission::Cancelled)
                .map_err(io::Error::other)?;
            association.retire_output();
            return Ok(false);
        }
        let mut grants = Vec::new();
        let mut revoked = false;
        if !association.with_output_authorities(id, |tag| match bind(tag) {
            Some(grant) if grant.is_live() => grants.push(grant),
            _ => revoked = true,
        }) {
            return Err(io::Error::other(
                "QUIC image changed before collecting its writer grants",
            ));
        }
        if revoked {
            association
                .settle_output(id, Submission::Cancelled)
                .map_err(io::Error::other)?;
            association.fence_output(|tag| bind(tag).is_some_and(|grant| grant.is_live()));
            return Ok(false);
        }
        let arena = self
            .arena
            .take()
            .unwrap_or_else(|| Box::new(GsoSendBatch::with_reserved_bytes(packet.payload.len())));
        let limit = Instant::now()
            .checked_add(MAX_WRITE_AGE)
            .ok_or_else(|| io::Error::other("QUIC UDP write deadline overflow"))?;
        let deadline = expires.map_or(limit, |expires| expires.min(limit));
        let write = BoundWrite::prepare(writer, packet, arena, deadline, move || {
            !binding.ingress().is_retired() && grants.iter().all(WireAuthority::is_live)
        })?;
        if !permit.activate(write.receipt.observer()) {
            // The lifecycle fence won before this write was visible. No one
            // can submit these bytes; dropping the prepared turn aborts it.
            association
                .settle_output(id, Submission::Cancelled)
                .map_err(io::Error::other)?;
            return Ok(false);
        }
        self.write = Some(write);
        Ok(true)
    }

    pub(crate) fn poll_settle<A: Copy + Eq>(
        &mut self,
        association: &mut ServerAssociation<A>,
        io: &mut RunnableIo,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<bool>> {
        let Some(write) = &mut self.write else {
            return Poll::Ready(Ok(false));
        };
        let current = match association.output() {
            Output::Ready(packet) => Some(packet.id),
            Output::Paced { id, .. } => Some(id),
            Output::Empty | Output::Invalidated(_) => None,
        };
        if current != Some(write.id) {
            write.receipt.request_cutoff();
        }
        let drain = std::task::ready!(write.poll_drain(io, cx));
        self.write = None;
        let drain = match drain {
            Ok(drain) => drain,
            Err(error) => {
                association.retire_output();
                return Poll::Ready(Err(error));
            }
        };
        self.arena = Some(drain.arena);
        let result = match drain.outcome {
            UdpOutcome::Submitted => Submission::Submitted,
            UdpOutcome::Cutoff | UdpOutcome::Cancelled => Submission::Cancelled,
            UdpOutcome::Expired => Submission::Expired,
            UdpOutcome::Failed | UdpOutcome::Uncertain => Submission::Failed,
        };
        association
            .settle_output(drain.id, result)
            .map_err(io::Error::other)?;
        match drain.outcome {
            UdpOutcome::Failed => association.close(),
            UdpOutcome::Uncertain => association.retire_output(),
            _ => {}
        }
        Poll::Ready(Ok(true))
    }
}
