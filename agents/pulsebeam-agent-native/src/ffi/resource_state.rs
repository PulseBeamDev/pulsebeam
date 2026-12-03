use super::*;

impl From<agent_core::observer::ObserverLimit> for NativeError {
    fn from(_: agent_core::observer::ObserverLimit) -> Self {
        Self::operation(
            core_ffi::ErrorCode::CapacityExceeded,
            "Observation cursor capacity exceeded",
        )
    }
}

impl From<agent_core::observer::ConcurrentNext> for NativeError {
    fn from(_: agent_core::observer::ConcurrentNext) -> Self {
        Self::operation(
            core_ffi::ErrorCode::Conflict,
            "An observation read is already pending",
        )
    }
}

macro_rules! updates {
    ($name:ident, $state:ident) => {
        #[derive(uniffi::Object)]
        pub struct $name {
            pub(super) runtime: agent_core::observer::$name,
        }

        #[uniffi::export(async_runtime = "tokio")]
        impl $name {
            pub async fn next(&self) -> Result<Option<core_ffi::$state>, NativeError> {
                Ok(self.runtime.next()?.await)
            }

            pub fn close(&self) {
                self.runtime.close();
            }
        }
    };
}

#[derive(uniffi::Object)]
pub struct WatchUpdates {
    pub(super) runtime: agent_core::observer::WatchUpdates,
    pub(super) room: crate::RoomRef,
}

#[uniffi::export(async_runtime = "tokio")]
impl WatchUpdates {
    pub async fn next(&self) -> Result<Option<CatalogWatchState>, NativeError> {
        let next = self.runtime.next()?;
        Ok(next
            .await
            .map(|state| CatalogWatchState::new(state, &self.room)))
    }

    pub fn close(&self) {
        self.runtime.close();
    }
}
updates!(VideoSubscriptionUpdates, VideoSubscriptionState);
updates!(AudioSubscriptionUpdates, AudioSubscriptionState);
updates!(DataSubscriptionUpdates, DataSubscriptionState);
updates!(DataPublicationUpdates, DataPublicationState);
