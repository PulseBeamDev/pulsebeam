use super::*;

#[test]
fn missed_observation_rechecks_the_exact_revision_and_recovers_a_lost_cutoff() {
    let mut client = ResourceControl::default();
    client
        .connect_shared(1, epoch(1), BUDGET, None, at(0))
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
    let delayed = result(voice, 12, 1, live());
    // The first result goes missing; a sibling's result does not acknowledge it.
    client
        .submit(1, intent(sibling, 1), Some(instance(3)), at(1))
        .unwrap();
    let unrelated = offer(&mut client, 1).payload;
    let unrelated = datagram::decode_resource_request(&unrelated, BUDGET).unwrap();
    assert_eq!(unrelated.intent.unwrap().resource, sibling);
    let denied = result(
        sibling,
        1,
        1,
        Outcome::Failure(failure(FailureCode::PermissionDenied)),
    );
    assert!(
        matches!(client.receive(1, &denied, at(2)), Some(Update::Resource(result)) if result.resource == sibling)
    );
    assert!(client.poll(at(149)).unwrap().is_none());
    assert_eq!(offer(&mut client, 150).payload, sent);
    assert!(client.receive(2, &delayed, at(151)).is_none());
    assert!(
        matches!(client.receive(1, &delayed, at(151)), Some(Update::Resource(result)) if result.resource == voice)
    );

    let cutoff = result(
        voice,
        12,
        2,
        Outcome::Gone(failure(FailureCode::PermissionDenied)),
    );
    // The spontaneous update is also lost. The next query returns the latest observation.
    let _ = offer(&mut client, 5002); // sibling's paced recheck
    assert!(client.poll(at(5150)).unwrap().is_none());
    assert_eq!(offer(&mut client, 5151).payload, sent);
    assert!(
        matches!(client.receive(1, &cutoff, at(5152)), Some(Update::Resource(result)) if matches!(result.outcome, Some(Outcome::Gone(_))))
    );
    assert!(client.receive(1, &delayed, at(5153)).is_none());
    assert_eq!(
        client.submit(1, intent(voice, 13), None, at(5153)),
        Err(Error::Retiring)
    );
}

#[test]
fn waiting_preserves_recheck_and_rejects_stale_or_ineligible_receives() {
    let mut client = connected();
    let id = client.open_resource().unwrap();
    let subscribe = |revision, enabled| ControlIntent {
        resource: id,
        revision,
        action: Some(Action::Subscription(wire::ControlSubscription {
            room: ROOM.into(),
            publication_id: "remote".into(),
            profile_id: 1,
            settings: Some(ResourceSettings {
                enabled: Some(enabled),
                receive: None,
            }),
            binding_id: (revision > 1).then_some(11),
        })),
    };
    let binding = ControlLive {
        publication_id: "remote".into(),
        binding_id: 11,
        ..Default::default()
    };
    let waiting =
        |revision, version| result(id, revision, version, Outcome::Waiting(binding.clone()));
    client
        .submit(1, subscribe(1, true), Some(instance(3)), at(0))
        .unwrap();
    let sent = offer(&mut client, 0).payload;
    assert!(client.receive(1, &waiting(1, 1), at(1)).is_some());
    assert!(client.receive(1, &waiting(1, 1), at(2)).is_none());
    for wrong in [
        ControlLive {
            binding_id: 12,
            ..binding.clone()
        },
        ControlLive {
            publication_id: "other".into(),
            ..binding.clone()
        },
    ] {
        assert!(
            client
                .receive(1, &result(id, 1, 99, Outcome::Waiting(wrong)), at(2))
                .is_none()
        );
    }
    // Identical Waiting replies cannot keep a missing source on the fast schedule.
    for due in [151, 451, 1051, 6051] {
        assert!(client.poll(at(due - 1)).unwrap().is_none());
        assert_eq!(offer(&mut client, due).payload, sent);
        assert!(client.receive(1, &waiting(1, 1), at(due)).is_none());
    }
    let live = result(id, 1, 2, Outcome::Live(binding.clone()));
    assert!(client.receive(1, &live, at(6052)).is_some());
    assert!(client.receive(1, &waiting(1, 3), at(6053)).is_some());
    assert!(client.receive(1, &live, at(6054)).is_none());
    // The route recovered, but its unsolicited Live was lost.
    assert_eq!(offer(&mut client, 6203).payload, sent);
    let resumed = result(id, 1, 4, Outcome::Live(binding.clone()));
    assert!(client.receive(1, &resumed, at(6204)).is_some());
    assert!(client.poll(at(6503)).unwrap().is_none());
    client
        .submit(1, subscribe(2, false), None, at(6505))
        .unwrap();
    offer(&mut client, 6505);
    assert!(client.receive(1, &waiting(2, 99), at(6506)).is_none());
    assert!(
        client
            .receive(
                1,
                &result(id, 2, 5, Outcome::Live(binding.clone())),
                at(6506)
            )
            .is_some()
    );
    client.retire_resource(id, 3, at(6507)).unwrap();
    offer(&mut client, 6507);
    assert!(client.receive(1, &waiting(3, 99), at(6508)).is_none());
    assert!(
        client
            .receive(1, &result(id, 3, 6, Outcome::Retired(Retired {})), at(6508))
            .is_some()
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
    let mut client = ResourceControl::default();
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
