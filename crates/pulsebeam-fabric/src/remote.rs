//! Prepared peer routes. Setup resolves worker placement; lane messages name
//! installed group and binding incarnations, not physical workers.

use std::collections::{HashMap, HashSet, VecDeque};

use pulsebeam_runtime::rt::mesh::MeshRoute;

use super::{
    Binding, Closed, Cursor, Destination, FeedbackSlot, Id, Images, Inbox, LocalFabric,
    PreparedSource, Published, Source, SubscribeError, Subscriber, Subscription, TrySendError,
    enqueue,
};

/// Owned work in a worker's inbound lane. No variant names a physical worker.
#[derive(Debug)]
pub struct Transfer<P, F>(Message<P, F>);

#[derive(Debug)]
enum Message<P, F> {
    Ingress {
        source: Source,
        packet: P,
    },
    Publication {
        source: Source,
        group: Id,
        packet: P,
    },
    Feedback {
        source: Source,
        group: Id,
        subscription: Subscription,
        update: F,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveSubscriberError {
    Closed,
    SourceNotLocal,
    DestinationAlreadyPrepared,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Accepted {
    Ingress(Published),
    Publication(Published),
    Feedback,
}

/// Prepared path from protocol classification to the source owner.
pub struct PreparedIngress<P, F> {
    source: Source,
    route: MeshRoute<Transfer<P, F>>,
}

impl<P, F> PreparedIngress<P, F> {
    pub fn try_send(&self, packet: P) -> Result<(), TrySendError<P>> {
        self.route
            .try_send(Transfer(Message::Ingress {
                source: self.source,
                packet,
            }))
            .map_err(|error| map_error(error, ingress_value))
    }
}

/// Feedback already admitted by the source's previous binding. It does not
/// follow a replacement and must be resolved by its owner.
#[must_use]
pub struct RetiredFeedback<F> {
    pub subscription: Subscription,
    pub updates: VecDeque<F>,
}

pub(super) struct Peer<P, F> {
    source: Source,
    group: Id,
    route: MeshRoute<Transfer<P, F>>,
    subscriptions: HashSet<Subscription>,
}

pub(super) struct Incoming<P, F> {
    group: Id,
    destinations: Vec<Destination>,
    reverse: MeshRoute<Transfer<P, F>>,
}

impl<P, F> Incoming<P, F> {
    pub(super) fn remove(&mut self, subscription: Subscription) {
        self.destinations
            .retain(|dest| dest.subscription != subscription);
    }
}

impl<P, F> LocalFabric<P, F> {
    /// Move one directly attached reader to a peer with no prepared replica
    /// of its sources. Setup must exclusively own both resolvers. Existing
    /// worker lanes and unrelated peer groups do not move or get rebound.
    /// On failure the reader and all its pending work remain local.
    #[allow(
        clippy::expect_used,
        reason = "all bindings and peer capacity are checked before cutover"
    )]
    pub fn move_local_subscriber(
        &mut self,
        subscriber: Subscriber,
        destination: &mut Self,
        route: MeshRoute<Transfer<P, F>>,
        reverse: MeshRoute<Transfer<P, F>>,
    ) -> Result<(), MoveSubscriberError> {
        if !self.subscribers.contains_key(&subscriber) {
            return Err(MoveSubscriberError::Closed);
        }
        if destination.subscribers.contains_key(&subscriber) {
            return Err(MoveSubscriberError::DestinationAlreadyPrepared);
        }
        let mut interests = Vec::new();
        for (&subscription, binding) in &self.bindings {
            if binding.subscriber != subscriber {
                continue;
            }
            if binding.peer_group.is_some()
                || self
                    .sources
                    .get(&binding.source)
                    .is_none_or(|state| state.replica)
            {
                return Err(MoveSubscriberError::SourceNotLocal);
            }
            if destination.sources.contains_key(&binding.source) {
                return Err(MoveSubscriberError::DestinationAlreadyPrepared);
            }
            interests.push((binding.source, subscription));
        }
        let inbox = self
            .subscribers
            .remove(&subscriber)
            .expect("checked subscriber");
        destination.subscribers.insert(subscriber, inbox);
        for (source, subscription) in interests {
            let mut binding = self
                .bindings
                .remove(&subscription)
                .expect("checked binding");
            self.provision_replica(source, destination)
                .expect("fresh receiver");
            let owner = self.sources.get_mut(&source).expect("local source");
            owner
                .destinations
                .retain(|entry| entry.subscription != subscription);
            let replica = destination.sources.get_mut(&source).expect("new replica");
            for position in binding.delivery.iter_mut() {
                let payload = owner.images.release(*position).expect("retained origin");
                *position = replica
                    .images
                    .next_position()
                    .expect("fresh replica positions");
                replica.images.retain(*position, payload, 1);
            }
            replica.destinations.push(Destination {
                subscriber,
                subscription,
            });
            destination.bindings.insert(subscription, binding);
            let retired = self
                .prepare_peer(source, destination, route.clone(), reverse.clone())
                .expect("one remote group replaces one direct destination");
            debug_assert!(retired.is_empty());
        }
        Ok(())
    }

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
            images: Images::new(origin.images.copy),
            feedback: Inbox::default(),
        });
        Ok(())
    }

    /// Install this worker group's publication and reverse-feedback paths.
    /// Setup owns both distinct resolvers. An old envelope never targets the
    /// new group; already admitted feedback stays attached to its binding.
    pub fn prepare_peer(
        &mut self,
        source: Source,
        receiver: &mut Self,
        route: MeshRoute<Transfer<P, F>>,
        reverse: MeshRoute<Transfer<P, F>>,
    ) -> Result<Vec<RetiredFeedback<F>>, SubscribeError> {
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
        let old_index = replica.incoming.as_ref().and_then(|incoming| {
            origin
                .peers
                .iter()
                .position(|peer| peer.group == incoming.group)
        });
        if !replica.destinations.is_empty()
            && old_index.is_none()
            && origin.destinations.len().saturating_add(origin.peers.len()) == origin.limit
        {
            return Err(SubscribeError::DestinationLimit);
        }
        let active: HashSet<_> = replica
            .destinations
            .iter()
            .map(|dest| dest.subscription)
            .collect();
        let mut retired = Vec::new();
        if let Some(index) = old_index {
            let old = origin.peers.swap_remove(index);
            for &subscription in old.subscriptions.difference(&active) {
                if let Some(slot) = self.feedback.remove(&subscription) {
                    origin.feedback.remove(subscription);
                    retired.push(RetiredFeedback {
                        subscription,
                        updates: slot.updates.into_pending(),
                    });
                }
            }
        }
        if active.is_empty() {
            replica.incoming = None;
            return Ok(retired);
        }
        let group = Id::allocate();
        for &subscription in &active {
            #[allow(
                clippy::expect_used,
                reason = "the replica retains a binding for every prepared destination"
            )]
            let binding = receiver
                .bindings
                .get_mut(&subscription)
                .expect("prepared binding");
            binding.peer_group = Some(group);
            let slot = self.feedback.entry(subscription).or_insert_with(|| {
                origin.feedback.install();
                FeedbackSlot {
                    source,
                    peer_group: None,
                    updates: Cursor::new(binding.feedback_capacity.get()),
                }
            });
            slot.peer_group = Some(group);
        }
        origin.peers.push(Peer {
            source,
            group,
            route,
            subscriptions: active,
        });
        replica.incoming = Some(Incoming {
            group,
            destinations: replica.destinations.clone(),
            reverse,
        });
        Ok(retired)
    }

    /// Prepare ingress on the exclusive source owner, not on a receive replica.
    pub fn prepare_ingress(
        &self,
        source: Source,
        route: MeshRoute<Transfer<P, F>>,
    ) -> Result<PreparedIngress<P, F>, Closed> {
        self.sources
            .get(&source)
            .filter(|state| !state.replica)
            .ok_or(Closed)?;
        Ok(PreparedIngress { source, route })
    }

    /// Admit a worker transfer. Classified ingress publishes once at its
    /// source; all other variants terminate at worker-local storage.
    /// A wholly blocked target returns the envelope for retry or resolution.
    pub fn accept_transfer(
        &mut self,
        input: Transfer<P, F>,
    ) -> Result<Accepted, TrySendError<Transfer<P, F>>> {
        match input.0 {
            Message::Ingress { source, packet } => source
                .publish(self, packet)
                .map(Accepted::Ingress)
                .map_err(|error| {
                    map_error(error, |packet| {
                        Transfer(Message::Ingress { source, packet })
                    })
                }),
            Message::Publication {
                source,
                group,
                packet,
            } => {
                let result = self.accept_publication(source, group, packet);
                result.map(Accepted::Publication).map_err(|error| {
                    map_error(error, |packet| {
                        Transfer(Message::Publication {
                            source,
                            group,
                            packet,
                        })
                    })
                })
            }
            Message::Feedback {
                source,
                group,
                subscription,
                update,
            } => {
                let result = self.admit_feedback(source, Some(group), subscription, update);
                result.map(|()| Accepted::Feedback).map_err(|error| {
                    map_error(error, |update| {
                        Transfer(Message::Feedback {
                            source,
                            group,
                            subscription,
                            update,
                        })
                    })
                })
            }
        }
    }

    fn accept_publication(
        &mut self,
        source: Source,
        group: Id,
        packet: P,
    ) -> Result<Published, TrySendError<P>> {
        let Some(replica) = self.sources.get_mut(&source) else {
            return Err(TrySendError::Closed(packet));
        };
        let Some(incoming) = replica
            .incoming
            .as_ref()
            .filter(|incoming| incoming.group == group)
        else {
            return Err(TrySendError::Closed(packet));
        };
        dispatch::<P, F>(
            &mut self.bindings,
            &mut self.subscribers,
            &incoming.destinations,
            &[],
            &mut replica.images,
            packet,
        )
    }

    pub(super) fn admit_feedback(
        &mut self,
        source: Source,
        group: Option<Id>,
        subscription: Subscription,
        update: F,
    ) -> Result<(), TrySendError<F>> {
        let Some(slot) = self
            .feedback
            .get_mut(&subscription)
            .filter(|slot| slot.source == source && slot.peer_group == group)
        else {
            return Err(TrySendError::Closed(update));
        };
        let Some(source) = self.sources.get_mut(&source) else {
            return Err(TrySendError::Closed(update));
        };
        let was_empty = slot.updates.is_empty();
        slot.updates.try_push(update).map_err(TrySendError::Full)?;
        if was_empty {
            source.feedback.ready.push_back(subscription);
        }
        Ok(())
    }

    pub(super) fn send_feedback(
        &self,
        source: Source,
        group: Id,
        subscription: Subscription,
        update: F,
    ) -> Result<(), TrySendError<F>> {
        let Some(incoming) = self
            .sources
            .get(&source)
            .and_then(|source| source.incoming.as_ref())
            .filter(|incoming| incoming.group == group)
        else {
            return Err(TrySendError::Closed(update));
        };
        incoming
            .reverse
            .try_send(Transfer(Message::Feedback {
                source,
                group,
                subscription,
                update,
            }))
            .map_err(|error| map_error(error, feedback_value))
    }
}

