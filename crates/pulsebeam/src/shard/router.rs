use crate::id::ShardId;
use crate::route::RouteRuntime;
use crate::shard_update::TrackPlan;
use slotmap::SlotMap;
use std::collections::HashMap;

pub(crate) use crate::keys::TrackHandle;

struct TrackRuntime {
    origin: Option<crate::entity::ConnectionId>,
    plan: Option<TrackPlan>,
}
pub(crate) struct ShardRuntime {
    tracks: SlotMap<TrackHandle, TrackRuntime>,
    track_handles: HashMap<crate::entity::PublicationKey, TrackHandle>,

    pub(crate) routes: RouteRuntime,
}

impl ShardRuntime {
    pub fn new(shard_id: ShardId) -> Self {
        Self {
            tracks: SlotMap::with_key(),
            track_handles: HashMap::new(),

            routes: RouteRuntime::new(shard_id),
        }
    }

    pub(crate) fn track_handle(
        &self,
        publication_id: crate::entity::PublicationKey,
    ) -> Option<TrackHandle> {
        self.track_handles.get(&publication_id).copied()
    }

    pub(crate) fn fabric_plan(&self, handle: TrackHandle) -> Option<&TrackPlan> {
        self.tracks.get(handle)?.plan.as_ref()
    }

    pub(crate) fn retire_track(&mut self, publication_id: crate::entity::PublicationKey) {
        let Some(handle) = self.track_handles.remove(&publication_id) else {
            return;
        };
        self.tracks.remove(handle);
    }
    pub(crate) fn apply_fabric_plan(
        &mut self,
        track: TrackHandle,
        plan: Option<TrackPlan>,
    ) -> bool {
        let Some(bound) = self.tracks.get_mut(track) else {
            return false;
        };
        let previous = std::mem::replace(&mut bound.plan, plan);

        previous.is_some()
    }

    pub(crate) fn install_track(
        &mut self,
        publication_id: crate::entity::PublicationKey,
        origin: Option<crate::entity::ConnectionId>,
    ) -> TrackHandle {
        if let Some(handle) = self.track_handles.get(&publication_id).copied() {
            debug_assert!(
                self.tracks
                    .get(handle)
                    .is_some_and(|runtime| runtime.origin == origin)
            );
            return handle;
        }
        let handle = self.tracks.insert(TrackRuntime { origin, plan: None });
        self.track_handles.insert(publication_id, handle);
        handle
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::ShardId;
    fn publication_id(
        kind: crate::entity::TrackKind,
        label: &str,
    ) -> crate::entity::PublicationKey {
        crate::entity::ConnectionId::new().fixture_publication(kind, label)
    }

    #[test]
    fn reinserting_a_live_track_runtime_preserves_its_forwarding_state() {
        let _rng = pulsebeam_runtime::rand::seeded_rng(1);
        let mut runtime = ShardRuntime::new(ShardId::new(0));
        let origin = crate::entity::ConnectionId::new();
        let publication_id = publication_id(crate::entity::TrackKind::Video, "video");
        let key = runtime.install_track(publication_id, Some(origin));
        runtime.apply_fabric_plan(key, Some(TrackPlan::default()));
        assert_eq!(runtime.install_track(publication_id, Some(origin)), key);
        assert_eq!(runtime.tracks.get(key).unwrap().origin, Some(origin));
        assert_eq!(runtime.fabric_plan(key), Some(&TrackPlan::default()));
    }
}
