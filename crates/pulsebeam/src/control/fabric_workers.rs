use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, btree_map::Entry},
    num::NonZeroU64,
};

use pulsebeam_fabric::media::worker::{MediaMesh, PreparedMediaControl, PreparedMediaGroup};

use crate::{
    entity::{ConnectionId, PublicationKey},
    fabric_node::fabric_owner::worker_media::{
        RtpSourceEncoding, ShardDataReady, WorkerMediaControl, WorkerMediaInstall,
        WorkerMediaInstallReceipt, WorkerMediaRelation, WorkerMediaRetirement,
    },
    route::RoutePartition,
    route::publication::PublicationSource,
};
use pulsebeam_fabric::media::{
    fanout::Emission,
    worker::{
        MediaAdmission as WorkerMediaCutoff, MediaBindingId as WorkerMediaBindingId,
        MediaOwner as WorkerMediaOwner,
    },
};

#[derive(Default)]
pub(super) struct WorkerMediaChanges {
    pub installs: Vec<WorkerMediaInstall>,
    pub retirements: Vec<WorkerMediaRetirement>,
}

impl WorkerMediaChanges {
    pub(super) fn is_empty(&self) -> bool {
        self.installs.is_empty() && self.retirements.is_empty()
    }
}

pub(super) enum WorkerMediaProgress {
    PrepareReceiver(WorkerMediaInstall),
    Fence(WorkerMediaRetirement),
    Active {
        publisher: ConnectionId,
        relation: WorkerMediaRelation,
        id: WorkerMediaBindingId,
    },
}

pub(super) struct WorkerMediaRetired {
    pub publisher: ConnectionId,
    pub relation: WorkerMediaRelation,
    pub id: WorkerMediaBindingId,
    pub retry: Vec<PublicationKey>,
}

type GroupKey = (NonZeroU64, usize, MediaPolicy);
type WorkerInterestKey = (RoutePartition, PublicationKey, RoutePartition);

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
    confirmed: bool,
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
    origin: RoutePartition,
    destinations: BTreeSet<RoutePartition>,
}

