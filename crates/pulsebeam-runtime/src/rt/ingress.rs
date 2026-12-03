use std::{
    num::NonZeroUsize,
    sync::atomic::{AtomicUsize, Ordering},
};

/// Identity of one prepared ingress lifetime. It does not encode residence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IngressKey(NonZeroUsize);

/// Receiver selection shared by the wire aliases of one ingress lifetime.
/// The selected slot locates a mailbox; it does not authorize delivery.
#[derive(Debug)]
pub struct PreparedIngress {
    key: IngressKey,
    destination: AtomicUsize,
}

impl PreparedIngress {
    pub fn new(destination: usize) -> Option<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let destination = destination.checked_add(1)?;
        let key = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .ok()
            .and_then(NonZeroUsize::new)?;
        Some(Self {
            key: IngressKey(key),
            destination: AtomicUsize::new(destination),
        })
    }

    pub fn key(&self) -> IngressKey {
        self.key
    }

    pub fn destination(&self) -> Option<usize> {
        self.destination.load(Ordering::Acquire).checked_sub(1)
    }

    pub fn withdraw(&self) {
        self.destination.store(0, Ordering::Release);
    }
}
