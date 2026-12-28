pub mod audio;
pub mod bwe;
pub mod calibration;
mod capacity;
pub mod common;
pub mod connectivity;
pub mod convergence;
pub mod cross_worker;
pub mod data_channel;
pub mod histories;
mod http_client;
mod locked_corpus;
mod native;
mod native_media;
pub mod properties;
pub mod room_isolation;
pub mod subscriptions;
pub mod video;
pub mod webrtc_runtime;
pub mod webrtc_state;
mod workload;

#[cfg(test)]
#[ctor::ctor(unsafe)]
fn init() {
    let subscriber = tracing_subscriber::fmt().with_test_writer();
    if std::env::var_os("RUST_LOG").is_some() {
        let _ = subscriber
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .try_init();
    } else {
        let _ = subscriber.with_max_level(tracing::Level::DEBUG).try_init();
    }
}
