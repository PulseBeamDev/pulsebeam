//! Prepared publication routes. Only setup resolves worker placement; lane
//! messages name an installed group incarnation, not a physical worker.

use std::collections::HashMap;

use pulsebeam_runtime::rt::mesh::MeshRoute;

use super::{
    Binding, Destination, Id, Inbox, LocalFabric, PreparedSource, Published, Source,
    SubscribeError, Subscriber, Subscription, TrySendError, enqueue,
};

/// Owned, immutable publication in transit to an installed peer group.
#[derive(Debug)]
pub struct Publication<P> {
    source: Source,
    group: Id,
    packet: P,
}

pub(super) struct Peer<P> {
    source: Source,
    group: Id,
    route: MeshRoute<Publication<P>>,
}

pub(super) struct Incoming {
    group: Id,
    destinations: Vec<Destination>,
}

impl Incoming {
    pub(super) fn remove(&mut self, subscription: Subscription) {
        self.destinations
            .retain(|dest| dest.subscription != subscription);
    }
}

impl<P, F> LocalFabric<P, F> {
    /// Set up a receive-only source incarnation on an exclusive peer. The
    /// existing subscriber API installs authorized interests on this replica.
    pub fn provision_replica(
        &self,
        source: Source,
        receiver: &mut Self,
    ) -> Result<(), SubscribeError> {
        let origin = self
            .sources
            .get(&source)
            .filter(|origin| !origin.replica)
            .ok_or(SubscribeError::Closed)?;
        let std::collections::hash_map::Entry::Vacant(entry) = receiver.sources.entry(source)
        else {
            return Err(SubscribeError::AlreadyBound);
        };
        entry.insert(PreparedSource {
            destinations: Vec::new(),
            peers: Vec::new(),
            replica: true,
            incoming: None,
            limit: origin.limit,
            copy: origin.copy,
            feedback: Inbox::default(),
        });
        Ok(())
    }

    /// Activate the replica's current destinations as one worker group.
    /// Replacing the group rejects transit from the previous incarnation.
    /// Setup owns both distinct resolver states; no send shares either state.
    pub fn prepare_peer(
        &mut self,
        source: Source,
        receiver: &mut Self,
        route: MeshRoute<Publication<P>>,
    ) -> Result<(), SubscribeError> {
        let origin = self
            .sources
            .get_mut(&source)
            .filter(|origin| !origin.replica)
            .ok_or(SubscribeError::Closed)?;
        let replica = receiver
            .sources
            .get_mut(&source)
            .filter(|replica| replica.replica)
            .ok_or(SubscribeError::Closed)?;
        let old_group = replica.incoming.as_ref().map(|incoming| incoming.group);
        if replica.destinations.is_empty() {
            origin.peers.retain(|peer| Some(peer.group) != old_group);
            replica.incoming = None;
            return Ok(());
        }
        let group = Id::allocate();
        if let Some(old) = origin
            .peers
            .iter_mut()
            .find(|peer| Some(peer.group) == old_group)
        {
            *old = Peer {
                source,
                group,
                route,
            };
        } else {
            if origin.destinations.len().saturating_add(origin.peers.len()) == origin.limit {
                return Err(SubscribeError::DestinationLimit);
            }
            origin.peers.push(Peer {
                source,
                group,
                route,
            });
        }
        replica.incoming = Some(Incoming {
            group,
            destinations: replica.destinations.clone(),
        });
        Ok(())
    }

    /// Admit a received publication directly to destination-local storage.
    /// A wholly blocked group returns the owned envelope; no relay is attempted.
    pub fn accept_publication(
        &mut self,
        input: Publication<P>,
    ) -> Result<Published, TrySendError<Publication<P>>> {
        let Some(replica) = self.sources.get(&input.source) else {
            return Err(TrySendError::Closed(input));
        };
        let Some(incoming) = replica
            .incoming
            .as_ref()
            .filter(|group| group.group == input.group)
        else {
            return Err(TrySendError::Closed(input));
        };
        let Publication {
            source,
            group,
            packet,
        } = input;
        dispatch(
            &mut self.bindings,
            &mut self.subscribers,
            &incoming.destinations,
            &[],
            replica.copy,
            packet,
        )
        .map_err(|error| {
            map_error(error, |packet| Publication {
                source,
                group,
                packet,
            })
        })
    }
}

pub(super) fn dispatch<P, F>(
    bindings: &mut HashMap<Subscription, Binding<P, F>>,
    subscribers: &mut HashMap<Subscriber, Inbox>,
    destinations: &[Destination],
    peers: &[Peer<P>],
    copy: Option<fn(&P) -> P>,
    packet: P,
) -> Result<Published, TrySendError<P>> {
    let mut outcome = Published::default();
    let mut last = None;
    for target in destinations
        .iter()
        .map(Target::Local)
        .chain(peers.iter().map(Target::Peer))
    {
        if let Target::Local(dest) = &target {
            let Some(binding) = bindings.get(&dest.subscription) else {
                outcome.closed = outcome.closed.saturating_add(1);
                continue;
            };
            if binding.delivery.is_full() {
                outcome.saturated = outcome.saturated.saturating_add(1);
                continue;
            }
        }
        if let Some(previous) = last.replace(target) {
            #[allow(
                clippy::expect_used,
                reason = "only a replication-enabled source can install two targets"
            )]
            let replica = copy.expect("fanout replication provisioned")(&packet);
            outcome.record(&send(bindings, subscribers, previous, replica));
        }
    }
    let Some(last) = last else {
        return if outcome.saturated == 0 {
            Err(TrySendError::Closed(packet))
        } else {
            Err(TrySendError::Full(packet))
        };
    };
    let result = send(bindings, subscribers, last, packet);
    outcome.record(&result);
    if outcome.admitted != 0 {
        return Ok(outcome);
    }
    result.map(|()| outcome).map_err(|error| match error {
        TrySendError::Closed(packet) if outcome.saturated != 0 => TrySendError::Full(packet),
        error => error,
    })
}

enum Target<'a, P> {
    Local(&'a Destination),
    Peer(&'a Peer<P>),
}

fn send<P, F>(
    bindings: &mut HashMap<Subscription, Binding<P, F>>,
    subscribers: &mut HashMap<Subscriber, Inbox>,
    target: Target<'_, P>,
    packet: P,
) -> Result<(), TrySendError<P>> {
    match target {
        Target::Local(dest) => {
            enqueue(bindings, subscribers, dest, packet);
            Ok(())
        }
        Target::Peer(peer) => peer
            .route
            .try_send(Publication {
                source: peer.source,
                group: peer.group,
                packet,
            })
            .map_err(|error| map_error(error, |input| input.packet)),
    }
}

impl Published {
    fn record<T>(&mut self, result: &Result<(), TrySendError<T>>) {
        let count = match result {
            Ok(()) => &mut self.admitted,
            Err(TrySendError::Full(_)) => &mut self.saturated,
            Err(TrySendError::Closed(_)) => &mut self.closed,
        };
        *count = count.saturating_add(1);
    }
}

fn map_error<T, U>(error: TrySendError<T>, map: impl FnOnce(T) -> U) -> TrySendError<U> {
    match error {
        TrySendError::Full(value) => TrySendError::Full(map(value)),
        TrySendError::Closed(value) => TrySendError::Closed(map(value)),
    }
}
