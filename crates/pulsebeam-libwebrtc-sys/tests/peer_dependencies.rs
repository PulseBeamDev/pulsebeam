use native_test_support::{CallbackCount, CallbackState, Shared};
use pulsebeam_webrtc_sys::*;
use std::sync::atomic::Ordering;

struct Trials {
    live: Shared<CallbackCount>,
}
impl Drop for Trials {
    fn drop(&mut self) {
        self.live.decrement(Ordering::SeqCst);
    }
}
impl FieldTrialsView for Trials {
    fn lookup(&self, key: &str) -> String {
        if key == "Peer-Owned" {
            "EnabledOverride".into()
        } else {
            String::new()
        }
    }
    #[allow(
        clippy::disallowed_types,
        reason = "FieldTrialsView returns an SDK-owned shared callback"
    )]
    fn create_copy(&self) -> std::sync::Arc<dyn FieldTrialsView> {
        self.live.increment(Ordering::SeqCst);
        std::sync::Arc::new(Self {
            live: self.live.clone(),
        })
    }
}
type ObservedViews = Shared<CallbackState<Vec<FieldTrialsSnapshot>>>;

struct Observe(ObservedViews);
struct Noop;
impl RtcEventLogger for Noop {
    fn start(&self, _output: EventLogOutput, _period: EventLogOutputPeriod) -> bool {
        false
    }
    fn stop(&self) {}
    fn log(&self, _event: RtcEvent) {}
}
impl RtcEventLogFactory for Observe {
    fn create(&self, environment: EventLogEnvironment) -> Box<dyn RtcEventLogger> {
        self.0
            .update(|views| views.push(environment.field_trials()));
        Box::new(Noop)
    }
}
#[test]
fn peer_field_trials_override_native_environment_without_changing_factory_defaults() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<PeerConnectionDependencies>();
    let views = ObservedViews::default();
    let live = Shared::new(CallbackCount::new(1));
    let mut session = ProductionSession::builder(ProductionSessionConfig::default())
        .field_trials(FieldTrials::parse("Factory-Owned/EnabledDefault/").unwrap())
        .event_log_factory(Observe(views.clone()))
        .build()
        .unwrap();
    session.create_peer(PeerConfiguration::default()).unwrap();
    let dependencies =
        PeerConnectionDependencies::default().field_trials(Trials { live: live.clone() });
    let mut session = std::thread::spawn(move || {
        session
            .create_peer_with_dependencies(RtcConfiguration::default(), dependencies)
            .unwrap();
        session.create_peer(PeerConfiguration::default()).unwrap();
        assert_eq!(
            session.field_trials().unwrap().lookup("Factory-Owned"),
            "EnabledDefault"
        );
        session.shutdown().unwrap();
        session
    })
    .join()
    .unwrap();
    session.shutdown().unwrap();
    drop(session);
    let mut snapshots = views.update(std::mem::take);
    assert_eq!(snapshots.len(), 3);
    for index in [0, 2] {
        assert_eq!(snapshots[index].lookup("Factory-Owned"), "EnabledDefault");
        assert_eq!(snapshots[index].lookup("Peer-Owned"), "");
    }
    let override_view = snapshots.remove(1);
    assert_eq!(override_view.lookup("Peer-Owned"), "EnabledOverride");
    assert_eq!(override_view.lookup("Factory-Owned"), "");
    drop(snapshots);
    assert_eq!(
        live.get(Ordering::SeqCst),
        1,
        "only the independently copied view should remain"
    );
    std::thread::spawn(move || assert!(override_view.is_enabled("Peer-Owned")))
        .join()
        .unwrap();
    assert_eq!(live.get(Ordering::SeqCst), 0);
}
