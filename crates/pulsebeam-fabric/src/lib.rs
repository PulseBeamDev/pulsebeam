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

/// The edge authorizes an exact source and its capacity before provisioning.
/// This token does not confer publish or read rights.
pub struct AuthorizedInterest {
    source: Source,
    delivery_capacity: NonZeroUsize,
    feedback_capacity: NonZeroUsize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscribeError {
    Closed,
    AlreadyBound,
}

/// This resolver has no installed state for the handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Closed;

#[derive(Debug, PartialEq, Eq)]
pub struct Delivery<P> {
    pub subscription: Subscription,
    pub payload: P,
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
    paths: HashMap<Source, Option<Subscription>>,
    subscribers: HashMap<Subscriber, Inbox>,
    bindings: HashMap<Subscription, Binding<P, F>>,
}

impl<P, F> Default for LocalFabric<P, F> {
    fn default() -> Self {
        Self {
            paths: HashMap::new(),
            subscribers: HashMap::new(),
            bindings: HashMap::new(),
        }
    }
}

impl<P, F> LocalFabric<P, F> {
    pub fn provision_source(&mut self) -> Source {
        let source = Source(Id::allocate());
        self.paths.insert(source, None);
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
        delivery_capacity: NonZeroUsize,
        feedback_capacity: NonZeroUsize,
    ) -> Result<AuthorizedInterest, Closed> {
        if !self.paths.contains_key(&source) {
            return Err(Closed);
        }
        Ok(AuthorizedInterest {
            source,
            delivery_capacity,
            feedback_capacity,
        })
    }

    fn target(&self, source: Source) -> Option<Subscription> {
        self.paths.get(&source).copied().flatten()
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
        let path = local
            .paths
            .get_mut(&interest.source)
            .ok_or(SubscribeError::Closed)?;
        if path.is_some() {
            return Err(SubscribeError::AlreadyBound);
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
        *path = Some(subscription);
        Ok(subscription)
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
    /// Accept into the installed path, not the consumer or TX. No path here
    /// returns the original value as closed.
    pub fn publish<P, F>(
        &self,
        local: &mut LocalFabric<P, F>,
        packet: P,
    ) -> Result<(), TrySendError<P>> {
        let Some(subscription) = local.target(*self) else {
            return Err(TrySendError::Closed(packet));
        };
        let Some(binding) = local.bindings.get_mut(&subscription) else {
            return Err(TrySendError::Closed(packet));
        };
        let Some(inbox) = local.subscribers.get_mut(&binding.subscriber) else {
            return Err(TrySendError::Closed(packet));
        };
        let was_empty = binding.delivery.is_empty();
        binding.delivery.try_push(packet)?;
        if was_empty {
            inbox.ready.push_back(subscription);
        }
        Ok(())
    }

    pub fn try_feedback<P, F>(&self, local: &mut LocalFabric<P, F>) -> Result<Option<F>, Closed> {
        let subscription = local.target(*self).ok_or(Closed)?;
        Ok(local
            .bindings
            .get_mut(&subscription)
            .ok_or(Closed)?
            .feedback
            .pop())
    }
}

impl Subscription {
    /// Submit a typed update to the exact binding, even before delivery.
    pub fn feedback<P, F>(
        &self,
        local: &mut LocalFabric<P, F>,
        update: F,
    ) -> Result<(), TrySendError<F>> {
        match local.bindings.get_mut(self) {
            Some(binding) => binding.feedback.try_push(update),
            None => Err(TrySendError::Closed(update)),
        }
    }

    pub fn close<P, F>(&self, local: &mut LocalFabric<P, F>) -> Option<Retired<P, F>> {
        let binding = local.bindings.remove(self)?;
        if let Some(path) = local.paths.get_mut(&binding.source) {
            *path = None;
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
