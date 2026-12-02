use native_test_support::{CallbackCount, CallbackState, Shared, poll_native_until};
use pulsebeam_webrtc_sys::*;
use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
#[path = "common/panic_payload.rs"]
mod panic_payload;

#[derive(Default)]
struct Observed {
    created: CallbackCount,
    initialized: CallbackCount,
    starts: CallbackCount,
    stops: CallbackCount,
    queries: CallbackCount,
    drops: CallbackCount,
    threads: CallbackState<Vec<std::thread::ThreadId>>,
    signals: CallbackState<Option<NetworkManagerSignals>>,
}
impl Observed {
    fn role(&self) {
        self.threads
            .update(|threads| threads.push(std::thread::current().id()));
    }
}
struct Factory {
    observed: Shared<Observed>,
    reject: bool,
    panic_initialize: bool,
    panic_drop: bool,
}
struct Manager {
    observed: Shared<Observed>,
    panic_initialize: bool,
    panic_drop: bool,
}
impl NetworkManagerFactoryProvider for Factory {
    fn create(&self, context: NetworkManagerContext) -> Option<Box<dyn NetworkManager>> {
        self.observed.role();
        self.observed.created.increment(Ordering::SeqCst);
        assert_eq!(
            context.field_trials().lookup("Manager-Provider"),
            "EnabledOwned"
        );
        assert_eq!(
            context
                .environment()
                .field_trials()
                .lookup("Manager-Provider"),
            "EnabledOwned"
        );
        let signals = context.signals();
        assert!(!signals.notify_networks_changed());
        assert!(!signals.notify_error());
        self.observed.signals.update(|saved| *saved = Some(signals));
        (!self.reject).then(|| {
            Box::new(Manager {
                observed: self.observed.clone(),
                panic_initialize: self.panic_initialize,
                panic_drop: self.panic_drop,
            }) as Box<dyn NetworkManager>
        })
    }
}
impl NetworkManager for Manager {
    fn initialize(&self) {
        self.observed.role();
        self.observed.initialized.increment(Ordering::SeqCst);
        if self.panic_initialize {
            panic_payload::raise();
        }
    }
    fn start_updating(&self) {
        self.observed.role();
        assert_eq!(self.observed.initialized.get(Ordering::SeqCst), 1);
        self.observed.starts.increment(Ordering::SeqCst);
        assert!(
            self.observed
                .signals
                .read(|signals| signals.as_ref().unwrap().notify_networks_changed())
        );
    }
    fn stop_updating(&self) {
        self.observed.role();
        self.observed.stops.increment(Ordering::SeqCst);
    }
    fn networks(&self) -> Vec<Network> {
        self.observed.role();
        self.observed.queries.increment(Ordering::SeqCst);
        Vec::new()
    }
    fn any_address_networks(&self) -> Vec<Network> {
        self.networks()
    }
}
impl Drop for Manager {
    fn drop(&mut self) {
        self.observed.role();
        self.observed.drops.increment(Ordering::SeqCst);
        if self.panic_drop {
            panic_payload::raise();
        }
    }
}
fn registration(
    observed: &Shared<Observed>,
    reject: bool,
    panic_initialize: bool,
    panic_drop: bool,
) -> NetworkManagerFactory {
    NetworkManagerFactory::from_provider(Factory {
        observed: observed.clone(),
        reject,
        panic_initialize,
        panic_drop,
    })
}
fn trials() -> FieldTrials {
    FieldTrials::parse("Manager-Provider/EnabledOwned/").unwrap()
}
fn finish(
    session: &mut ProductionSession,
    peer: SessionPeerId,
    operation: OperationId,
) -> Option<SessionDescription> {
    let deadline = Instant::now() + Duration::from_secs(15);
    poll_native_until(deadline, || {
        while let Some(event) = session.try_peer_event(peer).unwrap() {
            if let SessionEvent::OperationComplete(done) = event
                && done.operation_id == operation
            {
                return Some(done.result.unwrap());
            }
        }
        None
    })
    .expect("operation did not finish")
}
#[test]
fn local_manager_is_initialized_without_start_and_retires_on_its_network_role() {
    let observed = Shared::<Observed>::default();
    let registration = registration(&observed, false, false, true);
    let factory = PeerConnectionFactory::builder()
        .environment(
            Environment::builder()
                .field_trials(trials())
                .build()
                .unwrap(),
        )
        .network_manager_factory(&registration)
        .build()
        .unwrap();
    assert_eq!(observed.initialized.get(Ordering::SeqCst), 1);
    assert_eq!(observed.starts.get(Ordering::SeqCst), 0);
    drop(factory);
    assert_eq!(observed.drops.get(Ordering::SeqCst), 1);
    assert!(
        registration.has_failed(),
        "final product panic is contained and observed"
    );
    observed.threads.read(|threads| {
        assert!(threads.iter().all(|thread| *thread == threads[0]));
        assert_ne!(threads[0], std::thread::current().id());
    });
    assert!(
        !observed
            .signals
            .read(|signals| signals.as_ref().unwrap().notify_networks_changed())
    );
}
#[test]
fn actor_installs_manager_and_cancels_retained_cross_thread_sources_on_shutdown() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<NetworkManagerFactory>();
    send_sync::<NetworkManagerSignals>();
    let observed = Shared::<Observed>::default();
    let registration = registration(&observed, false, false, false);
    let mut session = ProductionSession::builder(ProductionSessionConfig::default())
        .field_trials(trials())
        .network_manager_factory(&registration)
        .build()
        .unwrap();
    let peer = session.create_peer(PeerConfiguration::default()).unwrap();
    let operation = session.create_offer(peer, false).unwrap();
    let offer = finish(&mut session, peer, operation).unwrap();
    let operation = session.set_local_description(peer, offer).unwrap();
    finish(&mut session, peer, operation);
    let deadline = Instant::now() + Duration::from_secs(15);
    poll_native_until(deadline, || {
        (observed.queries.get(Ordering::SeqCst) != 0).then_some(())
    })
    .expect("SDK did not enumerate custom manager");
    let signals = observed
        .signals
        .read(|signals| signals.as_ref().unwrap().clone());
    assert!(
        std::thread::spawn({
            let signals = signals.clone();
            move || signals.notify_networks_changed()
        })
        .join()
        .unwrap()
    );
    std::thread::spawn(move || {
        session.shutdown().unwrap();
    })
    .join()
    .unwrap();
    assert_eq!(
        observed.starts.get(Ordering::SeqCst),
        observed.stops.get(Ordering::SeqCst)
    );
    assert_eq!(observed.drops.get(Ordering::SeqCst), 1);
    assert!(!signals.notify_networks_changed());
    assert!(!signals.notify_error());
    observed.threads.read(|threads| {
        assert!(threads.iter().all(|thread| *thread == threads[0]));
    });
    assert!(!registration.has_failed());
}
#[test]
fn rejection_and_initialize_panic_fail_build_without_stock_fallback() {
    for panic_initialize in [false, true] {
        let observed = Shared::<Observed>::default();
        let registration = registration(&observed, !panic_initialize, panic_initialize, false);
        assert!(
            ProductionSession::builder(ProductionSessionConfig::default())
                .field_trials(trials())
                .network_manager_factory(&registration)
                .build()
                .is_err()
        );
        assert_eq!(observed.created.get(Ordering::SeqCst), 1);
        assert_eq!(
            observed.drops.get(Ordering::SeqCst),
            usize::from(panic_initialize)
        );
        assert_eq!(registration.has_failed(), panic_initialize);
        assert_eq!(observed.starts.get(Ordering::SeqCst), 0);
        assert_eq!(observed.queries.get(Ordering::SeqCst), 0);
        assert!(
            !observed
                .signals
                .read(|signals| signals.as_ref().unwrap().notify_networks_changed())
        );
    }
}
