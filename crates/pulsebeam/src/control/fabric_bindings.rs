use std::collections::{BTreeMap, BTreeSet, HashMap};

use pulsebeam_link::NetworkId;

use crate::{
    entity::{ConnectionId, ProjectRoomKey},
    id::ShardId,
    shard_update::{
        PublicationHolder, PublicationSource, ReceiverChange, ReceiverUpdate, WanTransitDemand,
    },
};

use super::{
    fabric_interests::FabricInterests,
    link::{PublisherOrigin, WanIngressDemand},
    topology::{Subscriber, TrackAncestry},
};

pub(super) struct FeedbackDemand {
    pub consumer: ShardId,
    pub publisher: PublisherOrigin,
}

#[derive(Default)]
pub(super) struct PublicationDemandChanges {
    pub local_source: Option<(ProjectRoomKey, PublicationSource)>,
    pub ended_sources: Vec<PublicationSource>,
    pub receiver_demand: Vec<(ShardId, ReceiverUpdate)>,
    pub wan_transit: Vec<(ShardId, WanTransitDemand)>,
    pub ingress: Vec<WanIngressDemand>,
    pub feedback: Vec<FeedbackDemand>,
    pub local_installs: Vec<PublisherOrigin>,
    pub local_ends: Vec<PublisherOrigin>,
    pub mirror_installs: Vec<PublicationHolder>,
    pub mirror_ends: Vec<PublicationHolder>,
}

impl PublicationDemandChanges {
    pub fn affected_shards(&self) -> impl Iterator<Item = ShardId> + '_ {
        self.receiver_demand
            .iter()
            .map(|(shard, _)| *shard)
            .chain(self.wan_transit.iter().map(|(shard, _)| *shard))
            .chain(self.ingress.iter().map(|ingress| ingress.shard))
            .chain(self.feedback.iter().map(|feedback| feedback.consumer))
            .chain(
                self.local_installs
                    .iter()
                    .chain(&self.local_ends)
                    .map(|origin| origin.origin),
            )
            .chain(
                self.mirror_installs
                    .iter()
                    .chain(&self.mirror_ends)
                    .map(|holder| holder.shard),
            )
    }
}

pub(super) struct AdmittedPublication {
    pub room: ProjectRoomKey,
    pub source: PublicationSource,
    pub ingress: Option<NetworkId>,
    pub origin: Option<ShardId>,
    pub feedback: bool,
    pub transit: Option<ShardId>,
}

pub(super) struct AuthorizedGrantee<T> {
    pub connection: ConnectionId,
    pub owner: ShardId,
    pub projection: T,
}

#[derive(Default)]
struct DestinationDemand {
    receivers: BTreeSet<ConnectionId>,
    transit: bool,
}

#[derive(Default)]
struct AdmittedDemand {
    origin: Option<ShardId>,
    ingress: Option<NetworkId>,
    feedback: bool,
    destinations: BTreeMap<ShardId, DestinationDemand>,
}

