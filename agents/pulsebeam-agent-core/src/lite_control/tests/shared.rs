use super::*;
use pulsebeam_proto::state::{
    ResourceObservation,
    resource::{Evaluation, Readiness, Reducer},
};
use std::num::NonZeroUsize;

#[test]
fn missed_observation_rechecks_the_exact_revision_without_reapplying() {
    let mut client = LiteControl::default();
    client
        .connect_shared(1, NonZeroU64::MIN, BUDGET, None, at(0))
        .unwrap();
    let voice = client.open_resource().unwrap();
    let sibling = client.open_resource().unwrap();
    client
        .submit(1, intent(voice, 11), Some(instance(1)), at(0))
        .unwrap();
    client
        .submit(1, intent(voice, 12), Some(instance(2)), at(0))
        .unwrap();
    let sent = offer(&mut client, 0).payload;
    let request = datagram::decode_resource_request(&sent, BUDGET).unwrap();
    assert_eq!(request.intent.as_ref().unwrap().revision, 12);
    let mut edge = Reducer::new(NonZeroU64::MIN, NonZeroUsize::new(2).unwrap());
    let Evaluation::Apply(op, ()) = edge.evaluate(request.clone(), |_| Ok(())).unwrap() else {
        panic!()
    };
    let Outcome::Live(live_binding) = live() else {
        panic!()
    };
    assert!(edge.ready(
        op,
        live_binding,
        Readiness {
            carrier: true,
            grant: true,
            matched: true
        }
    ));
    let observation = |edge: &Reducer, resource| {
        datagram::encode_resource_observation(&edge.observation(resource).unwrap(), BUDGET).unwrap()
    };
    let delayed = observation(&edge, voice);
    // The first result goes missing; a sibling's result does not acknowledge it.
    client
        .submit(1, intent(sibling, 1), Some(instance(3)), at(1))
        .unwrap();
    let unrelated = offer(&mut client, 1).payload;
    let unrelated = datagram::decode_resource_request(&unrelated, BUDGET).unwrap();
    assert!(matches!(
        edge.evaluate::<()>(unrelated, |_| Err(FailureCode::PermissionDenied)),
        Ok(Evaluation::Replay(Some(_)))
    ));
    assert!(
        matches!(client.receive(1, &observation(&edge, sibling), at(2)), Some(Update::Resource(result)) if result.resource == sibling)
    );
    assert!(client.poll(at(149)).unwrap().is_none());
    assert_eq!(offer(&mut client, 150).payload, sent);
    assert!(matches!(
        edge.evaluate::<()>(request.clone(), |_| panic!()),
        Ok(Evaluation::Replay(Some(_)))
    ));
    assert!(client.receive(2, &delayed, at(151)).is_none());
    assert!(
        matches!(client.receive(1, &delayed, at(151)), Some(Update::Resource(result)) if result.resource == voice)
    );

    let cutoff = edge
        .revoke(voice, FailureCode::PermissionDenied)
        .unwrap()
        .unwrap();
    assert!(edge.settled(cutoff));
    // The spontaneous update is also lost. The next query returns the latest observation.
    let _ = offer(&mut client, 5002); // sibling's paced recheck
    assert!(client.poll(at(5150)).unwrap().is_none());
    assert_eq!(offer(&mut client, 5151).payload, sent);
    assert!(matches!(
        edge.evaluate::<()>(request, |_| panic!()),
        Ok(Evaluation::Replay(Some(_)))
    ));
    assert!(
        matches!(client.receive(1, &observation(&edge, voice), at(5152)), Some(Update::Resource(result)) if matches!(result.outcome, Some(Outcome::Gone(_))))
    );
    assert!(client.receive(1, &delayed, at(5153)).is_none());
    assert_eq!(
        client.submit(1, intent(voice, 13), None, at(5153)),
        Err(Error::Retiring)
    );
}

#[test]
fn pre_evaluation_refusal_does_not_supply_an_observation_version() {
    use pulsebeam_proto::state::resource_refusal::Reason;

    let mut client = connected();
    let id = client.open_resource().unwrap();
    client.submit_shared(1, intent(id, 2), None, at(0)).unwrap();
    let _ = offer(&mut client, 0);
    let refusal = |generation, revision, reason: Reason| {
        datagram::encode_resource_refusal(
            &ResourceRefusal {
                generation,
                resource: id,
                revision,
                reason: reason.into(),
            },
            BUDGET,
        )
        .unwrap()
    };
    assert!(
        client
            .receive(1, &refusal(epoch(2).get(), 2, Reason::Capacity), at(1))
            .is_none()
    );
    assert!(
        client
            .receive(1, &refusal(epoch(1).get(), 1, Reason::Stale), at(1))
            .is_none()
    );
    let rejected = refusal(epoch(1).get(), 2, Reason::Capacity);
    assert!(matches!(
        client.receive(1, &rejected, at(1)),
        Some(Update::ResourceRefused(_))
    ));
    assert!(client.next_deadline().is_none());
    assert!(client.receive(1, &rejected, at(2)).is_none());
    client.submit_shared(1, intent(id, 3), None, at(3)).unwrap();
    let _ = offer(&mut client, 3);
    let accepted = result(id, 3, 1, live());
    assert!(matches!(
        client.receive(1, &accepted, at(4)),
        Some(Update::Resource(_))
    ));
}

#[test]
fn retirement_fences_delayed_ready_before_writer_confirmation() {
    let mut client = LiteControl::default();
    client
        .connect_shared(1, NonZeroU64::MIN, BUDGET, None, at(0))
        .unwrap();
    let id = client.open_resource().unwrap();
    client.submit_shared(1, intent(id, 1), None, at(0)).unwrap();
    let _ = offer(&mut client, 0);
    client.retire_resource(id, 2, at(1)).unwrap();
    let bytes = offer(&mut client, 1).payload;
    let retire = datagram::decode_resource_request(&bytes, BUDGET).unwrap();
    assert!(matches!(
        retire.intent.unwrap().action,
        Some(Action::Retire(_))
    ));
    let observation = |revision, version, outcome| {
        datagram::encode_resource_observation(
            &ResourceObservation {
                generation: 1,
                result: Some(ControlResult {
                    resource: id,
                    revision,
                    version,
                    outcome: Some(outcome),
                }),
            },
            BUDGET,
        )
        .unwrap()
    };
    assert!(
        client
            .receive(1, &observation(1, 1, live()), at(2))
            .is_none()
    );
    assert!(
        client
            .receive(1, &observation(2, 2, live()), at(2))
            .is_none()
    );
    assert_eq!(offer(&mut client, 151).payload, bytes);
    assert!(matches!(
        client.receive(1, &observation(2, 3, Outcome::Retired(Retired {})), at(152)),
        Some(Update::Resource(_))
    ));
    assert!(
        client
            .receive(1, &observation(1, 1, live()), at(153))
            .is_none()
    );
    assert!(client.open_resource().unwrap() > id);
}
