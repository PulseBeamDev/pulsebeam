use super::*;
use pulsebeam_proto::state::{
    ControlIntent, ControlLive, ControlPublication, ResourceSettings, control_intent,
};

fn request(resource: u64, revision: u64) -> ResourceRequest {
    ResourceRequest {
        generation: 1,
        intent: Some(ControlIntent {
            resource,
            revision,
            action: Some(Action::Publication(ControlPublication {
                name: "voice".into(),
                profile_id: 1,
                settings: Some(ResourceSettings {
                    enabled: Some(true),
                    receive: None,
                }),
                ..ControlPublication::default()
            })),
        }),
        attachment: None,
    }
}

fn retire(resource: u64, revision: u64) -> ResourceRequest {
    let mut value = request(resource, revision);
    value.intent.as_mut().unwrap().action = Some(Action::Retire(control_intent::Retire {}));
    value
}

fn live() -> ControlLive {
    ControlLive {
        publication_id: "exact_source".into(),
        binding_id: 1,
        ..Default::default()
    }
}

#[test]
fn out_of_order_requests_and_lost_results_do_not_repeat_effects() {
    let mut reducer = Reducer::new(NonZeroU64::MIN, NonZeroUsize::MIN);
    let desired = request(1, 12);
    let Evaluation::Apply(op, ()) = reducer.evaluate(desired.clone(), |_| Ok(())).unwrap() else {
        panic!("first evaluation did not schedule an effect");
    };
    assert_eq!(
        reducer.evaluate(request(1, 11), |_| panic!()),
        Err::<Evaluation<()>, _>(Refusal::Stale)
    );
    let mut changed = desired.clone();
    changed.attachment = Some(
        pulsebeam_proto::state::resource_request::Attachment::Native(
            pulsebeam_proto::state::NativeRtpInstance {
                require_descriptor: false,
                mid: "cold".into(),
                primary: 7,
                repair: None,
                cname: "applied".into(),
            },
        ),
    );
    assert_eq!(
        reducer.evaluate(changed.clone(), |_| panic!()),
        Err::<Evaluation<()>, _>(Refusal::Changed)
    );
    changed.generation = 2;
    assert_eq!(
        reducer.evaluate(changed, |_| panic!()),
        Err::<Evaluation<()>, _>(Refusal::Generation)
    );
    assert_eq!(
        reducer.evaluate(desired.clone(), |_| panic!()),
        Ok(Evaluation::<()>::Replay)
    );
    assert!(reducer.result(1).is_none());
    reducer.observe(op, Outcome::Live(live())).unwrap();
    let lost = reducer.result(1).unwrap().clone();
    assert_eq!(
        reducer.evaluate(desired.clone(), |_| panic!()),
        Ok(Evaluation::<()>::Replay)
    );
    assert_eq!(reducer.result(1), Some(&lost));

    // An observation update advances the version, not the execution identity.
    let failed = Outcome::Failure(failure(FailureCode::InternalFailure));
    reducer.observe(op, failed.clone()).unwrap();
    let updated = reducer.result(1).unwrap().clone();
    assert_ne!(updated, lost);
    reducer.observe(op, failed).unwrap();
    assert_eq!(reducer.result(1), Some(&updated));
    reducer.observe(op, Outcome::Live(live())).unwrap();
    assert_ne!(reducer.result(1), Some(&updated));

    let cutoff = reducer
        .revoke(1, FailureCode::PermissionDenied)
        .unwrap()
        .unwrap();
    reducer.observe(op, Outcome::Live(live())).unwrap();
    assert!(!reducer.settled(op));
    assert!(reducer.result(1).is_none());
    assert!(reducer.settled(cutoff));
    assert_eq!(
        reducer.evaluate(desired, |_| panic!()),
        Ok(Evaluation::<()>::Replay)
    );
    let recovered = reducer.result(1).unwrap().clone();
    assert_eq!(recovered.revision, lost.revision);
    assert!(recovered.version > lost.version);
    assert!(matches!(recovered.outcome, Some(Outcome::Gone(_))));
}

#[test]
fn terminal_fence_precedes_settlement_and_tombstones_never_reuse_keys() {
    let mut reducer = Reducer::new(NonZeroU64::MIN, NonZeroUsize::MIN);
    let Evaluation::Apply(pending, ()) = reducer.evaluate(request(1, 1), |_| Ok(())).unwrap()
    else {
        panic!()
    };
    let retiring = retire(1, 2);
    let Evaluation::<()>::Cutoff(cutoff) =
        reducer.evaluate(retiring.clone(), |_| panic!()).unwrap()
    else {
        panic!()
    };
    reducer.observe(pending, Outcome::Live(live())).unwrap();
    assert_eq!(
        reducer.evaluate(retiring, |_| panic!()),
        Ok(Evaluation::<()>::Replay)
    );
    assert!(reducer.result(1).is_none());
    assert!(!reducer.settled(pending));
    assert!(reducer.settled(cutoff));
    assert!(!reducer.settled(cutoff));
    assert!(matches!(
        reducer.result(1).unwrap().outcome,
        Some(Outcome::Retired(_))
    ));
    assert!(matches!(
        reducer.evaluate::<()>(request(1, 3), |_| panic!()),
        Ok(Evaluation::Replay)
    ));
    assert!(matches!(
        reducer.result(1).unwrap().outcome,
        Some(Outcome::Gone(_))
    ));
    assert_eq!(
        reducer.evaluate(request(2, 1), |_| panic!()),
        Err::<Evaluation<()>, _>(Refusal::Capacity)
    );
}

#[test]
fn a_validation_refusal_is_replayed_without_preparing_an_effect() {
    let mut reducer = Reducer::new(NonZeroU64::MIN, NonZeroUsize::MIN);
    let desired = request(1, u64::MAX);
    let refused = reducer
        .evaluate::<()>(desired.clone(), |_| Err(FailureCode::PermissionDenied))
        .unwrap();
    assert_eq!(refused, Evaluation::Replay);
    let observation = reducer.result(1).unwrap().clone();
    assert!(
        matches!(observation.outcome.as_ref(), Some(Outcome::Failure(error)) if error.code() == FailureCode::PermissionDenied)
    );
    assert_eq!(reducer.evaluate(desired, |_| panic!()), Ok(refused));
    assert_eq!(reducer.result(1), Some(&observation));
    assert_eq!(
        reducer.evaluate(request(1, 1), |_| panic!()),
        Err::<Evaluation<()>, _>(Refusal::Stale)
    );
}
