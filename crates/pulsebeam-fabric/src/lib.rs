#![forbid(unsafe_code)]

//! Logical publication, delivery and feedback without edge policy.

pub mod declarations;
pub mod distribution;
pub mod interest;
pub mod media;
pub mod mesh;
pub mod query;
pub mod regional;
mod remote;
pub mod selector;
pub mod source_selection;
pub mod wan;

use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroUsize,
};

use distribution::{Cursor, Id, Retained};

pub use pulsebeam_runtime::collections::TrySendError;
pub use remote::{Accepted, MoveSubscriberError, PreparedIngress, RetiredFeedback, Transfer};

/// The right to publish and accept feedback for a provisioned source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Source(Id);

pub use distribution::Subscriber;

/// The right to send feedback or retire one exact installed binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Subscription(Id);

/// The edge authorizes an exact source for one subscriber and supplies limits.
/// This token does not confer publish or read rights.
pub struct AuthorizedInterest {
    source: Source,
    subscriber: Subscriber,
    delivery_capacity: NonZeroUsize,
    feedback_capacity: NonZeroUsize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscribeError {
    Closed,
    AlreadyBound,
    DestinationLimit,
    WrongSubscriber,
}

/// The outcome of local admission, not delivery or TX. A best-effort source
/// explicitly resolves saturated destinations without retaining their copy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Published {
    pub admitted: usize,
    pub saturated: usize,
    pub closed: usize,
}

/// This resolver has no installed state for the handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Closed;

#[derive(Debug, PartialEq, Eq)]
pub struct Delivery<P> {
    pub subscription: Subscription,
    pub payload: P,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Feedback<F> {
    pub subscription: Subscription,
    pub update: F,
}

#[derive(Default)]
struct Inbox {
    ready: VecDeque<Subscription>,
    installed: usize,
}

impl Inbox {
    fn install(&mut self) {
        // Each installed binding can contribute at most one ready entry.
        self.installed = self.installed.saturating_add(1);
        self.ready
            .reserve(self.installed.saturating_sub(self.ready.len()));
    }

    fn remove(&mut self, subscription: Subscription) {
        self.ready.retain(|&ready| ready != subscription);
        self.installed = self.installed.saturating_sub(1);
    }
}

#[derive(Clone, Copy)]
struct Destination {
    subscriber: Subscriber,
    subscription: Subscription,
}

struct PreparedSource<P, F> {
    destinations: Vec<Destination>,
    peers: Vec<remote::Peer<P, F>>,
    incoming: Option<remote::Incoming<P, F>>,
    replica: bool,
    limit: usize,
    images: Images<P>,
    feedback: Inbox,
}

struct Image<P> {
    payload: P,
    readers: usize,
}

struct Images<P> {
    records: Retained<Image<P>>,
    next: u64,
    copy: Option<fn(&P) -> P>,
}

impl<P> Images<P> {
    fn new(copy: Option<fn(&P) -> P>) -> Self {
        Self {
            records: Retained::default(),
            next: 0,
            copy,
        }
    }

    fn next_position(&self) -> Option<u64> {
        (self.next != u64::MAX).then_some(self.next)
    }

    fn retain(&mut self, position: u64, payload: P, readers: usize) {
        debug_assert_eq!(position, self.next);
        debug_assert!(readers > 0);
        self.next = position.saturating_add(1);
        self.records.insert(position, Image { payload, readers });
    }

    fn get(&self, position: u64) -> Option<&P> {
        Some(&self.records.get(&position)?.payload)
    }

    fn release(&mut self, position: u64) -> Option<P> {
        let image = self.records.get_mut(&position)?;
        if image.readers == 1 {
            return self.records.take(&position).map(|image| image.payload);
        }
        let payload = (self.copy?)(&image.payload);
        image.readers = image.readers.saturating_sub(1);
        Some(payload)
    }
}

struct Binding {
    source: Source,
    subscriber: Subscriber,
    delivery: Cursor<u64>,
    feedback_capacity: NonZeroUsize,
    peer_group: Option<Id>,
}

struct FeedbackSlot<F> {
    source: Source,
    peer_group: Option<Id>,
    updates: Cursor<F>,
}

/// Values that had been admitted when an exact binding was closed. Its owner
/// chooses how to resolve them; none can migrate to a replacement binding.
#[must_use]
pub struct Retired<P, F> {
    pub delivery: VecDeque<P>,
    /// Remote feedback already admitted at the source is resolved there when
    /// the peer group is replaced.
    pub feedback: Option<VecDeque<F>>,
}

/// Exclusive local distribution state. A handle is an identity, not an
/// address to shared state. Send and receive operate only on this resolver.
pub struct LocalFabric<P, F> {
    sources: HashMap<Source, PreparedSource<P, F>>,
    subscribers: HashMap<Subscriber, Inbox>,
    bindings: HashMap<Subscription, Binding>,
    feedback: HashMap<Subscription, FeedbackSlot<F>>,
}

impl<P, F> Default for LocalFabric<P, F> {
    fn default() -> Self {
        Self {
            sources: HashMap::new(),
            subscribers: HashMap::new(),
            bindings: HashMap::new(),
            feedback: HashMap::new(),
        }
    }
}

impl<P, F> LocalFabric<P, F> {
    /// A single destination; no payload replication is required.
    pub fn provision_source(&mut self) -> Source {
        self.provision(NonZeroUsize::MIN, None)
    }