#[allow(
    clippy::expect_used,
    reason = "more than one target is installed only with a materializer"
)]
pub(super) fn dispatch<P, F>(
    bindings: &mut HashMap<Subscription, Binding>,
    subscribers: &mut HashMap<Subscriber, Inbox>,
    destinations: &[Destination],
    peers: &[Peer<P, F>],
    images: &mut Images<P>,
    packet: P,
) -> Result<Published, TrySendError<P>> {
    let mut outcome = Published::default();
    let position = images.next_position();
    let mut local = 0usize;
    for dest in destinations {
        let Some(binding) = bindings.get_mut(&dest.subscription) else {
            outcome.closed = outcome.closed.saturating_add(1);
            continue;
        };
        match position {
            Some(position) if !binding.delivery.is_full() => {
                enqueue(binding, subscribers, dest, position);
                local = local.saturating_add(1);
            }
            _ => outcome.saturated = outcome.saturated.saturating_add(1),
        }
    }
    if let Some(position) = position.filter(|_| local != 0) {
        for peer in peers {
            let payload = images.copy.expect("materialize peer transfer")(&packet);
            outcome.record(&send_peer(peer, payload));
        }
        images.retain(position, packet, local);
        outcome.admitted = outcome.admitted.saturating_add(local);
        return Ok(outcome);
    }

    let Some((last, prior)) = peers.split_last() else {
        return if outcome.saturated == 0 {
            Err(TrySendError::Closed(packet))
        } else {
            Err(TrySendError::Full(packet))
        };
    };
    for peer in prior {
        let payload = images.copy.expect("materialize peer transfer")(&packet);
        outcome.record(&send_peer(peer, payload));
    }
    let result = send_peer(last, packet);
    outcome.record(&result);
    if outcome.admitted != 0 {
        return Ok(outcome);
    }
    result.map(|()| outcome).map_err(|error| match error {
        TrySendError::Closed(packet) if outcome.saturated != 0 => TrySendError::Full(packet),
        error => error,
    })
}