impl AdmittedDemand {
    fn remote_receivers(&self) -> bool {
        self.destinations.iter().any(|(shard, destination)| {
            Some(*shard) != self.origin && !destination.receivers.is_empty()
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct WanTransitLease {
    pub room: ProjectRoomKey,
    pub source: PublicationSource,
    pub upstream: NetworkId,
}

#[derive(Default)]
pub(super) struct FabricBindings {
    admitted: HashMap<(ProjectRoomKey, PublicationSource), AdmittedDemand>,
    transit: HashMap<WanTransitLease, ShardId>,
}

impl FabricBindings {
    pub fn set_transit(
        &mut self,
        lease: WanTransitLease,
        shard: Option<ShardId>,
        limit: usize,
    ) -> bool {
        match shard {
            Some(shard) => {
                if self.transit.len() >= limit && !self.transit.contains_key(&lease) {
                    return false;
                }
                self.transit.insert(lease, shard) != Some(shard)
            }
            None => self.transit.remove(&lease).is_some(),
        }
    }

    pub fn transit_shard(&self, lease: WanTransitLease) -> Option<ShardId> {
        self.transit.get(&lease).copied()
    }

    pub fn transit_leases(&self) -> impl Iterator<Item = WanTransitLease> + '_ {
        self.transit.keys().copied()
    }

    pub fn reconcile<T>(
        &mut self,
        identity: TrackAncestry,
        publication: AdmittedPublication,
        interests: &FabricInterests,
        authorize: impl FnMut(Subscriber) -> Option<AuthorizedGrantee<T>>,
        changes: &mut PublicationDemandChanges,
    ) -> (bool, HashMap<Subscriber, T>) {
        let AdmittedPublication {
            room,
            source,
            ingress,
            origin,
            feedback,
            transit,
        } = publication;
        let key = (room, source);
        let mut next = AdmittedDemand {
            origin,
            ingress,
            feedback,
            ..Default::default()
        };
        if let Some(origin) = origin {
            next.destinations.entry(origin).or_default();
        }
        let mut candidates = HashMap::new();
        for (subscriber, grantee, receive) in interests.admitted_grantees(identity, authorize) {
            if grantee.connection == source.publisher {
                continue;
            }
            let destination = next.destinations.entry(grantee.owner).or_default();
            if receive {
                destination.receivers.insert(grantee.connection);
            }
            candidates.insert(subscriber, grantee.projection);
        }
        if let Some(shard) = transit {
            next.destinations.entry(shard).or_default().transit = true;
        }
        let previous = self.admitted.remove(&key).unwrap_or_default();
        let published = origin.is_some() && previous.origin != origin;
        Self::emit_changes(room, source, &previous, &next, changes);
        if !next.destinations.is_empty() {
            self.admitted.insert(key, next);
        }
        (published, candidates)
    }

    pub fn worker_destinations(
        &self,
        room: ProjectRoomKey,
        source: PublicationSource,
    ) -> impl Iterator<Item = ShardId> + '_ {
        self.admitted
            .get(&(room, source))
            .into_iter()
            .flat_map(|demand| {
                demand
                    .destinations
                    .iter()
                    .filter_map(|(&owner, destination)| {
                        (demand.origin.is_some_and(|origin| origin != owner)
                            && !destination.receivers.is_empty())
                        .then_some(owner)
                    })
            })
    }

    pub fn withdraw(
        &mut self,
        room: ProjectRoomKey,
        source: PublicationSource,
        changes: &mut PublicationDemandChanges,
    ) -> Option<ShardId> {
        let previous = self.admitted.remove(&(room, source))?;
        if let Some(upstream) = previous.ingress {
            self.transit.remove(&WanTransitLease {
                room,
                source,
                upstream,
            });
        }
        Self::emit_changes(room, source, &previous, &AdmittedDemand::default(), changes);
        previous.origin
    }

    fn emit_changes(
        room: ProjectRoomKey,
        source: PublicationSource,
        previous: &AdmittedDemand,
        next: &AdmittedDemand,
        changes: &mut PublicationDemandChanges,
    ) {
        let shards: BTreeSet<_> = previous
            .destinations
            .keys()
            .chain(next.destinations.keys())
            .copied()
            .collect();
        let previous_remote = previous.remote_receivers();
        let next_remote = next.remote_receivers();
        if let Some(origin) = next.origin.filter(|_| next.feedback) {
            let publisher = PublisherOrigin {
                room,
                source,
                origin,
            };
            let new_endpoint = previous.origin != Some(origin) || !previous.feedback;
            if new_endpoint {
                changes.feedback.push(FeedbackDemand {
                    consumer: origin,
                    publisher,
                });
            }
            for &consumer in next.destinations.keys().filter(|&&shard| shard != origin) {
                if new_endpoint || !previous.destinations.contains_key(&consumer) {
                    changes.feedback.push(FeedbackDemand {
                        consumer,
                        publisher,
                    });
                }
            }
        }
        let empty = DestinationDemand::default();
        for shard in shards {
            let old = previous.destinations.get(&shard);
            let new = next.destinations.get(&shard);
            let before = old.unwrap_or(&empty);
            let after = new.unwrap_or(&empty);
            let was_origin = previous.origin == Some(shard);
            let is_origin = next.origin == Some(shard);
            let was_remote = was_origin && previous_remote;
            let is_remote = is_origin && next_remote;
            let update = ReceiverUpdate {
                source,
                receiver_changes: before
                    .receivers
                    .difference(&after.receivers)
                    .copied()
                    .map(ReceiverChange::Withdraw)
                    .chain(
                        after
                            .receivers
                            .difference(&before.receivers)
                            .copied()
                            .map(ReceiverChange::Install),
                    )
                    .collect(),
                remote_demand_change: (was_remote != is_remote).then_some(is_remote),
            };
            if let Some(peer) = previous
                .ingress
                .filter(|_| previous.ingress != next.ingress)
                && (!before.receivers.is_empty() || before.transit)
            {
                changes.ingress.push(WanIngressDemand {
                    shard,
                    room,
                    source,
                    peer,
                    receivers: false,
                    transit: false,
                    reverse: previous.feedback,
                });
            }
            if let Some(peer) = next.ingress
                && (before.transit != after.transit
                    || !update.receiver_changes.is_empty()
                    || (previous.ingress != next.ingress
                        && (!after.receivers.is_empty() || after.transit)))
            {
                changes.ingress.push(WanIngressDemand {
                    shard,
                    room,
                    source,
                    peer,
                    receivers: !after.receivers.is_empty(),
                    transit: after.transit,
                    reverse: next.feedback,
                });
            }
            if !update.is_empty() {
                changes.receiver_demand.push((shard, update));
            }
            if before.transit != after.transit {
                changes.wan_transit.push((
                    shard,
                    WanTransitDemand {
                        source,
                        enabled: after.transit,
                    },
                ));
            }
            if is_origin && !was_origin {
                changes.local_installs.push(PublisherOrigin {
                    room,
                    source,
                    origin: shard,
                });
            } else if !is_origin && new.is_some() && old.is_none() {
                changes.mirror_installs.push(PublicationHolder {
                    shard,
                    publication: source.publication,
                    publisher: source.publisher,
                });
            }
            if was_origin && !is_origin {
                changes.local_ends.push(PublisherOrigin {
                    room,
                    source,
                    origin: shard,
                });
            } else if old.is_some() && new.is_none() {
                changes.mirror_ends.push(PublicationHolder {
                    shard,
                    publication: source.publication,
                    publisher: source.publisher,
                });
            }
        }
    }

    #[cfg(test)]
    pub fn residence(
        &self,
        room: ProjectRoomKey,
        source: PublicationSource,
        shard: ShardId,
    ) -> Option<Option<ConnectionId>> {
        let demand = self.admitted.get(&(room, source))?;
        demand.destinations.contains_key(&shard).then_some(
            demand
                .origin
                .filter(|&origin| origin == shard)
                .map(|_| source.publisher),
        )
    }

    #[cfg(test)]
    pub fn admits(
        &self,
        room: ProjectRoomKey,
        source: PublicationSource,
        shard: ShardId,
        receiver: ConnectionId,
    ) -> bool {
        self.admitted
            .get(&(room, source))
            .and_then(|demand| demand.destinations.get(&shard))
            .is_some_and(|demand| demand.receivers.contains(&receiver))
    }

    #[cfg(test)]
    pub fn residence_count(&self) -> usize {
        self.admitted
            .values()
            .map(|demand| demand.destinations.len())
            .sum()
    }
}