    /// Prepare a bounded group with caller-defined replication. If any copy
    /// is admitted, a full destination is reported as saturated and does not
    /// stall the others. When all are full, publish returns the original value.
    pub fn provision_best_effort_source(
        &mut self,
        limit: NonZeroUsize,
        copy: fn(&P) -> P,
    ) -> Source {
        self.provision(limit, Some(copy))
    }

    fn provision(&mut self, limit: NonZeroUsize, copy: Option<fn(&P) -> P>) -> Source {
        let source = Source(Id::allocate());
        self.sources.insert(
            source,
            PreparedSource {
                destinations: Vec::new(),
                peers: Vec::new(),
                incoming: None,
                replica: false,
                limit: limit.get(),
                images: Images::new(copy),
                feedback: Inbox::default(),
            },
        );
        source
    }

    pub fn provision_subscriber(&mut self) -> Subscriber {
        let subscriber = Subscriber::allocate();
        self.subscribers.insert(subscriber, Inbox::default());
        subscriber
    }

    /// Provision an interest after the edge has checked rights and limits.
    pub fn authorize_interest(
        &self,
        source: Source,
        subscriber: Subscriber,
        delivery_capacity: NonZeroUsize,
        feedback_capacity: NonZeroUsize,
    ) -> Result<AuthorizedInterest, Closed> {
        if !self.sources.contains_key(&source) || !self.subscribers.contains_key(&subscriber) {
            return Err(Closed);
        }
        Ok(AuthorizedInterest {
            source,
            subscriber,
            delivery_capacity,
            feedback_capacity,
        })
    }
}

impl Subscriber {
    /// Install authorized interest on this reader. The returned handle is for
    /// exact-binding feedback and lifecycle only.
    pub fn subscribe<P, F>(
        &self,
        local: &mut LocalFabric<P, F>,
        interest: AuthorizedInterest,
    ) -> Result<Subscription, SubscribeError> {
        if interest.subscriber != *self {
            return Err(SubscribeError::WrongSubscriber);
        }
        let source = local
            .sources
            .get_mut(&interest.source)
            .ok_or(SubscribeError::Closed)?;
        if source
            .destinations
            .iter()
            .any(|dest| dest.subscriber == *self)
        {
            return Err(SubscribeError::AlreadyBound);
        }
        if source.destinations.len().saturating_add(source.peers.len()) == source.limit {
            return Err(SubscribeError::DestinationLimit);
        }
        let inbox = local
            .subscribers
            .get_mut(self)
            .ok_or(SubscribeError::Closed)?;
        let subscription = Subscription(Id::allocate());
        inbox.install();
        local.bindings.insert(
            subscription,
            Binding {
                source: interest.source,
                subscriber: *self,
                delivery: Cursor::new(interest.delivery_capacity.get()),
                feedback_capacity: interest.feedback_capacity,
                peer_group: None,
            },
        );
        source.destinations.push(Destination {
            subscriber: *self,
            subscription,
        });
        if !source.replica {
            source.feedback.install();
            local.feedback.insert(
                subscription,
                FeedbackSlot {
                    source: interest.source,
                    peer_group: None,
                    updates: Cursor::new(interest.feedback_capacity.get()),
                },
            );
        }
        Ok(subscription)
    }

    /// Report whether the reader can take a delivery without consuming it or
    /// changing the position of any ready binding.
    pub fn is_readable<P, F>(&self, local: &LocalFabric<P, F>) -> Result<bool, Closed> {
        Ok(!local.subscribers.get(self).ok_or(Closed)?.ready.is_empty())
    }

    /// Take one owned delivery when the consumer has room to retain it. Visit
    /// just the next ready binding; a still-ready binding goes to the tail.
    pub fn try_recv<P, F>(
        &self,
        local: &mut LocalFabric<P, F>,
    ) -> Result<Option<Delivery<P>>, Closed> {
        self.try_recv_if(local, |_| true)
    }