fn send_peer<P, F>(peer: &Peer<P, F>, packet: P) -> Result<(), TrySendError<P>> {
    peer.route
        .try_send(Transfer(Message::Publication {
            source: peer.source,
            group: peer.group,
            packet,
        }))
        .map_err(|error| map_error(error, publication_value))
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

// A rejection returns precisely the envelope submitted by this send.
#[allow(
    clippy::unreachable,
    reason = "the transfer was constructed as Publication"
)]
fn publication_value<P, F>(transfer: Transfer<P, F>) -> P {
    let Message::Publication { packet, .. } = transfer.0 else {
        unreachable!()
    };
    packet
}

#[allow(
    clippy::unreachable,
    reason = "the transfer was constructed as Feedback"
)]
fn feedback_value<P, F>(transfer: Transfer<P, F>) -> F {
    let Message::Feedback { update, .. } = transfer.0 else {
        unreachable!()
    };
    update
}

#[allow(
    clippy::unreachable,
    reason = "the transfer was constructed as Ingress"
)]
fn ingress_value<P, F>(transfer: Transfer<P, F>) -> P {
    let Message::Ingress { packet, .. } = transfer.0 else {
        unreachable!()
    };
    packet
}

fn map_error<T, U>(error: TrySendError<T>, map: impl FnOnce(T) -> U) -> TrySendError<U> {
    match error {
        TrySendError::Full(value) => TrySendError::Full(map(value)),
        TrySendError::Closed(value) => TrySendError::Closed(map(value)),
    }
}
