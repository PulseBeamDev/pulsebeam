use std::sync::atomic::Ordering;

use pulsebeam_core::auth::AuthorizationExpiry;

use crate::control::native::handoff::ExecutionAuthority;

#[expect(
    clippy::disallowed_types,
    reason = "one expiry and cutoff word per attached media authority; read at admission, changed only by the execution owner at lifecycle boundaries"
)]
type Deadline = std::sync::Arc<std::sync::atomic::AtomicU64>;

pub(crate) struct MediaGrant(Deadline);

#[derive(Clone)]
pub(crate) struct MediaAuthority {
    deadline: Deadline,
    execution: Option<ExecutionAuthority>,
}

impl MediaGrant {
    pub(crate) fn pair(expiry: Option<AuthorizationExpiry>) -> (Self, MediaAuthority) {
        let seconds = expiry.map_or(u64::MAX, AuthorizationExpiry::unix_seconds);
        let deadline = Deadline::new(seconds.into());
        (
            Self(deadline.clone()),
            MediaAuthority {
                deadline,
                execution: None,
            },
        )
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

impl Drop for MediaGrant {
    fn drop(&mut self) {
        self.fence();
    }
}

impl MediaAuthority {
    pub(crate) fn with_execution(mut self, execution: Option<ExecutionAuthority>) -> Self {
        self.execution = execution;
        self
    }

    pub(crate) fn authorizes_now(&self) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.authorizes(now)
    }

    fn authorizes(&self, now: u64) -> bool {
        self.deadline.load(Ordering::Acquire) > now
            && self
                .execution
                .as_ref()
                .is_none_or(ExecutionAuthority::is_live)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_authority_retires_independently_and_cannot_be_renewed_after_cutoff() {
        let expiry = AuthorizationExpiry::from_unix_seconds;
        let (old, old_reader) = MediaGrant::pair(Some(expiry(10)));
        let (next, next_reader) = MediaGrant::pair(Some(expiry(20)));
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

    #[test]
    fn connection_authority_observes_execution_stop_without_the_connection_polling() {
        let _rng = pulsebeam_runtime::rand::seeded_rng(1);
        let (ready, _notifications) = pulsebeam_queue::bounded(std::num::NonZeroUsize::MIN);
        let (controller, endpoint) =
            crate::control::native::handoff::pair(crate::entity::ConnectionId::new(), ready);
        let (grant, authority) = MediaGrant::pair(None);
        let authority = authority.with_execution(Some(endpoint.execution_authority()));
        assert!(authority.authorizes(1));
        controller.stop_execution();
        assert!(!authority.authorizes(1));
        grant.renew(AuthorizationExpiry::from_unix_seconds(10));
        assert!(!authority.authorizes(1));
    }
}
