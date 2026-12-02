//! Prepared peer routes. Setup resolves worker placement; lane messages name
//! installed group and binding incarnations, not physical workers.

use std::collections::{HashMap, HashSet};

use pulsebeam_runtime::{collections::LocalBuffer, rt::mesh::MeshRoute};

use super::{
    Binding, Destination, FeedbackSlot, Id, Inbox, LocalFabric, PreparedSource, Published, Source,
    SubscribeError, Subscriber, Subscription, TrySendError, enqueue,
};

/// Owned value in transit to an installed group or exact feedback binding.
#[derive(Debug)]
pub struct Transfer<P, F>(Message<P, F>);

#[derive(Debug)]
enum Message<P, F> {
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

#[derive(Debug, PartialEq, Eq)]
pub enum Accepted {
    Publication(Published),
    Feedback,
}

/// Feedback already admitted by the source's previous binding. It does not
/// follow a replacement and must be resolved by its owner.
#[must_use]
pub struct RetiredFeedback<F> {
    pub subscription: Subscription,
    pub updates: LocalBuffer<F>,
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
                        updates: slot.updates,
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
                    updates: LocalBuffer::new(binding.feedback_capacity),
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

    /// Admit to worker-local storage without relaying. A wholly blocked
    /// recipient returns the envelope so the driver can retry or resolve it.
    pub fn accept_transfer(
        &mut self,
        input: Transfer<P, F>,
    ) -> Result<Accepted, TrySendError<Transfer<P, F>>> {
        match input.0 {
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
        let Some(replica) = self.sources.get(&source) else {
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
            replica.copy,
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
        slot.updates.try_push(update)?;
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

pub(super) fn dispatch<P, F>(
    bindings: &mut HashMap<Subscription, Binding<P>>,
    subscribers: &mut HashMap<Subscriber, Inbox>,
    destinations: &[Destination],
    peers: &[Peer<P, F>],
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

enum Target<'a, P, F> {
    Local(&'a Destination),
    Peer(&'a Peer<P, F>),
}

fn send<P, F>(
    bindings: &mut HashMap<Subscription, Binding<P>>,
    subscribers: &mut HashMap<Subscriber, Inbox>,
    target: Target<'_, P, F>,
    packet: P,
) -> Result<(), TrySendError<P>> {
    match target {
        Target::Local(dest) => {
            enqueue(bindings, subscribers, dest, packet);
            Ok(())
        }
        Target::Peer(peer) => peer
            .route
            .try_send(Transfer(Message::Publication {
                source: peer.source,
                group: peer.group,
                packet,
            }))
            .map_err(|error| map_error(error, publication_value)),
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

fn map_error<T, U>(error: TrySendError<T>, map: impl FnOnce(T) -> U) -> TrySendError<U> {
    match error {
        TrySendError::Full(value) => TrySendError::Full(map(value)),
        TrySendError::Closed(value) => TrySendError::Closed(map(value)),
    }
}
