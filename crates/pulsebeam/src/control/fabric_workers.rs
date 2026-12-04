use std::{
    collections::{BTreeMap, HashMap, HashSet, btree_map::Entry},
    num::NonZeroU64,
};

use pulsebeam_fabric::media::worker::{MediaMesh, PreparedMediaControl, PreparedMediaGroup};

use crate::{
    entity::{ConnectionId, PublicationKey},
    id::ShardId,
    route::fabric::{
        RtpSourceEncoding, ShardDataReady, WorkerMediaBindingId, WorkerMediaControl,
        WorkerMediaCutoff, WorkerMediaInstallReceipt, WorkerMediaRelation, WorkerMediaRetirement,
        local::Emission,
    },
    shard_update::{PublicationSource, ReceiverChange, ReceiverUpdate, ShardUpdateOp},
};

type GroupKey = (NonZeroU64, usize, MediaPolicy);
type WorkerInterestKey = (ShardId, PublicationKey, ShardId);

// Reserve the lifetime record before either install escapes. Draining bindings
// keep their credit even when the placement has already disappeared.
const MAX_LIFETIMES_PER_PUBLISHER: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum MediaPolicy {
    Unsequenced,
    Rtp,
    Ordered,
}

#[derive(Clone, Copy)]
pub(super) struct MediaOffer {
    pub(super) incarnation: NonZeroU64,
    pub(super) encoding: Option<RtpSourceEncoding>,
    pub(super) emission: Emission,
    pub(super) policy: MediaPolicy,
}

pub(super) type MediaOffers =
    arrayvec::ArrayVec<MediaOffer, { crate::track::MAX_SIMULCAST_LAYERS }>;

struct Group {
    route: PreparedMediaGroup,
    bindings: usize,
}

struct Binding {
    publisher: ConnectionId,
    relation: WorkerMediaRelation,
    group: Option<GroupKey>,
    policy: MediaPolicy,
    control: WorkerMediaControl,
    encoding: Option<RtpSourceEncoding>,
    emission: Emission,
}

pub(super) struct MediaHolder {
    pub(super) relation: WorkerMediaRelation,
    pub(super) cutoff: WorkerMediaCutoff,
}

#[derive(Default)]
struct PublisherHolders {
    lifetimes: HashMap<WorkerMediaBindingId, MediaHolder>,
    deferred: HashSet<PublicationKey>,
}

struct WorkerDemand {
    origin: ShardId,
    receivers: BTreeMap<ShardId, HashSet<ConnectionId>>,
}

pub(super) struct FabricWorkers {
    demand: HashMap<PublicationSource, WorkerDemand>,
    mesh: MediaMesh,
    workers: Vec<usize>,
    groups: BTreeMap<GroupKey, Group>,
    bindings: HashMap<WorkerInterestKey, BTreeMap<NonZeroU64, Binding>>,
    holders: HashMap<ConnectionId, PublisherHolders>,
    holder_limit: usize,
}

fn receiver_key(binding: WorkerMediaRelation) -> WorkerInterestKey {
    (binding.destination, binding.publication, binding.origin)
}

impl FabricWorkers {
    pub(super) fn new(mesh: MediaMesh, workers: Vec<usize>) -> Self {
        Self {
            mesh,
            workers,
            groups: BTreeMap::new(),
            bindings: HashMap::new(),
            demand: HashMap::new(),
            holders: HashMap::new(),
            holder_limit: MAX_LIFETIMES_PER_PUBLISHER,
        }
    }

