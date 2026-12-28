//! A local lifetime shared with queued work. Only the issuer can renew or
//! revoke it. Revocation is terminal, even when a renewal races with revocation.
use crate::auth::AuthorizationExpiry;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

#[derive(Debug)]
pub struct Lease(Guard);

#[derive(Clone, Debug)]
pub struct Guard(Arc<State>);

#[derive(Debug)]
struct State {
    expiry: AtomicU64,
    revoked: AtomicBool,
}

/// A controller may revoke or renew a binding without keeping it alive.
/// The last lease drop is terminal even if a worker still owns a guard.
#[derive(Debug)]
pub struct Control(Weak<State>);

impl Control {
    pub fn active(&self) -> bool {
        self.0
            .upgrade()
            .is_some_and(|state| !state.revoked.load(Ordering::Acquire))
    }

    pub fn revoke(&self) {
        if let Some(state) = self.0.upgrade() {
            state.revoked.store(true, Ordering::Release);
        }
    }

    pub fn renew(&self, expiry: AuthorizationExpiry) -> bool {
        self.0.upgrade().is_some_and(|state| state.renew(expiry))
    }
}

impl State {
    fn renew(&self, expiry: AuthorizationExpiry) -> bool {
        self.expiry.store(expiry.unix_seconds(), Ordering::Release);
        !self.revoked.load(Ordering::Acquire)
    }
}

/// Application references share ownership only at attachment and release.
/// Packet workers borrow Guards, so queued work never counts as demand.
pub struct Share(Arc<Lease>);
pub struct Association(Weak<Lease>);

impl Share {
    pub fn guard(&self) -> Guard {
        self.0.guard()
    }
    pub fn owns(&self, guard: &Guard) -> bool {
        self.0.owns(guard)
    }
}

impl Association {
    pub fn acquire(&self, now: u64) -> Option<Share> {
        self.0
            .upgrade()
            .filter(|lease| lease.current(now))
            .map(Share)
    }
    pub fn active(&self) -> bool {
        self.0.strong_count() != 0
    }
    pub fn revoke(&self) {
        if let Some(lease) = self.0.upgrade() {
            lease.revoke();
        }
    }
    pub fn renew(&self, expiry: AuthorizationExpiry) -> bool {
        self.0.upgrade().is_some_and(|lease| lease.renew(expiry))
    }
}

impl Lease {
    pub fn share(self) -> (Share, Association) {
        let lease = Arc::new(self);
        let weak = Arc::downgrade(&lease);
        (Share(lease), Association(weak))
    }

    pub fn current(&self, now: u64) -> bool {
        self.0.current(now)
    }

    pub fn owns(&self, guard: &Guard) -> bool {
        Arc::ptr_eq(&self.0.0, &guard.0)
    }

    pub fn control(&self) -> Control {
        Control(Arc::downgrade(&self.0.0))
    }

    pub fn new(expiry: AuthorizationExpiry) -> Self {
        Self(Guard(Arc::new(State {
            expiry: AtomicU64::new(expiry.unix_seconds()),
            revoked: AtomicBool::new(false),
        })))
    }

    pub fn guard(&self) -> Guard {
        self.0.clone()
    }

    pub fn renew(&self, expiry: AuthorizationExpiry) -> bool {
        self.0.0.renew(expiry)
    }

    pub fn revoke(&self) {
        self.0.0.revoked.store(true, Ordering::Release);
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.revoke();
    }
}

impl Guard {
    pub fn stopped(&self) -> bool {
        self.0.revoked.load(Ordering::Acquire)
    }
    pub fn current(&self, unix_now: u64) -> bool {
        unix_now < self.0.expiry.load(Ordering::Acquire) && !self.stopped()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_guard_cannot_borrow_a_reused_slots_lifetime() {
        let expiry = AuthorizationExpiry::from_unix_seconds;
        let mut slot = Lease::new(expiry(5));
        let queued = slot.guard();
        assert!(queued.current(4));
        assert!(!queued.current(5));
        slot = Lease::new(expiry(10));
        assert!(!queued.current(4));
        let fresh = slot.guard();
        assert!(slot.renew(expiry(12)));
        assert!(fresh.current(11));
        slot.revoke();
        assert!(!slot.renew(expiry(15)));
        assert!(!fresh.current(1));
    }
}
