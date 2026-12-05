use std::sync::atomic::Ordering;

use pulsebeam_core::auth::AuthorizationExpiry;

use crate::{
    control::native::handoff::ExecutionAuthority, fabric_node::router::FabricOutputAuthority,
    participant::batcher::Handoff,
};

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

/// The latest expiry an already-admitted image can rely on. Topology
/// changes still fence the writer and wait for that image's settlement.
#[derive(Clone)]
pub(crate) struct OutputLifetime {
    expiry: Option<AuthorizationExpiry>,
    execution: Option<ExecutionAuthority>,
}

impl OutputLifetime {
    pub(crate) fn new(
        expiry: Option<AuthorizationExpiry>,
        execution: Option<ExecutionAuthority>,
    ) -> Self {
        Self { expiry, execution }
    }

    fn is_live_at(&self, now: u64) -> bool {
        !self.expiry.is_some_and(|expiry| expiry.is_expired_at(now))
            && self
                .execution
                .as_ref()
                .is_none_or(ExecutionAuthority::is_live)
    }
}

#[derive(Clone)]
pub(crate) enum PublisherOutputAuthority {
    Rtc(MediaAuthority, MediaAuthority),
    Native(MediaAuthority, Option<MediaAuthority>),
    Snapshot(OutputLifetime, Option<MediaAuthority>),
    Federated,
}

impl PublisherOutputAuthority {
    pub(crate) fn is_live_at(&self, now: u64) -> bool {
        match self {
            Self::Rtc(connection, publication) => {
                connection.authorizes(now) && publication.authorizes(now)
            }
            Self::Native(connection, publication) => {
                connection.authorizes(now)
                    && publication
                        .as_ref()
                        .is_none_or(|authority| authority.authorizes(now))
            }
            Self::Snapshot(lifetime, publication) => {
                lifetime.is_live_at(now)
                    && publication
                        .as_ref()
                        .is_none_or(|authority| authority.authorizes(now))
            }
            Self::Federated => true,
        }
    }
}

#[derive(Clone)]
pub(crate) struct RtpWritePermission {
    pub(crate) route: FabricOutputAuthority,
    pub(crate) publisher: PublisherOutputAuthority,
}

impl RtpWritePermission {
    pub(crate) fn is_live(&self) -> bool {
        self.is_live_at(unix_now())
    }

    pub(crate) fn is_live_at(&self, now: u64) -> bool {
        self.route.is_live() && self.publisher.is_live_at(now)
    }

    pub(crate) fn authorizes(&self, handoff: Handoff) -> bool {
        self.route.key() == (handoff.branch, handoff.ingress) && self.is_live()
    }
}

pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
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

    pub(crate) fn is_retiring(&self) -> bool {
        self.execution
            .as_ref()
            .is_some_and(ExecutionAuthority::is_retiring)
    }

    pub(crate) fn authorizes_now(&self) -> bool {
        self.authorizes(unix_now())
    }

    pub(crate) fn authorizes(&self, now: u64) -> bool {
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