    pub(super) fn reconcile_demand<'a>(
        &mut self,
        source: PublicationSource,
        installed: Option<(ShardId, MediaOffers)>,
        updates: impl Iterator<Item = (ShardId, &'a ReceiverUpdate)>,
    ) -> Vec<(ShardId, ShardUpdateOp)> {
        let mut operations = Vec::new();
        let previous = self.demand.remove(&source);
        let Some((origin, offers)) = installed else {
            self.cancel_deferred(source);
            if let Some(previous) = previous {
                for shard in previous
                    .receivers
                    .into_keys()
                    .filter(|&shard| shard != previous.origin)
                {
                    self.retire_demand(source, previous.origin, shard, &mut operations);
                }
            }
            return operations;
        };
        let mut receivers = previous.map_or_else(BTreeMap::new, |previous| {
            if origin != previous.origin {
                for &shard in previous
                    .receivers
                    .keys()
                    .filter(|&&shard| shard != previous.origin)
                {
                    self.retire_demand(source, previous.origin, shard, &mut operations);
                }
            }
            previous.receivers
        });
        for (shard, update) in updates {
            if update.source != source || update.receiver_changes.is_empty() {
                continue;
            }
            let connections = receivers.entry(shard).or_default();
            let was_active = !connections.is_empty();
            for change in &update.receiver_changes {
                match *change {
                    ReceiverChange::Install(connection) => {
                        connections.insert(connection);
                    }
                    ReceiverChange::Withdraw(connection) => {
                        connections.remove(&connection);
                    }
                }
            }
            if connections.is_empty() {
                receivers.remove(&shard);
                if was_active && shard != origin {
                    self.retire_demand(source, origin, shard, &mut operations);
                }
            }
        }
        self.cancel_deferred(source);
        for &shard in receivers.keys().filter(|&&shard| shard != origin) {
            operations.extend(self.prepare_demand(source, origin, shard, offers.clone()));
        }
        if !receivers.is_empty() {
            self.demand
                .insert(source, WorkerDemand { origin, receivers });
        }
        operations
    }

    fn cancel_deferred(&mut self, source: PublicationSource) {
        if let Some(holders) = self.holders.get_mut(&source.publisher) {
            holders.deferred.remove(&source.publication);
        }
    }

    fn retire_demand(
        &mut self,
        source: PublicationSource,
        origin: ShardId,
        shard: ShardId,
        operations: &mut Vec<(ShardId, ShardUpdateOp)>,
    ) {
        for retirement in self.retire(shard, origin, source) {
            operations.push((
                origin,
                ShardUpdateOp::RetireWorkerMediaSender(retirement.clone()),
            ));
            operations.push((shard, ShardUpdateOp::RetireWorkerMediaReceiver(retirement)));
        }
    }

