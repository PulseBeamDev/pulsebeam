use native_test_support::{CallbackState, Shared};
use pulsebeam_webrtc_sys::{
    Environment, EventLogEnvironment, FieldTrials, ManualClock, PeerConfiguration, RtcEvent,
    RtcEventLogFactory, RtcEventLogger, Session, SessionConfig,
};
use std::time::Duration;

type CapturedEnvironments = Shared<CallbackState<Vec<EventLogEnvironment>>>;

struct Factory(CapturedEnvironments);
struct Logger;
impl RtcEventLogFactory for Factory {
    fn create(&self, environment: EventLogEnvironment) -> Box<dyn RtcEventLogger> {
        self.0.update(|contexts| contexts.push(environment));
        Box::new(Logger)
    }
}
impl RtcEventLogger for Logger {
    fn log(&self, _: RtcEvent) {}
}

#[test]
fn migrated_session_logging_context_keeps_exact_clock_and_trials_after_close() {
    let clock = ManualClock::new(Duration::from_secs(10)).unwrap();
    let contexts = CapturedEnvironments::default();
    let environment = Environment::builder()
        .clock(&clock)
        .field_trials(FieldTrials::parse("Provider-Context/Enabled/").unwrap());
    let builder = Session::builder(SessionConfig::default())
        .environment(environment)
        .event_log_factory(Factory(contexts.clone()));
    let mut session = std::thread::spawn(move || {
        let mut session = builder.build().unwrap();
        session.create_peer(PeerConfiguration::default()).unwrap();
        session
    })
    .join()
    .unwrap();
    let peer = session.create_peer(PeerConfiguration::default()).unwrap();
    assert_eq!(
        contexts.read(Vec::len),
        2,
        "selected factory was not called"
    );
    session.close_peer(peer).unwrap();
    drop(session);
    let context = contexts.update(|contexts| contexts.pop().unwrap());
    let alias = context.clone();
    drop(context);
    clock.advance(Duration::from_micros(7)).unwrap();
    std::thread::spawn(move || {
        assert_eq!(alias.timestamp().microseconds().unwrap(), 10_000_007);
        assert!(alias.field_trials().is_enabled("Provider-Context"));
        drop(alias);
    })
    .join()
    .unwrap();
}
