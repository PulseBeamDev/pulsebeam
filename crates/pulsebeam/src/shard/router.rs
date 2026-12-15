use crate::fabric::{Emission, MAX_BRANCHES};
use crate::id::ShardId;
use crate::keys::ParticipantHandle;
use crate::route::fabric::{LiveNetworkChild, subscriber::Subscriber};
use crate::route::{NodeRouteAddress, RouteRuntime};
use slotmap::SlotMap;
use std::{collections::HashMap, num::NonZeroU64};

pub(crate) use crate::keys::TrackHandle;

const MAX_RESERVED_IMPORTS: usize = 4;

struct Import {
    incarnation: NonZeroU64,
    emission: Emission,
    children: Vec<NetworkChild>,
}

impl Import {
    fn fence_if_unused(&self, track: &TrackRuntime) {
        if track.subscriptions.is_empty()
            && !track.plan.as_ref().is_some_and(|plan| plan.wan_transit)
        {
            for child in &self.children {
                child.binding.cutoff.fence();
            }
        }
    }
}

struct NetworkChild {
    spec: LiveNetworkChild,
    binding: crate::link::wan_host::LiveBinding,
}

impl Drop for NetworkChild {
    fn drop(&mut self) {
        self.binding.cutoff.fence();
    }
}

struct TrackRuntime {
    id: crate::entity::PublicationKey,
    origin: Option<ParticipantHandle>,
    publisher: Option<ParticipantHandle>,
    plan: Option<InstalledTrackPlan>,
    subscriptions: Vec<LocalSubscription>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct InstalledTrackPlan {
    pub remote: Vec<crate::shard_update::CompiledRoute>,
    pub wan_transit: bool,
    pub direct_demand: bool,
}

struct LocalSubscription {
    destination: ParticipantHandle,
    subscriber: Subscriber,
}

pub(crate) struct ShardRuntime {
    pub(super) fabric: Option<crate::fabric::Control>,
    tracks: SlotMap<TrackHandle, TrackRuntime>,
    track_handles: HashMap<crate::entity::PublicationKey, TrackHandle>,
    imports: HashMap<TrackHandle, Import>,
    pub(crate) routes: RouteRuntime,
}

impl ShardRuntime {
    pub fn new(shard_id: ShardId) -> Self {
        Self {
            tracks: SlotMap::with_key(),
            track_handles: HashMap::new(),
            imports: HashMap::new(),
            fabric: None,
            routes: RouteRuntime::new(shard_id),
        }
    }

    pub(crate) fn track_handle(
        &self,
        publication_id: crate::entity::PublicationKey,
    ) -> Option<TrackHandle> {
        self.track_handles.get(&publication_id).copied()
    }

    pub(crate) fn publication_id(
        &self,
        handle: TrackHandle,
    ) -> Option<crate::entity::PublicationKey> {
        self.tracks.get(handle).map(|runtime| runtime.id)
    }

    pub(crate) fn fabric_plan(&self, handle: TrackHandle) -> Option<&InstalledTrackPlan> {
        self.tracks.get(handle)?.plan.as_ref()
    }

    pub(crate) fn fabric_subscribers(
        &self,
        handle: TrackHandle,
    ) -> impl Iterator<Item = ParticipantHandle> + '_ {
        self.tracks
            .get(handle)
            .into_iter()
            .flat_map(|track| track.subscriptions.iter())
            .map(|entry| entry.destination)
    }

    pub(super) fn imported_source(&self, track: TrackHandle) -> Option<&crate::fabric::Source> {
        self.imports
            .get(&track)?
            .children
            .iter()
            .find(|child| child.binding.cutoff.is_live())
            .map(|child| &child.binding.source)
    }

    pub(super) fn fabric_grants(
        &self,
        track: TrackHandle,
        destination: ParticipantHandle,
    ) -> impl Iterator<Item = &Subscriber> {
        self.tracks
            .get(track)
            .into_iter()
            .flat_map(|track| &track.subscriptions)
            .filter(move |entry| entry.destination == destination && entry.subscriber.is_live())
            .map(|entry| &entry.subscriber)
    }

    pub(crate) fn source_origin(&self, handle: TrackHandle) -> Option<ParticipantHandle> {
        self.tracks.get(handle).and_then(|runtime| runtime.origin)
    }

    pub(crate) fn retire_track(&mut self, publication_id: crate::entity::PublicationKey) {
        let Some(handle) = self.track_handles.remove(&publication_id) else {
            return;
        };
        self.tracks.remove(handle);
        self.imports.remove(&handle);
    }