    fn prepare_demand(
        &mut self,
        source: PublicationSource,
        origin: ShardId,
        destination: ShardId,
        offers: MediaOffers,
    ) -> impl Iterator<Item = (ShardId, ShardUpdateOp)> + '_ {
        offers.into_iter().filter_map(move |offer| {
            let binding = WorkerMediaRelation {
                publication: source.publication,
                origin,
                destination,
                incarnation: offer.incarnation,
            };
            let (group, control) = self.prepare(
                source.publisher,
                binding,
                offer.policy,
                offer.encoding,
                offer.emission,
            )?;
            Some(if let Some(receiver) = self.receiver_install(binding) {
                (destination, receiver)
            } else {
                (
                    origin,
                    ShardUpdateOp::InstallWorkerMediaSender {
                        binding,
                        group,
                        control,
                    },
                )
            })
        })
    }

    pub(super) fn prepare(
        &mut self,
        publisher: ConnectionId,
        binding: WorkerMediaRelation,
        policy: MediaPolicy,
        encoding: Option<RtpSourceEncoding>,
        emission: Emission,
    ) -> Option<(Option<PreparedMediaGroup>, WorkerMediaControl)> {
        let &origin = self.workers.get(binding.origin.index())?;
        let &worker = self.workers.get(binding.destination.index())?;
        if let Some(installed) = self
            .bindings
            .get(&receiver_key(binding))
            .and_then(|by_source| by_source.get(&binding.incarnation))
        {
            let route = installed
                .group
                .and_then(|key| self.groups.get(&key))
                .map(|group| group.route.clone());
            return (installed.publisher == publisher
                && installed.relation == binding
                && installed.policy == policy
                && installed.encoding == encoding
                && installed.emission == emission
                && installed.control.cutoff.is_live())
            .then(|| (route, installed.control.clone()));
        }

        if let Some(holders) = self.holders.get_mut(&publisher)
            && holders.lifetimes.len() >= self.holder_limit
        {
            holders.deferred.insert(binding.publication);
            return None;
        }

        let group = (worker != origin).then_some((binding.incarnation, worker, policy));
        let route = match group {
            Some(key) => Some(match self.groups.get(&key) {
                Some(group) => group.route.clone(),
                None => self.mesh.prepare(worker, binding.incarnation)?,
            }),
            None => None,
        };
        let prepared = match policy {
            MediaPolicy::Unsequenced => PreparedMediaControl::Unsequenced,
            MediaPolicy::Rtp => {
                PreparedMediaControl::Rtp(self.mesh.prepare_feedback(origin, binding.incarnation)?)
            }
            MediaPolicy::Ordered => PreparedMediaControl::Ordered(self.mesh.prepare_ordered(
                origin,
                worker,
                binding.incarnation,
                route.as_ref(),
            )?),
        };
        let control = WorkerMediaControl {
            cutoff: WorkerMediaCutoff::default(),
            prepared,
        };
        self.reserve_holder(
            publisher,
            MediaHolder {
                relation: binding,
                cutoff: control.cutoff.clone(),
            },
        )?;
        if let (Some(key), Some(route)) = (group, &route) {
            let group = self.groups.entry(key).or_insert_with(|| Group {
                route: route.clone(),
                bindings: 0,
            });
            group.bindings = group.bindings.checked_add(1).unwrap_or_else(|| {
                pulsebeam_runtime::fatal!("worker media group exceeds representable owner count")
            });
        }
        self.bindings
            .entry(receiver_key(binding))
            .or_default()
            .insert(
                binding.incarnation,
                Binding {
                    publisher,
                    relation: binding,
                    group,
                    policy,
                    control: control.clone(),
                    encoding,
                    emission,
                },
            );
        Some((route, control))
    }

    #[cfg(test)]
    pub(super) fn with_holder_limit(mut self, limit: std::num::NonZeroUsize) -> Self {
        self.holder_limit = limit.get();
        self
    }

    fn reserve_holder(&mut self, publisher: ConnectionId, holder: MediaHolder) -> Option<()> {
        let id = holder.cutoff.id();
        if let Some(holders) = self.holders.get_mut(&publisher) {
            holders.lifetimes.try_reserve(1).ok()?;
            holders.lifetimes.insert(id, holder);
        } else {
            self.holders.try_reserve(1).ok()?;
            let mut holders = PublisherHolders::default();
            holders.lifetimes.try_reserve(1).ok()?;
            holders.lifetimes.insert(id, holder);
            self.holders.insert(publisher, holders);
        }
        Some(())
    }

    pub(super) fn holders(
        &self,
        publisher: ConnectionId,
    ) -> Option<&HashMap<WorkerMediaBindingId, MediaHolder>> {
        self.holders
            .get(&publisher)
            .map(|holders| &holders.lifetimes)
    }

    pub(super) fn observe_drained(
        &mut self,
        shard: ShardId,
        retired: &WorkerMediaRetirement,
    ) -> Vec<PublicationKey> {
        if (shard != retired.binding.origin && shard != retired.binding.destination)
            || !retired.cutoff.is_drained()
        {
            return Vec::new();
        }
        let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.holders.entry(retired.publisher)
        else {
            return Vec::new();
        };
        let holders = entry.get_mut();
        if holders
            .lifetimes
            .get(&retired.cutoff.id())
            .is_none_or(|holder| {
                holder.relation != retired.binding || !holder.cutoff.same_lifetime(&retired.cutoff)
            })
        {
            return Vec::new();
        }
        holders.lifetimes.remove(&retired.cutoff.id());
        let mut retry: Vec<_> = std::mem::take(&mut holders.deferred).into_iter().collect();
        if holders.lifetimes.is_empty() {
            entry.remove();
        }
        retry.sort_unstable_by_key(|key| (*key.as_bytes(), key.kind()));
        retry
    }

    pub(super) fn accepts_install(&self, receipt: &WorkerMediaInstallReceipt) -> bool {
        self.bindings
            .get(&receiver_key(receipt.binding))
            .and_then(|by_source| by_source.get(&receipt.binding.incarnation))
            .is_some_and(|binding| {
                binding.relation == receipt.binding
                    && binding.control.cutoff.same_lifetime(&receipt.cutoff)
            })
    }

    pub(super) fn receiver_install(
        &self,
        relation: WorkerMediaRelation,
    ) -> Option<crate::shard_update::ShardUpdateOp> {
        let binding = self
            .bindings
            .get(&receiver_key(relation))?
            .get(&relation.incarnation)?;
        if binding.relation != relation || !binding.control.cutoff.has_sender() {
            return None;
        }
        Some(
            crate::shard_update::ShardUpdateOp::InstallWorkerMediaReceiver {
                binding: relation,
                encoding: binding.encoding,
                emission: binding.emission,
                replica: binding
                    .group
                    .and_then(|key| self.groups.get(&key))
                    .map(|group| group.route.replica()),
                control: binding.control.clone(),
            },
        )
    }

    pub(super) fn rollback_pending(
        &mut self,
        receipt: &WorkerMediaInstallReceipt,
    ) -> Option<WorkerMediaRetirement> {
        if !self.accepts_install(receipt) || !receipt.cutoff.fence_pending() {
            return None;
        }
        let by_source = self.bindings.get_mut(&receiver_key(receipt.binding))?;
        let binding = by_source.remove(&receipt.binding.incarnation)?;
        if by_source.is_empty() {
            self.bindings.remove(&receiver_key(receipt.binding));
        }
        Some(self.fence(binding))
    }

    pub(super) fn ordered_publisher(&self, ready: ShardDataReady) -> Option<ConnectionId> {
        let installed = self
            .bindings
            .get(&receiver_key(ready.binding))?
            .get(&ready.binding.incarnation)?;
        (installed.relation == ready.binding
            && installed.control.cutoff.is_active()
            && matches!(&installed.control.prepared, PreparedMediaControl::Ordered(port) if port.id() == ready.port))
        .then_some(installed.publisher)
    }

    pub(super) fn retire(
        &mut self,
        shard: ShardId,
        origin: ShardId,
        source: PublicationSource,
    ) -> Vec<WorkerMediaRetirement> {
        let key = (shard, source.publication, origin);
        let Some(bindings) = self.bindings.get_mut(&key) else {
            return Vec::new();
        };
        let withdrawn: Vec<_> = bindings
            .extract_if(.., |_, binding| binding.publisher == source.publisher)
            .map(|(_, binding)| binding)
            .collect();
        if bindings.is_empty() {
            self.bindings.remove(&key);
        }
        withdrawn
            .into_iter()
            .map(|binding| self.fence(binding))
            .collect()
    }

    fn fence(&mut self, binding: Binding) -> WorkerMediaRetirement {
        binding.control.cutoff.fence();
        let mut replica = None;
        if let Some(key) = binding.group
            && let Entry::Occupied(mut entry) = self.groups.entry(key)
        {
            let group = entry.get_mut();
            replica = Some(group.route.replica());
            group.bindings = group.bindings.saturating_sub(1);
            if group.bindings == 0 {
                entry.remove();
            }
        }
        WorkerMediaRetirement {
            publisher: binding.publisher,
            binding: binding.relation,
            replica,
            cutoff: binding.control.cutoff,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{entity::TrackKind, route::fabric::WorkerMediaOwner};
    use std::num::NonZeroUsize;

    #[test]
    fn installed_source_joins_retained_receivers_until_the_last_reason_is_withdrawn() {
        let (mesh, _inboxes) = MediaMesh::new(NonZeroUsize::MIN, NonZeroUsize::MIN);
        let mut workers = FabricWorkers::new(mesh, vec![0, 0]);
        let publisher = ConnectionId::new();
        let source = PublicationSource {
            publication: publisher.fixture_publication(TrackKind::Data, "demand"),
            publisher,
        };
        let origin = ShardId::new(0);
        let destination = ShardId::new(1);
        let first = ConnectionId::new();
        let second = ConnectionId::new();
        let update = |receiver_changes| ReceiverUpdate {
            source,
            receiver_changes,
            remote_demand_change: None,
        };
        let admit = update(vec![
            ReceiverChange::Install(first),
            ReceiverChange::Install(second),
        ]);
        assert!(
            workers
                .reconcile_demand(
                    source,
                    Some((origin, MediaOffers::new())),
                    [(destination, &admit)].into_iter()
                )
                .is_empty()
        );

        let mut offers = MediaOffers::new();
        offers.push(MediaOffer {
            incarnation: NonZeroU64::MIN,
            encoding: None,
            emission: Emission::data(false),
            policy: MediaPolicy::Unsequenced,
        });
        let installed = Some((origin, offers));
        let staged = workers.reconcile_demand(source, installed.clone(), std::iter::empty());
        let [(shard, ShardUpdateOp::InstallWorkerMediaSender { control, .. })] = staged.as_slice()
        else {
            panic!("retained receiver reasons should share one sender install");
        };
        assert_eq!(*shard, origin);
        let remove = update(vec![ReceiverChange::Withdraw(first)]);
        let remaining = workers.reconcile_demand(
            source,
            installed.clone(),
            [(destination, &remove)].into_iter(),
        );
        let [(_, ShardUpdateOp::InstallWorkerMediaSender { control: same, .. })] =
            remaining.as_slice()
        else {
            panic!("withdrawing one receiver must leave the other receiver's binding live");
        };
        assert!(same.cutoff.same_lifetime(&control.cutoff));
        assert!(same.cutoff.is_live());

        let remove = update(vec![ReceiverChange::Withdraw(second)]);
        let retired = workers.reconcile_demand(
            source,
            installed.clone(),
            [(destination, &remove)].into_iter(),
        );
        let [
            (sender, ShardUpdateOp::RetireWorkerMediaSender(send)),
            (receiver, ShardUpdateOp::RetireWorkerMediaReceiver(recv)),
        ] = retired.as_slice()
        else {
            panic!("last receiver withdrawal must retire both owners");
        };
        assert_eq!((*sender, *receiver), (origin, destination));
        assert!(send.cutoff.same_lifetime(&control.cutoff));
        assert!(recv.cutoff.same_lifetime(&control.cutoff));
        assert!(!control.cutoff.is_live());
        assert!(
            workers
                .reconcile_demand(source, installed, [(destination, &remove)].into_iter())
                .is_empty()
        );
    }

    #[test]
    fn withdrawn_worker_lifetime_retains_its_credit_until_both_owners_drain() {
        let (mesh, _inboxes) = MediaMesh::new(NonZeroUsize::MIN, NonZeroUsize::MIN);
        let mut workers = FabricWorkers::new(mesh, vec![0, 0]);
        let publisher = ConnectionId::new();
        let relation = WorkerMediaRelation {
            destination: ShardId::new(1),
            publication: publisher.fixture_publication(TrackKind::Data, "holder"),
            origin: ShardId::new(0),
            incarnation: NonZeroU64::MIN,
        };
        let source = PublicationSource {
            publication: relation.publication,
            publisher,
        };
        assert!(
            workers
                .prepare_demand(
                    source,
                    relation.origin,
                    relation.destination,
                    MediaOffers::new()
                )
                .next()
                .is_none()
        );
        let mut offers = MediaOffers::new();
        offers.push(MediaOffer {
            incarnation: relation.incarnation,
            encoding: None,
            emission: Emission::data(false),
            policy: MediaPolicy::Unsequenced,
        });
        let first_install = {
            let mut installs =
                workers.prepare_demand(source, relation.origin, relation.destination, offers);
            let first = installs.next();
            assert!(installs.next().is_none());
            first
        };
        let Some((
            shard,
            ShardUpdateOp::InstallWorkerMediaSender {
                binding,
                control: first,
                ..
            },
        )) = first_install
        else {
            panic!("expected one sender install from a matching demand and source offer");
        };
        assert_eq!(shard, relation.origin);
        assert_eq!(binding, relation);
        let (_group, other) = workers
            .prepare(
                ConnectionId::new(),
                WorkerMediaRelation {
                    incarnation: NonZeroU64::new(2).unwrap(),
                    ..relation
                },
                MediaPolicy::Unsequenced,
                None,
                Emission::data(false),
            )
            .unwrap();
        let mut retired = workers.retire(relation.destination, relation.origin, source);
        assert_eq!(retired.len(), 1);
        let retired = retired.pop().unwrap();
        assert_eq!(retired.publisher, publisher);
        assert!(retired.cutoff.same_lifetime(&first.cutoff));
        assert!(!first.cutoff.is_live());
        assert!(other.cutoff.is_live());
        assert_eq!(workers.holders(publisher).unwrap().len(), 1);

        let (_group, next) = workers
            .prepare(
                publisher,
                relation,
                MediaPolicy::Unsequenced,
                None,
                Emission::data(false),
            )
            .unwrap();
        assert_eq!(workers.holders(publisher).unwrap().len(), 2);
        assert!(
            !retired
                .cutoff
                .confirm_owner_drained(WorkerMediaOwner::Sender)
        );
        workers.observe_drained(relation.origin, &retired);
        assert_eq!(workers.holders(publisher).unwrap().len(), 2);
        assert!(
            retired
                .cutoff
                .confirm_owner_drained(WorkerMediaOwner::Receiver)
        );
        workers.observe_drained(ShardId::new(2), &retired);
        assert_eq!(workers.holders(publisher).unwrap().len(), 2);
        workers.observe_drained(relation.destination, &retired);
        let holders = workers.holders(publisher).unwrap();
        assert_eq!(holders.len(), 1);
        let next_holder = holders.get(&next.cutoff.id()).unwrap();
        assert!(next_holder.cutoff.same_lifetime(&next.cutoff));
        assert!(!next_holder.cutoff.is_drained());
    }
}
