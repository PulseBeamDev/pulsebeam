use std::collections::HashMap;

use pulsebeam_fabric::{
    interest::{Declaration, Membership},
    selector::NamedSources,
    source_selection::{self, Scope},
};

use crate::{
    entity::{
        ConnectionId, EndpointKey, ParticipantId, ProjectId, ProjectRoomKey, PublicationKey,
        RoomId, TrackId, TrackKind,
    },
    fabric_node::fabric_owner::worker_media::ShardDataReady,
    track::{SelectionPolicy, Track, TrackFilter},
};

#[cfg(test)]
use crate::track::TrackSelector;

use super::{
    permissions::SubscriptionSelector,
    topology::{NamedTrack, Subscriber, TrackAncestry, named_track},
};

pub(super) type Subscription = Declaration<PublicationKey, Subscriber, ParticipantId, TrackKind>;

pub(super) struct AcceptedOrderedReadiness {
    pub(super) previous: Option<ShardDataReady>,
}

#[derive(Debug, Default)]
pub(super) struct FabricInterests {
    membership: Membership<ProjectRoomKey, PublicationKey, Subscriber, ParticipantId, TrackKind>,
    names: NamedSources<ProjectId, RoomId, ParticipantId, TrackKind, TrackId, PublicationKey>,
    ordered_receivers: HashMap<ConnectionId, HashMap<u64, ShardDataReady>>,
}

impl FabricInterests {
    pub(super) fn publish(&mut self, track: &Track) -> bool {
        let identity = TrackAncestry::from_track(track);
        if !self.membership.publish(
            identity.room_id,
            identity.publication_id,
            identity.publisher,
            identity.kind(),
            track.publication_label(),
        ) {
            return false;
        }
        if let Some(name) = named_track(track) {
            let inserted =
                self.names
                    .insert(identity.room_id.project, name, identity.publication_id);
            debug_assert!(inserted);
        }
        true
    }

    pub(super) fn unpublish(&mut self, track: &Track) {
        self.membership.unpublish(track.id());
        if let Some(name) = named_track(track) {
            let removed = self
                .names
                .remove(track.meta().room.project, name, track.id());
            debug_assert!(removed);
        }
    }

