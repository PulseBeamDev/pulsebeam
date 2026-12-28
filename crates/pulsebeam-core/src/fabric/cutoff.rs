//! A local lifetime shared with queued work. Only the issuer can renew or
//! revoke it. Revocation is terminal, even when a renewal races with revocation.
use crate::auth::AuthorizationExpiry;
use std::sync::{
    Arc,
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

impl Lease {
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
        self.0
            .0
            .expiry
            .store(expiry.unix_seconds(), Ordering::Release);
        !self.0.stopped()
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
