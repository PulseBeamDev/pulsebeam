use super::*;
use std::{
    future::Future,
    sync::atomic::{AtomicBool, Ordering},
    task::{Context, Wake, Waker},
};

#[derive(Default)]
struct ObservedWake(AtomicBool);

impl Wake for ObservedWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn terminal_transfer_preserves_error_after_core_slot_and_native_registration_release() {
    use agent_core::ffi::{ErrorCode, ErrorInfo, WatchStatus};
    let core = Control::new(
        agent_core::Agent::new(agent_core::AgentConfig {
            endpoint: "http://pulsebeam.test".into(),
            token: "credential".into(),
            retry: Default::default(),
            log_level: agent_core::LogLevel::Off,
        })
        .unwrap(),
    );
    let (owner, observer) = core
        .open_catalog_watch("room".into(), WatchConfig::default())
        .unwrap();
    let updates = observer.updates().unwrap();
    let mut failed = updates.next().unwrap().await.unwrap();
    let pending = updates.next().unwrap();
    core.external(|core| core.close_catalog_watch(owner));
    failed.status = WatchStatus::Failed;
    failed.error = Some(ErrorInfo::new(
        ErrorCode::PermissionDenied,
        "Catalog watch failed",
    ));
    core.watch_terminated(owner.id(), failed);
    let final_state = pending.await.unwrap();
    assert_eq!(final_state.status, WatchStatus::Failed);
    assert_eq!(
        final_state.error.as_ref().unwrap().code,
        ErrorCode::PermissionDenied
    );
    assert!(final_state.page.is_none());
    assert!(core.watch_observers.lock().unwrap().is_empty());
    assert!(updates.next().unwrap().await.is_none());
    core.close_catalog_watch(owner, &observer);
    assert_eq!(observer.state(), final_state);
    let released = Arc::downgrade(&observer);
    drop(observer);
    assert!(released.upgrade().is_none());

    let (replacement_owner, replacement) = core
        .open_catalog_watch("room".into(), WatchConfig::default())
        .unwrap();
    assert_ne!(replacement_owner, owner);
    let replacement_updates = replacement.updates().unwrap();
    let initial = replacement_updates.next().unwrap().await.unwrap();
    assert_eq!(initial.status, WatchStatus::Loading);
    let mut pending = Box::pin(replacement_updates.next().unwrap());
    let observed = Arc::new(ObservedWake::default());
    let waker = Waker::from(observed.clone());
    assert!(
        pending
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );

    core.watch_terminated(owner.id(), final_state);
    assert!(!observed.0.load(Ordering::Relaxed));
    assert_eq!(replacement.state(), initial);
    assert!(updates.next().unwrap().await.is_none());

    core.close_catalog_watch(replacement_owner, &replacement);
    assert!(observed.0.load(Ordering::Relaxed));
    assert_eq!(pending.await.unwrap().status, WatchStatus::Closed);
    assert!(replacement_updates.next().unwrap().await.is_none());
}
