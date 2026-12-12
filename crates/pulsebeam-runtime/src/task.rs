//! Task primitives for the active runtime.

#[cfg(not(feature = "sim-net"))]
pub use tokio::task::spawn_blocking;
pub use tokio::task::{
    AbortHandle, JoinError, JoinHandle, JoinSet, LocalSet, spawn, spawn_local, yield_now,
};

#[cfg(feature = "sim-net")]
pub fn spawn_blocking<F, R>(work: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    // Local persistence must finish on the selected host, not race virtual
    // deadlines on a wall-clock thread with no simulated identity or clock.
    if pulsebeam_sim_net::current_ip().is_some() {
        spawn(async move { work() })
    } else {
        tokio::task::spawn_blocking(work)
    }
}
