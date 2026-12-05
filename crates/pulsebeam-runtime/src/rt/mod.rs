//! Local worker execution and exclusive runnable ownership.

mod addressed_ingress;
mod config;
mod executor;
mod managed;
pub mod mesh;
/// Affine service ownership across native and simulated worker handoffs.
mod migration_ownership {
    include!("migration_ownership.rs");
    mod bootstrap {
        include!("migration_bootstrap.rs");
    }
}
mod monitor;
pub use monitor::monitor;
mod port_fence;
mod process;
pub mod readiness;
mod reserved_lane;
mod runnable;
pub use runnable::{
    RunnableIo, RunnableJoin, RunnableJoins, RunnableRegistration, RunnableRetirement,
    RunnableService,
};

mod udp_pump;
mod udp_submit;
mod worker_local;

pub use addressed_ingress::{
    IngressAddress, IngressInbox, IngressRead, IngressScope, IngressTerminal, OfferError, Recipient,
};
pub use config::ExecutionConfig;
pub use executor::ResidentReservation;
pub use executor::{
    DataExecutor, ExecutionSnapshot, Migration, MigrationHandle, RunnableRegistrar,
    ServiceSnapshot, WorkerOccupancies, WorkerSnapshot,
};
pub use managed::{ManagedIo, ManagedService, Service};
pub use port_fence::{
    PortProducer, PortTicket, ResidentEntry, ResidentReceiver, ResidentSender, RunnablePorts,
};
pub use process::{available_workers, block_on, spare_core, tune_control_thread, tune_data_thread};
pub use udp_pump::{UdpIngress, UdpPort, UdpPump};
pub use udp_submit::{
    PendingUdpDrain, PinnedUdpWriter, PreparedUdpWrite, UdpDrainObserver, UdpDrainReceipt,
    UdpWritePort, UdpWritePreparation,
};
pub use worker_local::{WorkerOccupancy, WorkerSlot, WorkerStartup, current_worker};

pub use tokio::task::JoinSet;

pub async fn yield_now() {
    tokio::task::yield_now().await;
}

pub async fn sleep(duration: std::time::Duration) {
    tokio::time::sleep(duration).await;
}
