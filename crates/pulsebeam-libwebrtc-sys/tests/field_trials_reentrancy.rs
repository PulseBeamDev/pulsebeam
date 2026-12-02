use native_test_support::{CallbackState, Shared};
use std::sync::Weak;

use pulsebeam_webrtc_sys::{Environment, FieldTrialsSnapshot, FieldTrialsView};

#[derive(Clone)]
struct NestedLookup {
    snapshot: Shared<CallbackState<Weak<FieldTrialsSnapshot>>>,
}

impl FieldTrialsView for NestedLookup {
    fn lookup(&self, key: &str) -> String {
        match key {
            "Leaf" => "EnabledNested".into(),
            "Parent" => {
                let snapshot = self.snapshot.read(|snapshot| snapshot.upgrade().unwrap());
                snapshot.lookup("Leaf")
            }
            _ => String::new(),
        }
    }

    #[allow(
        clippy::disallowed_types,
        reason = "FieldTrialsView returns an SDK-owned shared callback"
    )]
    fn create_copy(&self) -> std::sync::Arc<dyn FieldTrialsView> {
        std::sync::Arc::new(self.clone())
    }
}

#[test]
fn immutable_nested_lookup_does_not_hold_the_native_cache_lock() {
    let target = Shared::<CallbackState<Weak<FieldTrialsSnapshot>>>::default();
    let environment = Environment::builder()
        .field_trials(NestedLookup {
            snapshot: target.clone(),
        })
        .build()
        .unwrap();
    let snapshot = Shared::new(environment.field_trials());
    target.update(|target| *target = snapshot.downgrade());
    // The environment and snapshot copies share one native memoization cache.
    let copy = (*snapshot).clone();
    drop(environment);
    assert_eq!(copy.lookup("Parent"), "EnabledNested");
    assert_eq!(snapshot.lookup("Parent"), "EnabledNested");
    assert_eq!(snapshot.lookup("Leaf"), "EnabledNested");
    // Provider copies retain only a weak snapshot reference, not an owner cycle.
    drop(copy);
    drop(snapshot);
    assert!(target.read(|target| target.upgrade().is_none()));
}
