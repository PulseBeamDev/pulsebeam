use super::*;

impl From<agent_core::observer::ObserverLimit> for WebRtcError {
    fn from(_: agent_core::observer::ObserverLimit) -> Self {
        Self::operation(
            core_ffi::ErrorCode::CapacityExceeded,
            "Observation cursor capacity exceeded",
        )
    }
}

impl From<agent_core::observer::ConcurrentNext> for WebRtcError {
    fn from(_: agent_core::observer::ConcurrentNext) -> Self {
        Self::operation(
            core_ffi::ErrorCode::Conflict,
            "An observation read is already pending",
        )
    }
}

macro_rules! updates {
    ($name:ident, $state:ident) => {
        pub struct $name {
            pub(super) runtime: agent_core::observer::$name,
        }

        impl $name {
            pub async fn next(&self) -> Result<Option<core_ffi::$state>, WebRtcError> {
                Ok(self.runtime.next()?.await)
            }

            pub fn close(&self) {
                self.runtime.close();
            }
        }
    };
}

updates!(WatchUpdates, WatchState);
updates!(VideoSubscriptionUpdates, VideoSubscriptionState);
updates!(AudioSubscriptionUpdates, AudioSubscriptionState);
updates!(DataSubscriptionUpdates, DataSubscriptionState);
updates!(DataPublicationUpdates, DataPublicationState);