    pub(super) fn named_sources(
        &self,
        project: ProjectId,
        name: NamedTrack,
    ) -> impl Iterator<Item = PublicationKey> + '_ {
        self.names.exact(project, name)
    }

    pub(super) fn select_named<T>(
        &self,
        project: ProjectId,
        name: NamedTrack,
        qualify: impl FnMut(PublicationKey) -> Option<(T, bool, Scope)>,
    ) -> Option<T> {
        source_selection::select(self.named_sources(project, name).filter_map(qualify))
    }

    pub(super) fn scan_named_sources(
        &self,
        project: ProjectId,
        selector: SubscriptionSelector,
        after: Option<NamedTrack>,
        budget: std::num::NonZeroUsize,
        visit: impl FnMut(NamedTrack),
    ) -> Option<NamedTrack> {
        self.names.scan(project, selector, after, budget, visit)
    }

    pub(super) fn matching_sources(
        &self,
        room: ProjectRoomKey,
        selector: &TrackFilter,
    ) -> Vec<PublicationKey> {
        self.membership.matching_sources(room, selector)
    }

    pub(super) fn published_by(
        &self,
        endpoint: EndpointKey,
    ) -> impl Iterator<Item = PublicationKey> + '_ {
        self.membership
            .published_by(endpoint.room, endpoint.participant)
    }

    pub(super) fn remove_subscriber(
        &mut self,
        subscriber: Subscriber,
        affected: impl FnMut(ProjectRoomKey, PublicationKey),
    ) {
        self.membership.withdraw_subscriber(subscriber, affected);
    }

    pub(super) fn record_ordered_receiver(
        &mut self,
        source_room: ProjectRoomKey,
        ready: ShardDataReady,
    ) -> Option<AcceptedOrderedReadiness> {
        if !self.ordered_receiver_is_desired(source_room, ready) {
            return None;
        }
        let receivers = self
            .ordered_receivers
            .entry(ready.receiver.connection)
            .or_default();
        if receivers.get(&ready.reference).is_some_and(|previous| {
            *previous == ready || previous.receiver.branch > ready.receiver.branch
        }) {
            return None;
        }
        Some(AcceptedOrderedReadiness {
            previous: receivers.insert(ready.reference, ready),
        })
    }

    pub(super) fn ordered_receiver_is_desired(
        &self,
        source_room: ProjectRoomKey,
        ready: ShardDataReady,
    ) -> bool {
        self.owned_reference_enabled(
            source_room,
            Subscriber::Connection(ready.receiver.connection),
            ready.reference,
            ready.binding.publication,
        )
    }

    pub(super) fn ordered_receivers(
        &self,
        connection: ConnectionId,
    ) -> impl Iterator<Item = ShardDataReady> + '_ {
        self.ordered_receivers
            .get(&connection)
            .into_iter()
            .flat_map(|by_ref| by_ref.values().copied())
    }

    pub(super) fn withdraw_ordered_receiver(
        &mut self,
        connection: ConnectionId,
        reference: u64,
    ) -> Option<ShardDataReady> {
        let receivers = self.ordered_receivers.get_mut(&connection)?;
        let previous = receivers.remove(&reference);
        if receivers.is_empty() {
            self.ordered_receivers.remove(&connection);
        }
        previous
    }

    pub(super) fn withdraw_ordered_connection(
        &mut self,
        connection: ConnectionId,
    ) -> Vec<ShardDataReady> {
        self.ordered_receivers
            .remove(&connection)
            .into_iter()
            .flat_map(HashMap::into_values)
            .collect()
    }

    pub(super) fn has_local_subscriber(&self, room: ProjectRoomKey) -> bool {
        self.membership.has_declarations(room)
    }

    #[cfg(test)]
    pub(super) fn subscribe(
        &mut self,
        room_id: ProjectRoomKey,
        subscriber: ParticipantId,
        selector: TrackSelector,
        selection: SelectionPolicy,
    ) -> pulsebeam_fabric::interest::InterestId {
        self.membership.declare(
            room_id,
            Subscriber::Joined(EndpointKey {
                room: room_id,
                participant: subscriber,
            }),
            selector.0,
            selection,
        )
    }

    #[cfg(test)]
    pub(super) fn set_owned(
        &mut self,
        room_id: ProjectRoomKey,
        subscriber: ParticipantId,
        reference: u64,
        track: PublicationKey,
        enabled: bool,
    ) -> bool {
        self.set_owned_scoped(
            room_id,
            Subscriber::Joined(EndpointKey {
                room: room_id,
                participant: subscriber,
            }),
            reference,
            track,
            enabled,
        )
    }

    pub(super) fn set_owned_scoped(
        &mut self,
        source_room: ProjectRoomKey,
        subscriber: Subscriber,
        reference: u64,
        track: PublicationKey,
        enabled: bool,
    ) -> bool {
        self.membership.set_exact(
            source_room,
            subscriber,
            reference,
            track,
            if enabled {
                SelectionPolicy::All
            } else {
                SelectionPolicy::Allocated
            },
        )
    }

    pub(super) fn owned_reference_enabled(
        &self,
        room: ProjectRoomKey,
        subscriber: Subscriber,
        reference: u64,
        source: PublicationKey,
    ) -> bool {
        self.membership
            .exact_declaration(room, subscriber, reference)
            .is_some_and(|declaration| {
                declaration.selection == SelectionPolicy::All
                    && declaration.selector == TrackFilter::exact(source)
            })
    }

    pub(super) fn remove_owned(
        &mut self,
        room_id: ProjectRoomKey,
        subscriber: impl Into<Subscriber>,
        reference: u64,
    ) -> Option<Subscription> {
        self.membership
            .withdraw_exact(room_id, subscriber.into(), reference)
    }

    #[cfg(test)]
    pub(super) fn remove_matching(
        &mut self,
        room_id: ProjectRoomKey,
        subscriber: ParticipantId,
        selector: TrackSelector,
    ) -> Option<Subscription> {
        let subscriber = Subscriber::Joined(EndpointKey {
            room: room_id,
            participant: subscriber,
        });
        self.membership
            .withdraw_matching(room_id, subscriber, &selector.0)
    }

    #[cfg(test)]
    pub(super) fn matches(
        &self,
        identity: TrackAncestry,
    ) -> impl Iterator<Item = Subscription> + '_ {
        self.membership.matching(identity.publication_id).cloned()
    }

    #[cfg(test)]
    pub(super) fn candidate_subscribers(
        &self,
        identity: TrackAncestry,
    ) -> impl Iterator<Item = Subscriber> + '_ {
        self.membership.candidates(identity.publication_id)
    }

    pub(super) fn admitted_grantees<T>(
        &self,
        identity: TrackAncestry,
        mut authorize: impl FnMut(Subscriber) -> Option<T>,
    ) -> impl Iterator<Item = (Subscriber, T, bool)> {
        self.membership
            .selections(identity.publication_id)
            .filter_map(move |(subscriber, selected)| {
                Some((subscriber, authorize(subscriber)?, selected))
            })
    }

    pub(super) fn enabled_exact_subscribers(
        &self,
        room: ProjectRoomKey,
        publication: PublicationKey,
    ) -> impl Iterator<Item = ConnectionId> + '_ {
        self.membership
            .exact_declarations(room, publication)
            .filter_map(|subscription| match subscription.subscriber {
                Subscriber::Connection(connection)
                    if subscription.owned_ref.is_some()
                        && subscription.selection == SelectionPolicy::All =>
                {
                    Some(connection)
                }
                _ => None,
            })
    }

    #[cfg(test)]
    pub(super) fn active_subscribers(
        &self,
        identity: TrackAncestry,
    ) -> impl Iterator<Item = Subscriber> + '_ {
        self.membership.active(identity.publication_id)
    }

    pub(super) fn activate(
        &mut self,
        identity: TrackAncestry,
        subscriber: impl Into<Subscriber>,
    ) -> bool {
        let subscriber = subscriber.into();
        if matches!(subscriber, Subscriber::Joined(endpoint) if endpoint.room != identity.room_id) {
            return false;
        }
        self.membership
            .activate(identity.publication_id, subscriber)
    }

    pub(super) fn deactivate(
        &mut self,
        identity: TrackAncestry,
        subscriber: impl Into<Subscriber>,
    ) -> bool {
        self.membership
            .deactivate(identity.publication_id, subscriber.into())
    }
}
