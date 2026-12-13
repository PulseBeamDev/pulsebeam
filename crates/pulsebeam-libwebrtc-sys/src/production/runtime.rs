//! Runtime dependencies and ownership policy for the shared session graph.
use super::{PeerError, PeerErrorKind, Session, error, retirement::SessionRetirement};
use crate::{ControlledPeerDriver, Environment, peer::ControlledBinding};

/// Runtime selection changes dependencies and final-owner policy, not session
/// operations or media selection. Implementations are sealed so a Send owner
/// cannot be constructed around an affine runtime.
pub trait SessionRuntime: sealed::Policy {
    /// Use the same clock and queues for standalone codecs as for sessions.
    fn environment_builder(&self) -> crate::EnvironmentBuilder;
    fn create_environment(&self) -> Result<Environment, crate::BuildEnvironmentError> {
        sealed::Policy::bind_environment(self, self.environment_builder().build()?)
    }
}

/// Native threaded execution. A session with this runtime is move-only Send.
#[derive(Clone, Copy, Debug, Default)]
pub struct ThreadedRuntime;

/// Caller-pumped execution. This owner and its sessions remain sequence-bound.
/// Create it with `ControlledWorld::runtime`; network delivery remains supplied
/// by the outer harness through the ordinary session builder registrations.
pub struct ManagedRuntime {
    // Release SDK dependencies before the affine driver.
    queues: crate::TaskQueueFactory,
    endpoint: Option<std::rc::Weak<crate::network::Registration>>,
    driver: ControlledPeerDriver,
}
impl ManagedRuntime {
    pub(crate) fn new(queues: crate::TaskQueueFactory, driver: ControlledPeerDriver) -> Self {
        Self {
            queues,
            driver,
            endpoint: None,
        }
    }

    /// Supply caller-controlled packet services in the outer harness. The
    /// application still uses the same Session::with_runtime construction.
    pub fn with_endpoint(
        mut self,
        endpoint: &crate::NetworkEndpoint,
    ) -> Result<Self, crate::NetworkError> {
        self.endpoint = Some(endpoint.bind(&self.driver)?);
        Ok(self)
    }
}

impl SessionRuntime for ThreadedRuntime {
    fn environment_builder(&self) -> crate::EnvironmentBuilder {
        Environment::builder()
    }
}
impl SessionRuntime for ManagedRuntime {
    fn environment_builder(&self) -> crate::EnvironmentBuilder {
        Environment::builder().task_queue_factory(&self.queues)
    }
}

// This policy is not an application extension point. In particular, only the
// concrete ThreadedRuntime may hand a captive graph to a retirement worker.
#[allow(
    private_interfaces,
    reason = "The sealed policy carries private retirement tokens, not application extension points."
)]
mod sealed {
    use super::*;
    pub trait Policy: Sized {
        fn controlled(&self) -> Result<Option<ControlledBinding>, PeerError> {
            Ok(None)
        }
        fn reserve(&self) -> Result<Option<SessionRetirement>, PeerError>;
        fn retire(session: &mut Session<Self>) -> bool
        where
            Self: SessionRuntime;
        fn bind_environment(
            &self,
            environment: Environment,
        ) -> Result<Environment, crate::BuildEnvironmentError> {
            Ok(environment)
        }
    }
    impl Policy for ThreadedRuntime {
        fn reserve(&self) -> Result<Option<SessionRetirement>, PeerError> {
            SessionRetirement::new().map(Some)
        }
        fn retire(session: &mut Session<Self>) -> bool {
            if session.retirement.is_some()
                && (crate::provider_panic::callback_active()
                    || session.factory.requires_deferred_teardown())
            {
                let mut owner = session.take_for_cleanup();
                let retirement = owner.retirement.take().expect("admitted retirement owner");
                retirement.retire(owner);
                true
            } else {
                false
            }
        }
    }
    impl Policy for ManagedRuntime {
        fn controlled(&self) -> Result<Option<ControlledBinding>, PeerError> {
            let endpoint = self
                .endpoint
                .as_ref()
                .and_then(std::rc::Weak::upgrade)
                .ok_or_else(|| {
                    error(
                        PeerErrorKind::InvalidParameter,
                        "controlled peers require a live endpoint",
                    )
                })?;
            Ok(Some(ControlledBinding {
                driver: self.driver.clone(),
                endpoint,
            }))
        }
        fn reserve(&self) -> Result<Option<SessionRetirement>, PeerError> {
            Ok(None)
        }
        fn retire(_session: &mut Session<Self>) -> bool {
            false
        }
        fn bind_environment(
            &self,
            environment: Environment,
        ) -> Result<Environment, crate::BuildEnvironmentError> {
            environment.bind_driver(&self.driver)
        }
    }
}

pub(super) fn controlled(
    runtime: &impl SessionRuntime,
) -> Result<Option<ControlledBinding>, PeerError> {
    runtime.controlled()
}
pub(super) fn reserve<R: SessionRuntime>(
    runtime: &R,
) -> Result<Option<SessionRetirement>, PeerError> {
    runtime.reserve()
}
pub(super) fn retire<R: SessionRuntime>(session: &mut Session<R>) -> bool {
    R::retire(session)
}
