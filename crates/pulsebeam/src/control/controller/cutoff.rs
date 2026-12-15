mod ack;

use super::{
    API_COMMAND_BUDGET, ControllerActor, NativeDeletionCompletion, PENDING_NATIVE_DELETE_BYTES,
    ownership::{Authority, Incarnation, RetirementCompletion, Ticket},
};
use crate::{
    log,
    shard_update::{ShardUpdate, ShardUpdateWriter},
};
use ack::AckSlot;
use pulsebeam_runtime::{sync::oneshot, time::Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Socket,
    Endpoint,
}

struct Receipt {
    part: Part,
    applied: oneshot::Receiver<()>,
}

async fn finish_batch(
    ticket: Ticket,
    incarnation: Incarnation,
    generation: u64,
    issued: [Receipt; 2],
) -> Completion {
    let outstanding = issued.map(|receipt| {
        let key = (&ticket, incarnation, generation, receipt.part);
        (AckSlot::issue(key), receipt)
    });
    let mut success = true;
    for (mut slot, receipt) in outstanding {
        let applied = receipt.applied.await.is_ok();
        let key = (&ticket, incarnation, generation, receipt.part);
        let Some(accepted) = slot.observe(&key, applied) else {
            pulsebeam_runtime::fatal!("cutoff receipt did not match its request");
        };
        tracing::trace!(target: log::ADMISSION_REFINEMENT,
            event = "cutoff_observed", predecessor = %incarnation.connection,
            transport = %incarnation.transport, part = ?receipt.part, generation, accepted);
        success &= accepted;
    }
    Completion::new(ticket, incarnation, generation, success)
}

pub(super) type Completion = RetirementCompletion;

impl Completion {
    pub(super) fn finish(self, authority: &mut Authority, now: Instant) -> Option<Incarnation> {
        // Retirement stays in flight until this sole completion consumes the batch.
        authority.apply_retirement(self, now)
    }

    #[cfg(test)]
    pub(super) fn for_test(ticket: Ticket, incarnation: Incarnation, success: bool) -> Self {
        Self::new(ticket, incarnation, 1, success)
    }

    #[cfg(test)]
    pub(super) fn binding(&self) -> (&Ticket, Incarnation, u64) {
        (&self.ticket, self.incarnation, self.generation)
    }
}

impl ControllerActor {
    pub(super) fn advance_incarnation_cutoffs(&mut self) {
        for _ in 0..API_COMMAND_BUDGET {
            let Some((ticket, incarnation)) = self.ownership.next_retirement() else {
                break;
            };
            let shard = incarnation.transport.shard();
            let bytes = std::mem::size_of::<ShardUpdate>()
                .saturating_add(std::mem::size_of::<[Receipt; 2]>())
                .saturating_add(std::mem::size_of::<NativeDeletionCompletion>().saturating_mul(2))
                .saturating_add(ticket.retained_bytes());
            if self.deletion_bytes.saturating_add(bytes) > PENDING_NATIVE_DELETE_BYTES
                || self
                    .updates
                    .get(shard.index())
                    .is_none_or(ShardUpdateWriter::is_closed)
            {
                break;
            }
            self.ownership.start_retirement(&ticket);
            self.deletion_bytes = self.deletion_bytes.saturating_add(bytes);
            self.publish_staged();
            let generation = self.lifecycle.next_generation();
            let Some(writer) = self.updates.get_mut(shard.index()) else {
                pulsebeam_runtime::fatal!("cutoff lost its physical owner");
            };
            let issued = [Part::Socket, Part::Endpoint].map(|part| {
                let applied = match part {
                    Part::Socket => writer.stage_socket_cutoff(generation, incarnation.transport),
                    Part::Endpoint => {
                        writer.stage_endpoint_cutoff(generation, incarnation.connection)
                    }
                };
                tracing::trace!(target: log::ADMISSION_REFINEMENT,
                    event = "cutoff_requested", predecessor = %incarnation.connection,
                    transport = %incarnation.transport, ?part, generation);
                Receipt { part, applied }
            });
            self.mark_update_touched(shard);
            self.publish_staged();
            let completed = self.deletion_tx.clone();
            pulsebeam_runtime::task::spawn(async move {
                let completion = finish_batch(ticket, incarnation, generation, issued).await;
                let _ = completed
                    .send(NativeDeletionCompletion {
                        bytes,
                        publication: None,
                        ownership: Some(completion),
                    })
                    .await;
            });
        }
    }
}
