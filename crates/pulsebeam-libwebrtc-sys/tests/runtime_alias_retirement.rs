//! SDK aliases are owning, thread-safe values, not Rc driver owners.
use native_test_support::{CallbackState, Shared};
use pulsebeam_webrtc_sys::*;
use std::{
    net::IpAddr,
    thread::{self, ThreadId},
    time::Duration,
};

struct ProviderLifetime {
    drops: Shared<CallbackState<Vec<ThreadId>>>,
    panic_on_drop: bool,
}
impl Drop for ProviderLifetime {
    fn drop(&mut self) {
        self.drops
            .update(|drops| drops.push(thread::current().id()));
        assert!(!self.panic_on_drop, "injected native dependency drop panic");
    }
}
struct Trials(Shared<ProviderLifetime>);
impl FieldTrialsView for Trials {
    fn lookup(&self, _: &str) -> String {
        String::new()
    }
    #[allow(
        clippy::disallowed_types,
        reason = "FieldTrialsView requires an Arc return"
    )]
    fn create_copy(&self) -> std::sync::Arc<dyn FieldTrialsView> {
        Shared::new(Self(self.0.clone())).into_arc()
    }
}
struct Capture(Shared<CallbackState<Option<Environment>>>);
impl RtcEventLogFactory for Capture {
    fn create(&self, context: EventLogEnvironment) -> Box<dyn RtcEventLogger> {
        let environment = context.environment().clone();
        self.0.update(|slot| *slot = Some(environment));
        Box::new(NoOutput)
    }
}
struct NoOutput;
impl RtcEventLogger for NoOutput {
    fn log(&self, _: RtcEvent) {}
}
fn exercise_native_alias_teardown(panic_on_drop: bool) {
    let creator = thread::current().id();
    let provider_drops = Shared::new(CallbackState::default());
    let captured = Shared::new(CallbackState::default());
    let world = ControlledWorld::acquire(923, Duration::from_secs(7)).unwrap();
    let network = world.create_network().unwrap();
    let endpoint = network
        .register_endpoint("192.0.2.2".parse::<IpAddr>().unwrap())
        .unwrap();
    let runtime = world.runtime().unwrap().with_endpoint(&endpoint).unwrap();
    let mut session = Session::with_runtime(runtime, SessionConfig::default())
        .field_trials(Trials(Shared::new(ProviderLifetime {
            drops: provider_drops.clone(),
            panic_on_drop,
        })))
        .event_log_factory(Capture(captured.clone()))
        .build()
        .unwrap();
    session.create_peer(PeerConfiguration::default()).unwrap();
    let environment = captured
        .update(Option::take)
        .expect("installed SDK factory context");
    let factory = EnvironmentFactory::from_environment(&environment).unwrap();
    let alias = factory.create().unwrap();
    drop(factory);
    drop(environment);
    session.shutdown().unwrap();
    drop(session);
    drop(endpoint);
    drop(network);
    assert!(provider_drops.read(Vec::is_empty));

    // This thread is an explicit test caller, not a library executor. It only
    // releases an SDK-supported Send+Sync value; it never pumps managed work.
    thread::spawn(move || drop(alias)).join().unwrap();
    assert!(provider_drops.read(Vec::is_empty));
    if !panic_on_drop {
        world.pump(1024);
        assert_eq!(world.now(), Duration::from_secs(7));
    }
    drop(world);
    provider_drops.read(|drops| assert_eq!(drops.as_slice(), &[creator]));

    // Final native-dependent teardown must restore the process hooks.
    let next = ControlledWorld::acquire(924, Duration::from_secs(9)).unwrap();
    assert_eq!(next.now(), Duration::from_secs(9));
}

#[test]
fn last_foreign_sdk_alias_retires_dependencies_on_creator() {
    exercise_native_alias_teardown(false);
    exercise_native_alias_teardown(true);
}
