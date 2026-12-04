use std::{
    collections::{BTreeMap, btree_map::Entry},
    num::NonZeroU64,
};

use pulsebeam_fabric::media::worker::{MediaMesh, PreparedFeedback, PreparedMediaGroup};

use crate::route::{NodeRouteAddress, fabric::ShardBinding};

type GroupKey = (NonZeroU64, usize);

struct Group {
    route: PreparedMediaGroup,
    bindings: usize,
}

struct Binding {
    group: Option<GroupKey>,
    feedback: Option<PreparedFeedback>,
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
        binding: ShardBinding,
        needs_feedback: bool,
    ) -> Option<(Option<PreparedMediaGroup>, Option<PreparedFeedback>)> {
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
                let feedback = if needs_feedback {
                    Some(self.mesh.prepare_feedback(origin, binding.incarnation)?)
                } else {
                    None
                };
                let group = if worker == origin {
                    None
                } else {
                    let key = (binding.incarnation, worker);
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
                entry.insert(Binding { group, feedback })
            }
        };
        let route = installed
            .group
            .and_then(|key| self.groups.get(&key))
            .map(|group| group.route.clone());
        (installed.feedback.is_some() == needs_feedback)
            .then(|| (route, installed.feedback.clone()))
    }

    pub(super) fn retire(&mut self, address: NodeRouteAddress) {
        let Some(bindings) = self.bindings.remove(&address) else {
            return;
        };
        for key in bindings.into_values().filter_map(|binding| binding.group) {
            if let Entry::Occupied(mut entry) = self.groups.entry(key) {
                let group = entry.get_mut();
                group.bindings -= 1;
                if group.bindings == 0 {
                    entry.remove();
                }
            }
        }
    }
}
