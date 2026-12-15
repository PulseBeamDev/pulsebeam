//! Owned process execution and movable shard services.

mod config;
mod endpoint_inbox;
mod endpoint_retirement;
mod endpoint_schedule;
mod endpoint_wake;
mod executor;
mod managed;
/// Affine service ownership across native worker handoffs.
mod migration_ownership {
    include!("migration_ownership.rs");

    #[cfg(not(feature = "sim"))]
    mod bootstrap {
        include!("migration_bootstrap.rs");
    }
}
mod monitor;
pub use monitor::monitor;
mod process;

pub use config::{ExecutionConfig, Profile};
pub use endpoint_inbox::{EndpointInbox, EndpointInput, EndpointPort};
pub use endpoint_retirement::{EndpointWrites, FrameCompletion, FrameReceipt, Retirement};
pub use endpoint_schedule::EndpointSchedule;
pub use endpoint_wake::EndpointWakes;
pub use executor::{
    DataExecutor, ExecutionSnapshot, Migration, MigrationHandle, ServiceLauncher, ServiceSnapshot,
    WorkerSnapshot,
};
pub use managed::{ManagedIo, ManagedService, Service};
pub use process::{available_workers, block_on, spare_core, tune_control_thread, tune_data_thread};

pub use tokio::task::JoinSet;

pub async fn yield_now() {
    tokio::task::yield_now().await;
}

pub async fn sleep(duration: std::time::Duration) {
    tokio::time::sleep(duration).await;
}
