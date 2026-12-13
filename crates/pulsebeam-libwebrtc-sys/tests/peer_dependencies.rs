use native_test_support::{CallbackState, Shared};
use pulsebeam_webrtc_sys::*;
type ObservedViews = Shared<CallbackState<Vec<FieldTrials>>>;

struct Observe(ObservedViews);
struct Noop;
impl RtcEventLogger for Noop {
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
    let views = ObservedViews::default();
    let mut session = Session::builder(SessionConfig::default())
        .environment(
            Environment::builder()
                .field_trials(FieldTrials::parse("Factory-Owned/EnabledDefault/").unwrap()),
        )
        .event_log_factory(Observe(views.clone()))
        .build()
        .unwrap();
    session.create_peer(PeerConfiguration::default()).unwrap();
    let field_trials = Some(FieldTrials::parse("Peer-Owned/EnabledOverride/").unwrap());
    let mut session = std::thread::spawn(move || {
        session
            .create_peer(PeerConfiguration {
                field_trials,
                ..Default::default()
            })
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
    std::thread::spawn(move || assert!(override_view.is_enabled("Peer-Owned")))
        .join()
        .unwrap();
}