    pub(super) fn install_live_network_child(
        &mut self,
        child: LiveNetworkChild,
        binding: crate::link::wan_host::LiveBinding,
    ) -> Option<LiveNetworkChild> {
        let target = self.routes.resolve(child.destination)?;
        let track = self.tracks.get(target)?;
        let plan = track.plan.as_ref()?;
        let subscribers = &track.subscriptions;
        if !binding.cutoff.is_live()
            || !binding.source.is_live()
            || binding.source.publication() != child.input.publication
            || binding.source.emission() != child.input.emission
            || !child.input.valid_window()
            || self.publication_id(target) != Some(child.input.publication)
            || (!plan.wan_transit && !subscribers.iter().any(|entry| entry.subscriber.is_live()))
            || subscribers.len() > MAX_BRANCHES
        {
            return None;
        }
        if track.origin.is_some()
            || track.publisher.is_some()
            || !child.input.emission.fits(track.id.kind())
            || self.imports.values().any(|source| {
                source.children.iter().any(|bound| {
                    bound.spec.input.ingress == child.input.ingress && bound.spec != child
                })
            })
        {
            return None;
        }
        if let Some(source) = self.imports.get_mut(&target) {
            let children = &mut source.children;
            if source.incarnation != child.input.incarnation
                || source.emission != child.input.emission
                || children
                    .iter()
                    .filter(|entry| entry.binding.cutoff.is_live())
                    .any(|entry| !entry.binding.source.same_installation(&binding.source))
            {
                return None;
            }
            if let Some(existing) = children.iter().find(|entry| entry.spec == child) {
                return (existing.binding.cutoff.id() == binding.cutoff.id()).then_some(child);
            }
            children.retain(|entry| entry.binding.cutoff.is_live());
            if children.len() >= MAX_BRANCHES {
                return None;
            }
            children.push(NetworkChild {
                spec: child,
                binding,
            });
        } else {
            if self.imports.len() >= MAX_RESERVED_IMPORTS {
                return None;
            }
            self.imports.insert(
                target,
                Import {
                    incarnation: child.input.incarnation,
                    emission: child.input.emission,
                    children: vec![NetworkChild {
                        spec: child,
                        binding,
                    }],
                },
            );
        }
        Some(child)
    }

    pub(super) fn retire_fabric_route(&mut self, address: NodeRouteAddress) {
        for source in self.imports.values_mut() {
            source
                .children
                .retain(|child| child.spec.destination != address);
        }
    }

    pub(crate) fn retire_fabric_participant(&mut self, participant: ParticipantHandle) {
        for (key, track) in &mut self.tracks {
            track
                .subscriptions
                .retain(|entry| entry.destination != participant);
            if let Some(source) = self.imports.get(&key) {
                source.fence_if_unused(track);
            }
        }
    }

    pub(crate) fn apply_fabric_plan(
        &mut self,
        track: TrackHandle,
        plan: Option<InstalledTrackPlan>,
    ) -> bool {
        let Some(bound) = self.tracks.get_mut(track) else {
            return false;
        };
        let previous = std::mem::replace(&mut bound.plan, plan);
        if let Some(source) = self.imports.get(&track) {
            source.fence_if_unused(bound);
        }
        previous.is_some()
    }

    pub(super) fn fabric_grant_matches(
        &self,
        track: TrackHandle,
        destination: ParticipantHandle,
        grant: &Subscriber,
    ) -> bool {
        self.tracks.get(track).is_some_and(|track| {
            track
                .subscriptions
                .iter()
                .any(|entry| entry.destination == destination && entry.subscriber.same_grant(grant))
        })
    }

    pub(super) fn change_fabric_interests(
        &mut self,
        track: TrackHandle,
        revoke: &[(ParticipantHandle, crate::route::fabric::subscriber::Target)],
        subscribe: &[(ParticipantHandle, Subscriber)],
    ) {
        let Some(bound) = self.tracks.get_mut(track) else {
            return;
        };
        bound
            .subscriptions
            .retain(|entry| !revoke.contains(&(entry.destination, entry.subscriber.target())));
        if !revoke.is_empty()
            && let Some(source) = self.imports.get(&track)
        {
            source.fence_if_unused(bound);
        }
        for (destination, subscriber) in subscribe {
            if !subscriber.is_live()
                || bound
                    .subscriptions
                    .iter()
                    .any(|entry| entry.subscriber.target() == subscriber.target())
            {
                continue;
            }
            bound.subscriptions.push(LocalSubscription {
                destination: *destination,
                subscriber: subscriber.clone(),
            });
        }
    }

    pub(crate) fn install_track(
        &mut self,
        publication_id: crate::entity::PublicationKey,
        _descriptor: Option<&crate::shard_update::TrackDescriptor>,
        origin: Option<ParticipantHandle>,
        publisher: Option<ParticipantHandle>,
    ) -> TrackHandle {
        if let Some(handle) = self.track_handles.get(&publication_id).copied() {
            let Some(runtime) = self.tracks.get_mut(handle) else {
                debug_assert!(false, "a track identity must resolve to its shard handle");
                return handle;
            };
            debug_assert_eq!(
                runtime.origin, origin,
                "a runtime handle cannot change its publisher binding"
            );
            let replaced = runtime.origin.or(runtime.publisher) != origin.or(publisher);
            runtime.origin = origin;
            runtime.publisher = publisher;
            if replaced {
                self.imports.remove(&handle);
            }
            return handle;
        }
        let handle = self.tracks.insert(TrackRuntime {
            id: publication_id,
            origin,
            publisher,
            plan: None,
            subscriptions: Vec::new(),
        });
        self.track_handles.insert(publication_id, handle);
        handle
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::ShardId;
    use slotmap::SlotMap;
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
        let mut participant_keys = SlotMap::<ParticipantHandle, ()>::with_key();
        let origin_key = participant_keys.insert(());
        let descriptor = crate::shard_update::TrackDescriptor {
            origin: crate::entity::ConnectionId::new(),
        };
        let publication_id = publication_id(crate::entity::TrackKind::Video, "video");
        let key = runtime.install_track(publication_id, Some(&descriptor), Some(origin_key), None);
        let origin_before = runtime.tracks.get(key).unwrap().origin;
        assert_eq!(
            runtime.install_track(publication_id, Some(&descriptor), Some(origin_key), None),
            key
        );

        assert_eq!(runtime.tracks.get(key).unwrap().origin, origin_before);
        assert!(runtime.imports.is_empty());
    }
}
