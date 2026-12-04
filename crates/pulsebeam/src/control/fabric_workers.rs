use std::{
    collections::{BTreeMap, btree_map::Entry},
    num::NonZeroU64,
};

use pulsebeam_fabric::media::worker::{MediaMesh, PreparedMediaControl, PreparedMediaGroup};

use crate::route::{
    NodeRouteAddress,
    fabric::{WorkerMediaControl, WorkerMediaCutoff, WorkerMediaRelation},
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
        let installed = match self
            .bindings
            .entry(binding.destination)
            .or_default()
            .entry(binding.incarnation)
        {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let group = if worker == origin {
                    None
                } else {
                    let key = (binding.incarnation, worker, policy);
                    let group = match self.groups.entry(key) {
                        Entry::Occupied(entry) => entry.into_mut(),
                        Entry::Vacant(entry) => entry.insert(Group {
                            route: self.mesh.prepare(worker, binding.incarnation)?,
                            bindings: 0,
                        }),
                    };
                    group.bindings += 1;
                    Some(key)
                };
                let route = group
                    .and_then(|key| self.groups.get(&key))
                    .map(|group| &group.route);
                let prepared = match policy {
                    MediaPolicy::Unsequenced => PreparedMediaControl::Unsequenced,
                    MediaPolicy::Rtp => PreparedMediaControl::Rtp(
                        self.mesh.prepare_feedback(origin, binding.incarnation)?,
                    ),
                    MediaPolicy::Ordered => PreparedMediaControl::Ordered(
                        self.mesh
                            .prepare_ordered(origin, worker, binding.incarnation, route)?,
                    ),
                };
                entry.insert(Binding {
                    group,
                    policy,
                    control: WorkerMediaControl {
                        cutoff: WorkerMediaCutoff::new(),
                        prepared,
                    },
                })
            }
        };
        let route = installed
            .group
            .and_then(|key| self.groups.get(&key))
            .map(|group| group.route.clone());
        (installed.policy == policy).then(|| (route, installed.control.clone()))
    }

    pub(super) fn retire(&mut self, address: NodeRouteAddress) {
        let Some(bindings) = self.bindings.remove(&address) else {
            return;
        };
        for binding in bindings.into_values() {
            binding.control.cutoff.fence();
            if let Some(key) = binding.group
                && let Entry::Occupied(mut entry) = self.groups.entry(key)
            {
                let group = entry.get_mut();
                group.bindings -= 1;
                if group.bindings == 0 {
                    entry.remove();
                }
            }
        }
    }
}
