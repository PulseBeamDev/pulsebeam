#![forbid(unsafe_code)]

//! Logical publication, delivery and feedback without edge policy.

pub mod interest;
pub mod selector;
pub mod source_selection;

use std::{collections::HashMap, num::NonZeroUsize, sync::atomic::Ordering};

use pulsebeam_runtime::collections::LocalBuffer;
pub use pulsebeam_runtime::collections::TrySendError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct BindingId(u64);

// Identity spans resolver lifetimes. Only installation allocates an ID.
#[allow(
    clippy::disallowed_types,
    reason = "independent setup-only identity allocator"
)]
static NEXT_BINDING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl BindingId {
    #[allow(
        clippy::expect_used,
        reason = "exhausting u64 identities is fatal; never reuse one"
    )]
    fn allocate() -> Self {
        Self(
            NEXT_BINDING
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                    next.checked_add(1)
                })
                .expect("fabric binding IDs exhausted"),
        )
    }
}

/// The right to publish and accept feedback for a provisioned source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Source(BindingId);

/// The right to receive and return feedback on one exact installed binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subscription(BindingId);

/// This resolver has no installed binding for the handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Closed;

struct Binding<P, F> {
    delivery: LocalBuffer<P>,
    feedback: LocalBuffer<F>,
}

/// Exclusive local distribution state. A handle is an identity, not an
/// address to shared state. Send and receive operate only on this resolver.
pub struct LocalFabric<P, F> {
    bindings: HashMap<BindingId, Binding<P, F>>,
}

impl<P, F> Default for LocalFabric<P, F> {
    fn default() -> Self {
        Self {
            bindings: HashMap::new(),
        }
    }
}

impl<P, F> LocalFabric<P, F> {
    /// Install one exact local delivery path with independent capacity in both
    /// directions. The caller supplies authority before provisioning handles.
    pub fn install(
        &mut self,
        delivery_capacity: NonZeroUsize,
        feedback_capacity: NonZeroUsize,
    ) -> (Source, Subscription) {
        let id = BindingId::allocate();
        self.bindings.insert(
            id,
            Binding {
                delivery: LocalBuffer::new(delivery_capacity),
                feedback: LocalBuffer::new(feedback_capacity),
            },
        );
        (Source(id), Subscription(id))
    }

    fn binding_mut(&mut self, id: BindingId) -> Result<&mut Binding<P, F>, Closed> {
        self.bindings.get_mut(&id).ok_or(Closed)
    }
}

impl Source {
    /// Accept into the path, not into the consumer or its TX stage.
    pub fn publish<P, F>(
        &self,
        local: &mut LocalFabric<P, F>,
        packet: P,
    ) -> Result<(), TrySendError<P>> {
        match local.binding_mut(self.0) {
            Ok(binding) => binding.delivery.try_push(packet),
            Err(Closed) => Err(TrySendError::Closed(packet)),
        }
    }

    pub fn try_feedback<P, F>(&self, local: &mut LocalFabric<P, F>) -> Result<Option<F>, Closed> {
        Ok(local.binding_mut(self.0)?.feedback.pop())
    }
}

impl Subscription {
    /// Take one owned delivery. Call only when the consumer has room to
    /// retain it. Empty is distinct from a handle that cannot be resolved.
    pub fn try_recv<P, F>(&self, local: &mut LocalFabric<P, F>) -> Result<Option<P>, Closed> {
        Ok(local.binding_mut(self.0)?.delivery.pop())
    }

    /// Submit a typed update to the exact source binding, even before delivery.
    pub fn feedback<P, F>(
        &self,
        local: &mut LocalFabric<P, F>,
        update: F,
    ) -> Result<(), TrySendError<F>> {
        match local.binding_mut(self.0) {
            Ok(binding) => binding.feedback.try_push(update),
            Err(Closed) => Err(TrySendError::Closed(update)),
        }
    }
}
