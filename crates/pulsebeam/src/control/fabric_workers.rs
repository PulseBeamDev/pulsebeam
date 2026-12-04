use std::{
    collections::{BTreeMap, btree_map::Entry},
    num::NonZeroU64,
};

use pulsebeam_fabric::media::worker::{MediaMesh, PreparedMediaControl, PreparedMediaGroup};

use crate::route::{
    NodeRouteAddress,
    fabric::{
        ShardDataReady, WorkerMediaControl, WorkerMediaCutoff, WorkerMediaRelation,
        WorkerMediaRetirement,
    },
};

type GroupKey = (NonZeroU64, usize, MediaPolicy);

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
}

pub(super) struct FabricWorkers {
    mesh: MediaMesh,
    workers: Vec<usize>,
    groups: BTreeMap<GroupKey, Group>,
    bindings: BTreeMap<NodeRouteAddress, BTreeMap<NonZeroU64, Binding>>,
}

impl FabricWorkers {
    pub(super) fn new(mesh: MediaMesh, workers: Vec<usize>) -> Self {
        Self {
            mesh,
            workers,
            groups: BTreeMap::new(),
            bindings: BTreeMap::new(),
        }
    }

    pub(super) fn prepare(
        &mut self,
        binding: WorkerMediaRelation,
        policy: MediaPolicy,
    ) -> Option<(Option<PreparedMediaGroup>, WorkerMediaControl)> {
        let &origin = self.workers.get(binding.origin.index())?;
        let &worker = self.workers.get(binding.destination.shard().index())?;
        if let Some(installed) = self
            .bindings
            .get(&binding.destination)
            .and_then(|by_source| by_source.get(&binding.incarnation))
        {
            let route = installed
                .group
                .and_then(|key| self.groups.get(&key))
                .map(|group| group.route.clone());
            return (installed.relation == binding && installed.policy == policy)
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
            cutoff: WorkerMediaCutoff::new(),
            prepared,
        };
        self.bindings
            .entry(binding.destination)
            .or_default()
            .insert(
                binding.incarnation,
                Binding {
                    relation: binding,
                    group,
                    policy,
                    control: control.clone(),
                },
            );
        Some((route, control))
    }

    pub(super) fn accepts_ordered_readiness(&self, ready: ShardDataReady) -> bool {
        self.bindings.get(&ready.binding.destination).and_then(|by_source| by_source.get(&ready.binding.incarnation)).is_some_and(|installed| {
            installed.relation == ready.binding
                && installed.control.cutoff.is_live()
                && matches!(&installed.control.prepared, PreparedMediaControl::Ordered(port) if port.id() == ready.port)
        })
    }

    pub(super) fn retire(&mut self, address: NodeRouteAddress) -> Vec<WorkerMediaRetirement> {
        let Some(bindings) = self.bindings.remove(&address) else {
            return Vec::new();
        };
        bindings
            .into_values()
            .map(|binding| {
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
            })
            .collect()
    }
}
