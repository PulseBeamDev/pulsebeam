#![forbid(unsafe_code)]

//! Logical publication, delivery and feedback without edge policy.

pub mod interest;
pub mod selector;
pub mod source_selection;

use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroUsize,
    sync::atomic::Ordering,
};

use pulsebeam_runtime::collections::LocalBuffer;
pub use pulsebeam_runtime::collections::TrySendError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Id(u64);

// Identity spans resolver lifetimes. Only installation allocates an ID.
#[allow(
    clippy::disallowed_types,
    reason = "independent setup-only identity allocator"
)]
static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Id {
    #[allow(
        clippy::expect_used,
        reason = "exhausting u64 identities is fatal; never reuse one"
    )]
    fn allocate() -> Self {
        Self(
            NEXT_ID
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                    next.checked_add(1)
                })
                .expect("fabric IDs exhausted"),
        )
    }
}

/// The right to publish and accept feedback for a provisioned source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Source(Id);

/// The reader for a set of independent authorized interests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Subscriber(Id);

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

struct Destination {
    subscriber: Subscriber,
    subscription: Subscription,
}

struct PreparedSource<P> {
    destinations: Vec<Destination>,
    limit: usize,
    copy: Option<fn(&P) -> P>,
    feedback: Inbox,
}

struct Binding<P, F> {
    source: Source,
    subscriber: Subscriber,
    delivery: LocalBuffer<P>,
    feedback: LocalBuffer<F>,
}

/// Values that had been admitted when an exact binding was closed. Its owner
/// chooses how to resolve them; none can migrate to a replacement binding.
#[must_use]
pub struct Retired<P, F> {
    pub delivery: LocalBuffer<P>,
    pub feedback: LocalBuffer<F>,
}

/// Exclusive local distribution state. A handle is an identity, not an
/// address to shared state. Send and receive operate only on this resolver.
pub struct LocalFabric<P, F> {
    sources: HashMap<Source, PreparedSource<P>>,
    subscribers: HashMap<Subscriber, Inbox>,
    bindings: HashMap<Subscription, Binding<P, F>>,
}

impl<P, F> Default for LocalFabric<P, F> {
    fn default() -> Self {
        Self {
            sources: HashMap::new(),
            subscribers: HashMap::new(),
            bindings: HashMap::new(),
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
                limit: limit.get(),
                copy,
                feedback: Inbox::default(),
            },
        );
        source
    }

    pub fn provision_subscriber(&mut self) -> Subscriber {
        let subscriber = Subscriber(Id::allocate());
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
        if source.destinations.len() == source.limit {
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
                delivery: LocalBuffer::new(interest.delivery_capacity),
                feedback: LocalBuffer::new(interest.feedback_capacity),
            },
        );
        source.destinations.push(Destination {
            subscriber: *self,
            subscription,
        });
        source.feedback.install();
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
        let inbox = local.subscribers.get_mut(self).ok_or(Closed)?;
        let Some(subscription) = inbox.ready.pop_front() else {
            return Ok(None);
        };
        let binding = local.bindings.get_mut(&subscription).ok_or(Closed)?;
        let payload = binding.delivery.pop().ok_or(Closed)?;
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
    /// Visit only this source's installed destinations. With no installed path
    /// return the original value as closed. Admission is not consumer or TX
    /// completion.
    #[allow(
        clippy::expect_used,
        reason = "an installed route and its capacity are exclusive to the same driver"
    )]
    pub fn publish<P, F>(
        &self,
        local: &mut LocalFabric<P, F>,
        packet: P,
    ) -> Result<Published, TrySendError<P>> {
        let Some(source) = local.sources.get(self) else {
            return Err(TrySendError::Closed(packet));
        };
        if source.destinations.is_empty() {
            return Err(TrySendError::Closed(packet));
        }
        let mut outcome = Published::default();
        let mut last = None;
        for dest in &source.destinations {
            let binding = local
                .bindings
                .get(&dest.subscription)
                .expect("installed destination");
            if binding.delivery.is_full() {
                outcome.saturated = outcome.saturated.saturating_add(1);
            } else {
                outcome.admitted = outcome.admitted.saturating_add(1);
                if let Some(previous) = last.replace(dest) {
                    let copy = source.copy.expect("fanout replication provisioned");
                    enqueue(
                        &mut local.bindings,
                        &mut local.subscribers,
                        previous,
                        copy(&packet),
                    );
                }
            }
        }
        let Some(last) = last else {
            return Err(TrySendError::Full(packet));
        };
        enqueue(&mut local.bindings, &mut local.subscribers, last, packet);
        Ok(outcome)
    }

    pub fn try_feedback<P, F>(
        &self,
        local: &mut LocalFabric<P, F>,
    ) -> Result<Option<Feedback<F>>, Closed> {
        let inbox = &mut local.sources.get_mut(self).ok_or(Closed)?.feedback;
        let Some(subscription) = inbox.ready.pop_front() else {
            return Ok(None);
        };
        let binding = local.bindings.get_mut(&subscription).ok_or(Closed)?;
        let update = binding.feedback.pop().ok_or(Closed)?;
        if !binding.feedback.is_empty() {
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
fn enqueue<P, F>(
    bindings: &mut HashMap<Subscription, Binding<P, F>>,
    subscribers: &mut HashMap<Subscriber, Inbox>,
    dest: &Destination,
    packet: P,
) {
    let delivery = &mut bindings
        .get_mut(&dest.subscription)
        .expect("installed destination")
        .delivery;
    let was_empty = delivery.is_empty();
    assert!(
        delivery.try_push(packet).is_ok(),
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
        let Some(binding) = local.bindings.get_mut(self) else {
            return Err(TrySendError::Closed(update));
        };
        let Some(source) = local.sources.get_mut(&binding.source) else {
            return Err(TrySendError::Closed(update));
        };
        let was_empty = binding.feedback.is_empty();
        binding.feedback.try_push(update)?;
        if was_empty {
            source.feedback.ready.push_back(*self);
        }
        Ok(())
    }

    pub fn close<P, F>(&self, local: &mut LocalFabric<P, F>) -> Option<Retired<P, F>> {
        let binding = local.bindings.remove(self)?;
        if let Some(source) = local.sources.get_mut(&binding.source) {
            source
                .destinations
                .retain(|dest| dest.subscription != *self);
            source.feedback.remove(*self);
        }
        if let Some(inbox) = local.subscribers.get_mut(&binding.subscriber) {
            inbox.remove(*self);
        }
        Some(Retired {
            delivery: binding.delivery,
            feedback: binding.feedback,
        })
    }
}
