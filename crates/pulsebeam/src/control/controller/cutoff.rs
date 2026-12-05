mod ack;

use super::{
    API_COMMAND_BUDGET, ControllerActor, NativeDeletionCompletion, PENDING_NATIVE_DELETE_BYTES,
    ownership::{Authority, Incarnation, RetirementCompletion, Ticket},
};
use crate::{
    fabric_node::fabric_owner::{
        revision::{TopologyRevision, TopologyWriter},
        worker_media::OrderedReceiverPermit,
    },
    log,
    route::RoutePartition,
    route::{TransportCutoffTarget, publication::PublicationResidence},
};
use ack::AckSlot;
use pulsebeam_fabric::media::worker::{
    MediaAdmission as WorkerMediaCutoff, MediaOwner as WorkerMediaOwner,
};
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
    shard: RoutePartition,
}

enum OwnerReceipt {
    Transport {
        target: TransportCutoffTarget,
        applied: oneshot::Receiver<TransportCutoffTarget>,
    },
    DependentShard(oneshot::Receiver<()>),
}

struct AppliedReceipt {
    key: ShardCutoffKey,
    owner: OwnerReceipt,
}

impl AppliedReceipt {
    fn stage(key: ShardCutoffKey, writer: &mut TopologyWriter) -> Self {
        let incarnation = key.stamp.incarnation;
        let generation = key.stamp.generation;
        let owner = if key.shard == incarnation.transport.partition() {
            let target = TransportCutoffTarget {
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

#[derive(Default)]
pub(super) struct HolderProofs {
    media: Vec<WorkerMediaCutoff>,
    ordered: Vec<OrderedReceiverPermit>,
    publications: Vec<PublicationResidence>,
}

impl HolderProofs {
    fn retained_bytes(&self) -> usize {
        self.media
            .capacity()
            .saturating_mul(std::mem::size_of::<WorkerMediaCutoff>())
            .saturating_add(
                self.ordered
                    .capacity()
                    .saturating_mul(std::mem::size_of::<OrderedReceiverPermit>()),
            )
            .saturating_add(
                self.publications
                    .capacity()
                    .saturating_mul(std::mem::size_of::<PublicationResidence>()),
            )
    }

    pub(super) fn is_drained(&self) -> bool {
        self.media.iter().all(WorkerMediaCutoff::is_drained)
            && self.ordered.iter().all(OrderedReceiverPermit::is_drained)
            && self
                .publications
                .iter()
                .all(PublicationResidence::is_drained)
    }
}

async fn finish_batch(
    stamp: BatchStamp,
    mut issued: Vec<IssuedCutoff>,
    proofs: HolderProofs,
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
    success &= proofs.is_drained();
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

impl ControllerActor<'_> {
    pub(super) fn snapshot_holders(
        &self,
        incarnation: Incarnation,
    ) -> Option<(Vec<RoutePartition>, HolderProofs)> {
        let media = self
            .fabric_workers
            .as_ref()
            .and_then(|workers| workers.holders(incarnation.connection));
        let ordered = self.ordered_holders.holders(incarnation.connection);
        let publications = self.publication_holders.holders(incarnation.connection);
        let media_count = media.map_or(0, std::collections::HashMap::len);
        let ordered_count = ordered.map_or(0, std::collections::HashMap::len);
        let publication_count = publications.map_or(0, std::collections::HashMap::len);
        let mut shards = Vec::new();
        shards
            .try_reserve_exact(
                1usize
                    .saturating_add(media_count.saturating_mul(2))
                    .saturating_add(ordered_count)
                    .saturating_add(publication_count),
            )
            .ok()?;
        let mut proofs = HolderProofs::default();
        proofs.media.try_reserve_exact(media_count).ok()?;
        proofs.ordered.try_reserve_exact(ordered_count).ok()?;
        proofs
            .publications
            .try_reserve_exact(publication_count)
            .ok()?;
        shards.push(incarnation.transport.partition());
        for holder in media.into_iter().flat_map(|holders| holders.values()) {
            if holder.cutoff.is_drained() {
                continue;
            }
            proofs.media.push(holder.cutoff.clone());
            if !holder.cutoff.owner_drained(WorkerMediaOwner::Sender) {
                shards.push(holder.relation.origin);
            }
            if !holder.cutoff.owner_drained(WorkerMediaOwner::Receiver) {
                shards.push(holder.relation.destination);
            }
        }
        for permit in ordered
            .into_iter()
            .flat_map(|holders| holders.values())
            .filter(|permit| !permit.is_drained())
        {
            shards.push(permit.target().binding.origin);
            proofs.ordered.push(permit.clone());
        }
        for residence in publications
            .into_iter()
            .flat_map(|holders| holders.values())
            .filter(|residence| !residence.is_drained())
        {
            shards.push(residence.holder.shard);
            proofs.publications.push(residence.clone());
        }
        shards.sort_unstable_by_key(|shard| shard.index());
        shards.dedup();
        Some((shards, proofs))
    }

    pub(super) fn advance_incarnation_cutoffs(&mut self) {
        for _ in 0..API_COMMAND_BUDGET {
            let Some((ticket, incarnation)) = self.ownership.next_retirement() else {
                break;
            };
            let Some((shards, proofs)) = self.snapshot_holders(incarnation) else {
                break;
            };
            let bytes = shards
                .len()
                .saturating_mul(
                    std::mem::size_of::<TopologyRevision>()
                        .saturating_add(std::mem::size_of::<IssuedCutoff>()),
                )
                .saturating_add(std::mem::size_of::<NativeDeletionCompletion>().saturating_mul(2))
                .saturating_add(
                    std::mem::size_of::<Stamp>().saturating_sub(std::mem::size_of::<Ticket>()),
                )
                .saturating_add(std::mem::size_of::<usize>().saturating_mul(2))
                .saturating_add(ticket.retained_bytes())
                .saturating_add(std::mem::size_of::<HolderProofs>())
                .saturating_add(proofs.retained_bytes());
            let mut issued = Vec::new();
            if self.deletion_bytes.saturating_add(bytes) > PENDING_NATIVE_DELETE_BYTES
                || shards.iter().any(|shard| {
                    self.peer
                        .updates
                        .get(shard.index())
                        .is_none_or(TopologyWriter::is_closed)
                })
                || issued.try_reserve_exact(shards.len()).is_err()
            {
                break;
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
            for shard in shards {
                let index = shard.index();
                let Some(writer) = self.peer.updates.get_mut(index) else {
                    pulsebeam_runtime::fatal!("ownership cutoff targeted an unconfigured shard");
                };
                let key = ShardCutoffKey {
                    stamp: stamp.clone(),
                    shard,
                };
                let outstanding = AckSlot::issue(key.clone());
                issued.push(IssuedCutoff {
                    outstanding,
                    receipt: AppliedReceipt::stage(key, writer),
                });
                tracing::trace!(target: log::ADMISSION_REFINEMENT,
                    event = "cutoff_requested", predecessor = %incarnation.connection,
                    shard = index, generation);
                let Some(touched) = self.peer.update_touched.get_mut(index) else {
                    pulsebeam_runtime::fatal!("ownership cutoff targeted an unconfigured shard");
                };
                *touched = true;
            }
            self.publish_staged();
            let completed = self.deletion_tx.clone();
            pulsebeam_runtime::task::spawn(async move {
                let completion = finish_batch(stamp, issued, proofs).await;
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
