use std::{
    collections::{BTreeMap, HashMap, btree_map::Entry},
    num::NonZeroU64,
};

use pulsebeam_fabric::media::worker::{MediaMesh, PreparedMediaControl, PreparedMediaGroup};

use crate::{
    entity::PublicationKey,
    id::ShardId,
    route::fabric::{
        RtpSourceEncoding, ShardDataReady, WorkerMediaControl, WorkerMediaCutoff,
        WorkerMediaInstallReceipt, WorkerMediaRelation, WorkerMediaRetirement, local::Emission,
    },
};

type GroupKey = (NonZeroU64, usize, MediaPolicy);
type WorkerInterestKey = (ShardId, PublicationKey, ShardId);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum MediaPolicy {
    Unsequenced,
    Rtp,
    Ordered,
}

struct Group {
    route: PreparedMediaGroup,
    bindings: usize,
}

struct Binding {
    relation: WorkerMediaRelation,
    group: Option<GroupKey>,
    policy: MediaPolicy,
    control: WorkerMediaControl,
    encoding: Option<RtpSourceEncoding>,
    emission: Emission,
}

pub(super) struct FabricWorkers {
    mesh: MediaMesh,
    workers: Vec<usize>,
    groups: BTreeMap<GroupKey, Group>,
    bindings: HashMap<WorkerInterestKey, BTreeMap<NonZeroU64, Binding>>,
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
        }
    }

    pub(super) fn prepare(
        &mut self,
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
            return (installed.relation == binding
                && installed.policy == policy
                && installed.encoding == encoding
                && installed.emission == emission
                && installed.control.cutoff.is_live())
            .then(|| (route, installed.control.clone()));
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
        if let (Some(key), Some(route)) = (group, &route) {
            let group = self.groups.entry(key).or_insert_with(|| Group {
                route: route.clone(),
                bindings: 0,
            });
            group.bindings = group.bindings.checked_add(1)?;
        }
        let control = WorkerMediaControl {
            cutoff: WorkerMediaCutoff::default(),
            prepared,
        };
        self.bindings
            .entry(receiver_key(binding))
            .or_default()
            .insert(
                binding.incarnation,
                Binding {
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

    pub(super) fn accepts_ordered_readiness(&self, ready: ShardDataReady) -> bool {
        self.bindings.get(&receiver_key(ready.binding)).and_then(|by_source| by_source.get(&ready.binding.incarnation)).is_some_and(|installed| {
            installed.relation == ready.binding
                && installed.control.cutoff.is_active()
                && matches!(&installed.control.prepared, PreparedMediaControl::Ordered(port) if port.id() == ready.port)
        })
    }

    pub(super) fn retire(
        &mut self,
        shard: ShardId,
        origin: ShardId,
        publication: PublicationKey,
    ) -> Vec<WorkerMediaRetirement> {
        let Some(bindings) = self.bindings.remove(&(shard, publication, origin)) else {
            return Vec::new();
        };
        bindings
            .into_values()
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
            binding: binding.relation,
            replica,
            cutoff: binding.control.cutoff,
        }
    }
}
