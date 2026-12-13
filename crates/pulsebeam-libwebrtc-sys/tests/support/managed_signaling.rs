use pulsebeam_webrtc_sys::*;

pub type Managed = Session<ManagedRuntime>;

pub fn managed(world: &ControlledWorld, endpoint: &NetworkEndpoint) -> Managed {
    let runtime = world.runtime().unwrap().with_endpoint(endpoint).unwrap();
    Session::with_runtime(runtime, Default::default())
        .build()
        .unwrap()
}

pub fn completed(
    tick: &mut impl FnMut(),
    session: &mut Managed,
    peer: SessionPeerId,
    operation: OperationId,
    events: &mut Vec<SessionEvent>,
) -> Option<SessionDescription> {
    for _ in 0..10_000 {
        while let Some(event) = session.try_peer_event(peer).unwrap() {
            match event {
                SessionEvent::OperationComplete(done) if done.operation_id == operation => {
                    return done.result.unwrap();
                }
                side => events.push(side),
            }
        }
        tick();
    }
    panic!(
        "operation {} did not complete on the driver",
        operation.get()
    );
}

pub fn start_gathering(
    tick: &mut impl FnMut(),
    session: &mut Managed,
    peer: SessionPeerId,
) -> (OperationId, Vec<SessionEvent>) {
    let mut events = Vec::new();
    let operation = session.create_offer(peer).unwrap();
    let offer = completed(tick, session, peer, operation, &mut events).unwrap();
    assert_eq!(offer.kind, SessionDescriptionType::Offer);
    (session.set_local_description(peer, offer).unwrap(), events)
}

pub fn gathered(
    tick: &mut impl FnMut(),
    session: &mut Managed,
    peer: SessionPeerId,
    events: &mut Vec<SessionEvent>,
) -> SessionDescription {
    for _ in 0..10_000 {
        while let Some(event) = session.try_peer_event(peer).unwrap() {
            events.push(event);
        }
        // On restart the sampled state can still describe the previous gathering.
        if events.iter().any(|event| {
            matches!(
                event,
                SessionEvent::IceGatheringStateChanged(IceGatheringState::Complete)
            )
        }) {
            let descriptions = session.descriptions(peer).unwrap();
            let sdp = descriptions
                .pending_local
                .or(descriptions.current_local)
                .unwrap();
            assert!(
                sdp.sdp.contains("a=candidate:"),
                "ICE produced no candidate"
            );
            return sdp;
        }
        tick();
    }
    panic!("ICE gathering did not complete on the driver");
}

pub fn negotiate(
    tick: &mut impl FnMut(),
    check: impl Fn(&str),
    a: &mut Managed,
    alice: SessionPeerId,
    b: &mut Managed,
    bob: SessionPeerId,
) -> (Vec<SessionEvent>, Vec<SessionEvent>) {
    let mut right = Vec::new();
    let first = a.descriptions(alice).unwrap().current_local.is_none();
    let (id, mut left) = start_gathering(tick, a, alice);
    completed(tick, a, alice, id, &mut left);
    let offer = gathered(tick, a, alice, &mut left);
    assert!(offer.sdp.contains("m=application"));
    assert_eq!(offer.kind, SessionDescriptionType::Offer);
    assert!(offer.sdp.contains("a=fingerprint:sha-256 "));
    check(&offer.sdp);
    assert_eq!(
        a.descriptions(alice).unwrap().current_local.is_none(),
        first
    );
    let id = b.set_remote_description(bob, offer).unwrap();
    completed(tick, b, bob, id, &mut right);
    let remote = b.descriptions(bob).unwrap();
    assert!(remote.pending_remote.is_some());
    assert_eq!(remote.current_remote.is_none(), first);
    let id = b.create_answer(bob).unwrap();
    let answer = completed(tick, b, bob, id, &mut right).unwrap();
    let id = b.set_local_description(bob, answer).unwrap();
    completed(tick, b, bob, id, &mut right);
    let answer = gathered(tick, b, bob, &mut right);
    assert_eq!(answer.kind, SessionDescriptionType::Answer);
    assert!(answer.sdp.contains("a=fingerprint:sha-256 "));
    check(&answer.sdp);
    let id = a.set_remote_description(alice, answer).unwrap();
    completed(tick, a, alice, id, &mut left);
    for descriptions in [a.descriptions(alice).unwrap(), b.descriptions(bob).unwrap()] {
        assert!(descriptions.current_local.is_some() && descriptions.current_remote.is_some());
        assert!(descriptions.pending_local.is_none() && descriptions.pending_remote.is_none());
    }
    (left, right)
}