pub(super) struct FabricWorkers {
    demand: HashMap<PublicationSource, WorkerDemand>,
    mesh: MediaMesh,
    workers: Vec<usize>,
    lost_owners: HashSet<RoutePartition>,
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
            lost_owners: HashSet::new(),
            groups: BTreeMap::new(),
            bindings: HashMap::new(),
            demand: HashMap::new(),
            holders: HashMap::new(),
            holder_limit: MAX_LIFETIMES_PER_PUBLISHER,
        }
    }

    pub(super) fn reconcile_demand(
        &mut self,
        source: PublicationSource,
        installed: Option<(RoutePartition, MediaOffers)>,
        destinations: impl Iterator<Item = RoutePartition>,
    ) -> WorkerMediaChanges {
        let mut changes = WorkerMediaChanges::default();
        self.cancel_deferred(source);
        let previous = self.demand.remove(&source);
        let next = installed.map(|(origin, offers)| {
            let destinations = destinations
                .filter(|&destination| destination != origin)
                .collect();
            (
                WorkerDemand {
                    origin,
                    destinations,
                },
                offers,
            )
        });
        if let Some(previous) = previous {
            for destination in previous.destinations {
                if next.as_ref().is_none_or(|(next, _)| {
                    previous.origin != next.origin || !next.destinations.contains(&destination)
                }) {
                    changes
                        .retirements
                        .extend(self.retire(destination, previous.origin, source));
                }
            }
        }
        if let Some((next, offers)) = next {
            for &destination in &next.destinations {
                changes.installs.extend(self.prepare_demand(
                    source,
                    next.origin,
                    destination,
                    offers.clone(),
                ));
            }
            if !next.destinations.is_empty() {
                self.demand.insert(source, next);
            }
        }
        changes
    }

    fn cancel_deferred(&mut self, source: PublicationSource) {
        if let Some(holders) = self.holders.get_mut(&source.publisher) {
            holders.deferred.remove(&source.publication);
        }
    }

    fn prepare_demand(
        &mut self,
        source: PublicationSource,
        origin: RoutePartition,
        destination: RoutePartition,
        offers: MediaOffers,
    ) -> impl Iterator<Item = WorkerMediaInstall> + '_ {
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
            Some(
                self.receiver_install(binding)
                    .unwrap_or(WorkerMediaInstall::Sender {
                        binding,
                        group,
                        control,
                    }),
            )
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
        if self.lost_owners.contains(&binding.origin)
            || self.lost_owners.contains(&binding.destination)
        {
            return None;
        }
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
                    confirmed: false,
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
        shard: RoutePartition,
        retired: &WorkerMediaRetirement,
    ) -> Option<WorkerMediaRetired> {
        if (shard != retired.binding.origin && shard != retired.binding.destination)
            || !retired.cutoff.is_drained()
        {
            return None;
        }
        let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.holders.entry(retired.publisher)
        else {
            return None;
        };
        let holders = entry.get_mut();
        let id = retired.cutoff.id();
        let holder = holders.lifetimes.get(&id)?;
        if holder.relation != retired.binding || !holder.cutoff.same_lifetime(&retired.cutoff) {
            return None;
        }
        holders.lifetimes.remove(&id);
        let mut retry: Vec<_> = std::mem::take(&mut holders.deferred).into_iter().collect();
        if holders.lifetimes.is_empty() {
            entry.remove();
        }
        retry.sort_unstable_by_key(|key| (*key.as_bytes(), key.kind()));
        Some(WorkerMediaRetired {
            publisher: retired.publisher,
            relation: retired.binding,
            id,
            retry,
        })
    }

    pub(super) fn observe_install(
        &mut self,
        shard: RoutePartition,
        receipt: &WorkerMediaInstallReceipt,
    ) -> Option<WorkerMediaProgress> {
        if receipt.partition() != shard || !self.accepts_install(receipt) {
            return None;
        }
        match (receipt.installed, receipt.side) {
            (true, WorkerMediaOwner::Sender) if !receipt.cutoff.is_active() => self
                .receiver_install(receipt.binding)
                .map(WorkerMediaProgress::PrepareReceiver),
            (true, WorkerMediaOwner::Receiver) if receipt.cutoff.is_active() => {
                let binding = self
                    .bindings
                    .get_mut(&receiver_key(receipt.binding))?
                    .get_mut(&receipt.binding.incarnation)?;
                if binding.confirmed {
                    return None;
                }
                binding.confirmed = true;
                Some(WorkerMediaProgress::Active {
                    publisher: binding.publisher,
                    relation: binding.relation,
                    id: receipt.cutoff.id(),
                })
            }
            (false, side) if side != WorkerMediaOwner::Sender || !receipt.cutoff.has_sender() => {
                self.rollback_pending(receipt)
                    .map(WorkerMediaProgress::Fence)
            }
            _ => None,
        }
    }

    fn accepts_install(&self, receipt: &WorkerMediaInstallReceipt) -> bool {
        self.bindings
            .get(&receiver_key(receipt.binding))
            .and_then(|by_source| by_source.get(&receipt.binding.incarnation))
            .is_some_and(|binding| {
                binding.relation == receipt.binding
                    && binding.control.cutoff.same_lifetime(&receipt.cutoff)
            })
    }

    fn receiver_install(&self, relation: WorkerMediaRelation) -> Option<WorkerMediaInstall> {
        let binding = self
            .bindings
            .get(&receiver_key(relation))?
            .get(&relation.incarnation)?;
        if binding.relation != relation || !binding.control.cutoff.has_sender() {
            return None;
        }
        Some(WorkerMediaInstall::Receiver {
            binding: relation,
            encoding: binding.encoding,
            emission: binding.emission,
            replica: binding
                .group
                .and_then(|key| self.groups.get(&key))
                .map(|group| group.route.replica()),
            control: binding.control.clone(),
        })
    }

    fn rollback_pending(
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
        shard: RoutePartition,
        origin: RoutePartition,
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

    pub(super) fn lose_owner(&mut self, shard: RoutePartition) -> Vec<WorkerMediaRetirement> {
        self.lost_owners.insert(shard);
        let withdrawn: Vec<_> = self
            .bindings
            .extract_if(|(destination, _, origin), _| *origin == shard || *destination == shard)
            .flat_map(|(_, by_source)| by_source.into_values())
            .collect();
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
    use crate::entity::TrackKind;
    use std::num::NonZeroUsize;

    #[test]
    fn exact_worker_receipts_activate_once_until_destination_withdrawal() {
        let (mesh, _inboxes) = MediaMesh::new(NonZeroUsize::MIN, NonZeroUsize::MIN);
        let mut workers = FabricWorkers::new(mesh, vec![0, 0]);
        let publisher = ConnectionId::new();
        let source = PublicationSource {
            publication: publisher.fixture_publication(TrackKind::Data, "demand"),
            publisher,
        };
        let origin = RoutePartition::new(0);
        let destination = RoutePartition::new(1);
        assert!(
            workers
                .reconcile_demand(
                    source,
                    Some((origin, MediaOffers::new())),
                    std::iter::once(destination)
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
        let staged =
            workers.reconcile_demand(source, installed.clone(), std::iter::once(destination));
        let [
            WorkerMediaInstall::Sender {
                binding, control, ..
            },
        ] = staged.installs.as_slice()
        else {
            panic!("the available media offer must prepare one exact sender");
        };
        assert_eq!(staged.installs[0].partition(), origin);
        let remaining =
            workers.reconcile_demand(source, installed.clone(), std::iter::once(destination));
        let [WorkerMediaInstall::Sender { control: same, .. }] = remaining.installs.as_slice()
        else {
            panic!("unchanged destination demand must retain the binding");
        };
        assert!(same.cutoff.same_lifetime(&control.cutoff));
        assert!(same.cutoff.is_live());

        let mut receipt = WorkerMediaInstallReceipt {
            binding: *binding,
            cutoff: control.cutoff.clone(),
            side: WorkerMediaOwner::Sender,
            installed: true,
        };
        assert!(control.cutoff.sender_installed());
        assert!(workers.observe_install(destination, &receipt).is_none());
        assert!(matches!(
            workers.observe_install(origin, &receipt),
            Some(WorkerMediaProgress::PrepareReceiver(_))
        ));
        receipt.side = WorkerMediaOwner::Receiver;
        assert!(workers.observe_install(destination, &receipt).is_none());
        assert!(control.cutoff.receiver_installed());
        assert!(matches!(workers.observe_install(destination, &receipt),
            Some(WorkerMediaProgress::Active { publisher: owner, relation, id })
            if owner == publisher && relation == *binding && id == control.cutoff.id()));
        assert!(workers.observe_install(destination, &receipt).is_none());

        let retired = workers.reconcile_demand(source, installed.clone(), std::iter::empty());
        assert!(retired.installs.is_empty());
        let [retirement] = retired.retirements.as_slice() else {
            panic!("last receiver withdrawal must retire the binding");
        };
        assert_eq!(
            (retirement.binding.origin, retirement.binding.destination),
            (origin, destination)
        );
        assert!(retirement.cutoff.same_lifetime(&control.cutoff));
        assert!(!control.cutoff.is_live());
        assert!(workers.observe_install(destination, &receipt).is_none());
        assert!(
            workers
                .reconcile_demand(source, installed, std::iter::empty())
                .is_empty()
        );
    }

    #[test]
    fn withdrawn_worker_lifetime_retains_its_credit_until_both_owners_drain() {
        let (mesh, _inboxes) = MediaMesh::new(NonZeroUsize::MIN, NonZeroUsize::MIN);
        let mut workers = FabricWorkers::new(mesh, vec![0, 0]);
        let publisher = ConnectionId::new();
        let relation = WorkerMediaRelation {
            destination: RoutePartition::new(1),
            publication: publisher.fixture_publication(TrackKind::Data, "holder"),
            origin: RoutePartition::new(0),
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
        assert_eq!(
            first_install.as_ref().map(WorkerMediaInstall::partition),
            Some(relation.origin)
        );
        let Some(WorkerMediaInstall::Sender {
            binding,
            control: first,
            ..
        }) = first_install
        else {
            panic!("expected one sender install from a matching demand and source offer");
        };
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
        assert!(workers.observe_drained(relation.origin, &retired).is_none());
        assert_eq!(workers.holders(publisher).unwrap().len(), 2);
        assert!(
            retired
                .cutoff
                .confirm_owner_drained(WorkerMediaOwner::Receiver)
        );
        assert!(
            workers
                .observe_drained(RoutePartition::new(2), &retired)
                .is_none()
        );
        assert_eq!(workers.holders(publisher).unwrap().len(), 2);
        let event = workers
            .observe_drained(relation.destination, &retired)
            .unwrap();
        assert_eq!(
            (event.publisher, event.relation, event.id),
            (publisher, relation, first.cutoff.id())
        );
        assert!(workers.observe_drained(relation.origin, &retired).is_none());
        let holders = workers.holders(publisher).unwrap();
        assert_eq!(holders.len(), 1);
        let next_holder = holders.get(&next.cutoff.id()).unwrap();
        assert!(next_holder.cutoff.same_lifetime(&next.cutoff));
        assert!(!next_holder.cutoff.is_drained());
    }
}
