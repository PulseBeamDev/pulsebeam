#[path = "common/panic_payload.rs"]
mod panic_payload;

use native_test_support::{CallbackCount, Shared};
use pulsebeam_webrtc_sys::*;
use std::sync::atomic::Ordering;

#[test]
fn explicit_environment_close_releases_its_leases_but_not_retained_aliases() {
    let lease = RandomnessLease::acquire(0x404).unwrap();
    let mut environment = Environment::builder().randomness(&lease).build().unwrap();
    let mut retained = environment.clone();
    drop(lease);
    environment.close();
    assert!(matches!(
        RandomnessLease::acquire(0x405),
        Err(RandomnessLeaseError::AlreadyAcquired)
    ));
    retained.close();
    let replacement = RandomnessLease::acquire(0x405)
        .expect("closed environment handles must release their own Rust-only leases");
    environment.close();
    retained.close();
    drop(replacement);
}

struct PanicFactory {
    created: Shared<CallbackCount>,
    dropped: Shared<CallbackCount>,
}

impl RtcEventLogFactory for PanicFactory {
    fn create(&self, _: EventLogEnvironment) -> Box<dyn RtcEventLogger> {
        self.created.increment(Ordering::SeqCst);
        panic_payload::raise()
    }
}

impl Drop for PanicFactory {
    fn drop(&mut self) {
        self.dropped.increment(Ordering::SeqCst);
        panic_payload::raise()
    }
}

#[test]
fn native_factory_call_and_final_drop_contain_hostile_payloads() {
    let created = Shared::<CallbackCount>::default();
    let dropped = Shared::<CallbackCount>::default();
    let mut session = Session::builder(Default::default())
        .event_log_factory(PanicFactory {
            created: created.clone(),
            dropped: dropped.clone(),
        })
        .build()
        .unwrap();
    session.create_peer(Default::default()).unwrap();
    assert_eq!(created.get(Ordering::SeqCst), 1);
    assert_eq!(dropped.get(Ordering::SeqCst), 0);
    drop(session);
    assert_eq!(dropped.get(Ordering::SeqCst), 1);
}