    /// Keep the exact head when the consumer cannot accept it.
    pub fn try_recv_if<P, F>(
        &self,
        local: &mut LocalFabric<P, F>,
        accept: impl FnOnce(&P) -> bool,
    ) -> Result<Option<Delivery<P>>, Closed> {
        let inbox = local.subscribers.get_mut(self).ok_or(Closed)?;
        let Some(&subscription) = inbox.ready.front() else {
            return Ok(None);
        };
        let binding = local.bindings.get_mut(&subscription).ok_or(Closed)?;
        let (receipt, &position) = binding.delivery.peek().ok_or(Closed)?;
        let images = &mut local.sources.get_mut(&binding.source).ok_or(Closed)?.images;
        let accepted = accept(images.get(position).ok_or(Closed)?);
        inbox.ready.pop_front();
        if !accepted {
            inbox.ready.push_back(subscription);
            return Ok(None);
        }
        let payload = images.release(position).ok_or(Closed)?;
        binding.delivery.settle(receipt).ok_or(Closed)?;
        if !binding.delivery.is_empty() {
            inbox.ready.push_back(subscription);
        }
        Ok(Some(Delivery {
            subscription,
            payload,
        }))
    }
}

impl Source {
    /// Admit a packet to its prepared local destinations and peer groups.
    /// Mesh admission means one worker transfer, never remote delivery or TX.
    pub fn publish<P, F>(
        &self,
        local: &mut LocalFabric<P, F>,
        packet: P,
    ) -> Result<Published, TrySendError<P>> {
        let Some(source) = local.sources.get_mut(self).filter(|source| !source.replica) else {
            return Err(TrySendError::Closed(packet));
        };
        remote::dispatch(
            &mut local.bindings,
            &mut local.subscribers,
            &source.destinations,
            &source.peers,
            &mut source.images,
            packet,
        )
    }

    pub fn try_feedback<P, F>(
        &self,
        local: &mut LocalFabric<P, F>,
    ) -> Result<Option<Feedback<F>>, Closed> {
        let inbox = &mut local.sources.get_mut(self).ok_or(Closed)?.feedback;
        let Some(subscription) = inbox.ready.pop_front() else {
            return Ok(None);
        };
        let slot = local.feedback.get_mut(&subscription).ok_or(Closed)?;
        let update = slot.updates.pop_front().ok_or(Closed)?;
        if !slot.updates.is_empty() {
            inbox.ready.push_back(subscription);
        }
        Ok(Some(Feedback {
            subscription,
            update,
        }))
    }
}

#[allow(
    clippy::expect_used,
    reason = "the prepared destination and buffer were just checked under exclusive ownership"
)]
fn enqueue(
    binding: &mut Binding,
    subscribers: &mut HashMap<Subscriber, Inbox>,
    dest: &Destination,
    position: u64,
) {
    let delivery = &mut binding.delivery;
    let was_empty = delivery.is_empty();
    assert!(
        delivery.try_push(position).is_ok(),
        "reserved delivery capacity"
    );
    if was_empty {
        subscribers
            .get_mut(&dest.subscriber)
            .expect("installed subscriber")
            .ready
            .push_back(dest.subscription);
    }
}

impl Subscription {
    /// Submit a typed update to the exact binding, even before delivery.
    pub fn feedback<P, F>(
        &self,
        local: &mut LocalFabric<P, F>,
        update: F,
    ) -> Result<(), TrySendError<F>> {
        let Some(binding) = local.bindings.get(self) else {
            return Err(TrySendError::Closed(update));
        };
        if let Some(group) = binding.peer_group {
            return local.send_feedback(binding.source, group, *self, update);
        }
        local.admit_feedback(binding.source, None, *self, update)
    }

    pub fn close<P, F>(&self, local: &mut LocalFabric<P, F>) -> Option<Retired<P, F>> {
        let binding = local.bindings.remove(self)?;
        let mut delivery = VecDeque::new();
        if let Some(source) = local.sources.get_mut(&binding.source) {
            delivery.extend(
                binding
                    .delivery
                    .into_pending()
                    .into_iter()
                    .filter_map(|position| source.images.release(position)),
            );
            source
                .destinations
                .retain(|dest| dest.subscription != *self);
            if let Some(incoming) = &mut source.incoming {
                incoming.remove(*self);
            }
            if !source.replica {
                source.feedback.remove(*self);
            }
        }
        if let Some(inbox) = local.subscribers.get_mut(&binding.subscriber) {
            inbox.remove(*self);
        }
        Some(Retired {
            delivery,
            feedback: local
                .feedback
                .remove(self)
                .map(|slot| slot.updates.into_pending()),
        })
    }
}
