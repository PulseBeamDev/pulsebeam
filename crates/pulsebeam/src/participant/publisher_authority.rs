use std::sync::atomic::Ordering;

use pulsebeam_core::auth::AuthorizationExpiry;

#[expect(
    clippy::disallowed_types,
    reason = "one expiry and cutoff word per attached source; read at admission, changed only by the execution owner at lifecycle boundaries"
)]
type Deadline = std::sync::Arc<std::sync::atomic::AtomicU64>;

pub(crate) struct RtcPublisherGrant(Deadline);

pub(crate) struct RtcPublisherAuthority(Deadline);

impl RtcPublisherGrant {
    pub(crate) fn pair(expiry: AuthorizationExpiry) -> (Self, RtcPublisherAuthority) {
        let deadline = Deadline::new(expiry.unix_seconds().into());
        (Self(deadline.clone()), RtcPublisherAuthority(deadline))
    }

    pub(crate) fn renew(&self, expiry: AuthorizationExpiry) {
        let _ = self
            .0
            .try_update(Ordering::Release, Ordering::Relaxed, |old| {
                (old != 0).then_some(expiry.unix_seconds())
            });
    }

    pub(crate) fn fence(&self) {
        self.0.store(0, Ordering::Release);
    }
}

impl Drop for RtcPublisherGrant {
    fn drop(&mut self) {
        self.fence();
    }
}

impl RtcPublisherAuthority {
    pub(crate) fn authorizes_now(&self) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.authorizes(now)
    }

    fn authorizes(&self, now: u64) -> bool {
        !AuthorizationExpiry::from_unix_seconds(self.0.load(Ordering::Acquire)).is_expired_at(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_authority_retires_independently_and_cannot_be_renewed_after_cutoff() {
        let expiry = AuthorizationExpiry::from_unix_seconds;
        let (old, old_reader) = RtcPublisherGrant::pair(expiry(10));
        let (next, next_reader) = RtcPublisherGrant::pair(expiry(20));
        assert!(old_reader.authorizes(9));
        assert!(!old_reader.authorizes(10));
        old.renew(expiry(12));
        assert!(old_reader.authorizes(11));
        old.fence();
        old.renew(expiry(30));
        assert!(!old_reader.authorizes(0));
        assert!(next_reader.authorizes(19));
        drop(next);
        assert!(!next_reader.authorizes(19));
    }
}
