mod ack;

use super::{
    API_COMMAND_BUDGET, ControllerActor, NativeDeletionCompletion, PENDING_NATIVE_DELETE_BYTES,
    ownership::{Authority, Incarnation, RetirementCompletion, Ticket},
};
use crate::{
    id::ShardId,
    log,
    route::fabric::{OrderedReceiverPermit, WorkerMediaCutoff},
    shard::worker::RtcPredecessor,
    shard_update::{PublicationResidence, ShardUpdate, ShardUpdateWriter},
};
use ack::AckSlot;
use pulsebeam_runtime::{sync::oneshot, time::Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    // A Ticket includes the scoped endpoint (PrincipalKey) and the proof/sequence attempt.
    ticket: Ticket,
    incarnation: Incarnation,
    generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(
    clippy::disallowed_types,
    reason = "one immutable batch stamp is shared by bounded controller-side receipts and the Send completion task"
)]
struct BatchStamp(std::sync::Arc<Stamp>);

impl BatchStamp {
    #[allow(
        clippy::disallowed_types,
        reason = "share one immutable allocation per retirement batch, never per packet"
    )]
    fn new(stamp: Stamp) -> Self {
        Self(std::sync::Arc::new(stamp))
    }

    #[allow(
        clippy::disallowed_types,
        reason = "recover the owned stamp when the bounded cutoff batch ends"
    )]
    fn into_stamp(self) -> Stamp {
        std::sync::Arc::unwrap_or_clone(self.0)
    }
}

impl std::ops::Deref for BatchStamp {
    type Target = Stamp;

    fn deref(&self) -> &Stamp {
        &self.0
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ShardCutoffKey {
    stamp: BatchStamp,
    shard: ShardId,
}

enum OwnerReceipt {
    Transport {
        target: RtcPredecessor,
        applied: oneshot::Receiver<RtcPredecessor>,
    },
    DependentShard(oneshot::Receiver<()>),
}

struct AppliedReceipt {
    key: ShardCutoffKey,
    owner: OwnerReceipt,
}

impl AppliedReceipt {
    fn stage(key: ShardCutoffKey, writer: &mut ShardUpdateWriter) -> Self {
        let incarnation = key.stamp.incarnation;
        let generation = key.stamp.generation;
        let owner = if key.shard == incarnation.transport.shard() {
            let target = RtcPredecessor {
                connection: incarnation.connection,
                transport: incarnation.transport,
            };
            OwnerReceipt::Transport {
                target,
                applied: writer.stage_transport_cutoff(generation, target),
            }
        } else {
            OwnerReceipt::DependentShard(writer.stage_cutoff(generation))
        };
        Self { key, owner }
    }

    async fn receive(self) -> (ShardCutoffKey, bool) {
        let applied = match self.owner {
            OwnerReceipt::Transport { target, applied } => {
                applied.await.is_ok_and(|retired| retired == target)
            }
            OwnerReceipt::DependentShard(applied) => applied.await.is_ok(),
        };
        (self.key, applied)
    }
}

struct IssuedCutoff {
    outstanding: AckSlot<ShardCutoffKey>,
    receipt: AppliedReceipt,
}

async fn finish_batch(
    stamp: BatchStamp,
    mut issued: Vec<IssuedCutoff>,
    media: Vec<WorkerMediaCutoff>,
    ordered: Vec<OrderedReceiverPermit>,
    publications: Vec<PublicationResidence>,
) -> Completion {
    let mut success = true;
    while let Some(IssuedCutoff {
        mut outstanding,
        receipt,
    }) = issued.pop()
    {
        let (key, applied) = receipt.receive().await;
        let Some(accepted) = outstanding.observe(&key, applied) else {
            pulsebeam_runtime::fatal!("shard cutoff receipt did not match its outstanding request");
        };
        tracing::trace!(target: log::ADMISSION_REFINEMENT,
            event = "cutoff_observed", predecessor = %key.stamp.incarnation.connection,
            shard = key.shard.index(), generation = key.stamp.generation, accepted);
        success &= accepted;
    }
    success &= media.iter().all(WorkerMediaCutoff::is_drained);
    success &= ordered.iter().all(OrderedReceiverPermit::is_drained);
    success &= publications.iter().all(PublicationResidence::is_drained);
    let Stamp {
        ticket,
        incarnation,
        generation,
    } = stamp.into_stamp();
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
            let holders = self
                .fabric_workers
                .as_ref()
                .and_then(|workers| workers.holders(incarnation.connection));
            let ordered_holders = self.ordered_holders.holders(incarnation.connection);
            let publication_holders = self.publication_holders.holders(incarnation.connection);
            let publication_count = publication_holders.map_or(0, std::collections::HashMap::len);
            let media_count = holders.map_or(0, std::collections::HashMap::len);
            let ordered_count = ordered_holders.map_or(0, std::collections::HashMap::len);
            let bytes = self
                .updates
                .len()
                .saturating_mul(
                    std::mem::size_of::<ShardUpdate>()
                        .saturating_add(std::mem::size_of::<IssuedCutoff>()),
                )
                .saturating_add(std::mem::size_of::<NativeDeletionCompletion>().saturating_mul(2))
                .saturating_add(
                    std::mem::size_of::<Stamp>().saturating_sub(std::mem::size_of::<Ticket>()),
                )
                .saturating_add(std::mem::size_of::<usize>().saturating_mul(2))
                .saturating_add(ticket.retained_bytes())
                .saturating_add(
                    media_count.saturating_mul(std::mem::size_of::<WorkerMediaCutoff>()),
                )
                .saturating_add(
                    ordered_count.saturating_mul(std::mem::size_of::<OrderedReceiverPermit>()),
                )
                .saturating_add(
                    publication_count.saturating_mul(std::mem::size_of::<PublicationResidence>()),
                );
            let mut issued = Vec::new();
            let mut media = Vec::new();
            let mut ordered = Vec::new();
            let mut publications = Vec::new();
            if self.deletion_bytes.saturating_add(bytes) > PENDING_NATIVE_DELETE_BYTES
                || self
                    .updates
                    .get(incarnation.transport.shard().index())
                    .is_none()
                || self.updates.iter().any(ShardUpdateWriter::is_closed)
                || issued.try_reserve_exact(self.updates.len()).is_err()
                || media.try_reserve_exact(media_count).is_err()
                || ordered.try_reserve_exact(ordered_count).is_err()
                || publications.try_reserve_exact(publication_count).is_err()
            {
                break;
            }
            if let Some(holders) = holders {
                media.extend(
                    holders
                        .values()
                        .filter(|cutoff| !cutoff.is_drained())
                        .cloned(),
                );
            }
            if let Some(holders) = ordered_holders {
                ordered.extend(
                    holders
                        .values()
                        .filter(|permit| !permit.is_drained())
                        .cloned(),
                );
            }
            if let Some(holders) = publication_holders {
                publications.extend(
                    holders
                        .values()
                        .filter(|residence| !residence.is_drained())
                        .cloned(),
                );
            }
            self.ownership.start_retirement(&ticket);
            self.deletion_bytes = self.deletion_bytes.saturating_add(bytes);
            self.publish_staged();
            let generation = self.lifecycle.next_generation();
            let stamp = BatchStamp::new(Stamp {
                ticket,
                incarnation,
                generation,
            });
            for (index, writer) in self.updates.iter_mut().enumerate() {
                // The controller's writer table is indexed by the destination shard.
                let key = ShardCutoffKey {
                    stamp: stamp.clone(),
                    shard: ShardId::new(index),
                };
                let outstanding = AckSlot::issue(key.clone());
                issued.push(IssuedCutoff {
                    outstanding,
                    receipt: AppliedReceipt::stage(key, writer),
                });
                tracing::trace!(target: log::ADMISSION_REFINEMENT,
                    event = "cutoff_requested", predecessor = %incarnation.connection,
                    shard = index, generation);
                let Some(touched) = self.update_touched.get_mut(index) else {
                    pulsebeam_runtime::fatal!("ownership cutoff targeted an unconfigured shard");
                };
                *touched = true;
            }
            self.publish_staged();
            let completed = self.deletion_tx.clone();
            pulsebeam_runtime::task::spawn(async move {
                let completion = finish_batch(stamp, issued, media, ordered, publications).await;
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
