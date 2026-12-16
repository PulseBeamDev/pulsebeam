use std::{net::Ipv4Addr, time::Duration};
#[path = "support/isolated.rs"]
mod isolated;
#[path = "support/managed_signaling.rs"]
mod signaling;
use pulsebeam_webrtc_sys::*;
use signaling::Managed;

struct Pair {
    a: Managed,
    b: Managed,
    alice: SessionPeerId,
    bob: SessionPeerId,
    _endpoints: [NetworkEndpoint; 2],
    network: ControlledSimulatedNetwork,
    world: ControlledWorld,
}

fn tick(world: &ControlledWorld, network: &ControlledSimulatedNetwork) {
    assert!(!world.pump(1024).blocked);
    while let Some(packet) = network.next_packet() {
        network.deliver(packet.id).unwrap();
    }
    world.advance(Duration::from_millis(1)).unwrap();
    assert!(!world.pump(1024).blocked);
}

impl Pair {
    fn new(seed: u64) -> Self {
        let world = ControlledWorld::acquire(seed, Duration::from_secs(1)).unwrap();
        let network = world.create_network().unwrap();
        let endpoints = [1, 2].map(|host| {
            network
                .register_endpoint(Ipv4Addr::new(10, 25, 0, host).into())
                .unwrap()
        });
        let mut a = signaling::managed(&world, &endpoints[0]);
        let mut b = signaling::managed(&world, &endpoints[1]);
        let alice = a.create_peer(Default::default()).unwrap();
        let bob = b.create_peer(Default::default()).unwrap();
        Self {
            a,
            b,
            alice,
            bob,
            _endpoints: endpoints,
            network,
            world,
        }
    }

    fn tick(&self) {
        tick(&self.world, &self.network)
    }

    fn negotiate(&mut self) -> Vec<SessionEvent> {
        signaling::negotiate(
            &mut || tick(&self.world, &self.network),
            |_| {},
            &mut self.a,
            self.alice,
            &mut self.b,
            self.bob,
        )
        .1
    }

    fn wait_for_remote_channel(&mut self, mut events: Vec<SessionEvent>) -> SessionChannelId {
        for _ in 0..10_000 {
            for event in events.drain(..) {
                if let SessionEvent::DataChannel { channel, .. } = event {
                    return channel;
                }
            }
            self.tick();
            while let Some(event) = self.b.try_peer_event(self.bob).unwrap() {
                events.push(event);
            }
        }
        panic!("remote data channel did not arrive");
    }

    fn wait_for_open(&mut self, alice: SessionChannelId, bob: SessionChannelId) {
        let mut opened = [false; 2];
        for _ in 0..10_000 {
            self.tick();
            for (flag, (session, channel)) in opened
                .iter_mut()
                .zip([(&mut self.a, alice), (&mut self.b, bob)])
            {
                *flag |= drain_channel(session, channel)
                    .contains(&DataChannelEvent::StateChanged(DataChannelState::Open));
            }
            if opened == [true, true] {
                return;
            }
        }
        panic!("data channels did not open");
    }

    fn open(seed: u64, label: &str) -> (Self, SessionChannelId, SessionChannelId) {
        let mut pair = Self::new(seed);
        let alice = pair
            .a
            .create_channel(pair.alice, label, Default::default())
            .unwrap();
        let events = pair.negotiate();
        let bob = pair.wait_for_remote_channel(events);
        pair.wait_for_open(alice, bob);
        (pair, alice, bob)
    }
}

fn drain_channel<R: SessionRuntime>(
    session: &mut Session<R>,
    channel: SessionChannelId,
) -> Vec<DataChannelEvent> {
    std::iter::from_fn(|| session.try_channel_event(channel).unwrap()).collect()
}

fn exchange_messages(pair: &mut Pair, alice: SessionChannelId, bob: SessionChannelId) {
    let alice_text = DataChannelMessage::text("alice text");
    let alice_binary = DataChannelMessage::binary([0, 1, 2, 255]);
    let bob_text = DataChannelMessage::text("bob text");
    let bob_binary = DataChannelMessage::binary([9, 8, 0, 7]);
    assert_eq!(
        pair.a.send(alice, alice_text.clone()).unwrap(),
        DataChannelSendResult::Sent
    );
    assert_eq!(
        pair.a.send(alice, alice_binary.clone()).unwrap(),
        DataChannelSendResult::Sent
    );
    assert_eq!(
        pair.b.send(bob, bob_text.clone()).unwrap(),
        DataChannelSendResult::Sent
    );
    assert_eq!(
        pair.b.send(bob, bob_binary.clone()).unwrap(),
        DataChannelSendResult::Sent
    );

    let mut at_alice = Vec::new();
    let mut at_bob = Vec::new();
    for _ in 0..10_000 {
        pair.tick();
        for event in drain_channel(&mut pair.a, alice) {
            if let DataChannelEvent::Message(message) = event {
                at_alice.push(message);
            }
        }
        for event in drain_channel(&mut pair.b, bob) {
            if let DataChannelEvent::Message(message) = event {
                at_bob.push(message);
            }
        }
        if at_alice.len() == 2 && at_bob.len() == 2 {
            break;
        }
    }
    assert_eq!(at_alice, [bob_text, bob_binary]);
    assert_eq!(at_bob, [alice_text, alice_binary]);
    assert_eq!(at_alice[0].kind, DataChannelMessageKind::Text);
    assert_eq!(at_alice[1].kind, DataChannelMessageKind::Binary);
}

#[test]
fn remote_and_negotiated_channels_exchange_owned_bytes_deterministically() {
    if isolated::run_in_child(
        "remote_and_negotiated_channels_exchange_owned_bytes_deterministically",
    ) {
        return;
    }

    {
        let mut pair = Pair::new(11);
        let alice = pair
            .a
            .create_channel(pair.alice, "announced", DataChannelConfiguration::default())
            .unwrap();
        assert_eq!(
            pair.a
                .send(alice, DataChannelMessage::text("too early"))
                .unwrap(),
            DataChannelSendResult::NotOpen
        );
        let bob_events = pair.negotiate();
        let bob = pair.wait_for_remote_channel(bob_events);
        assert_eq!(pair.b.channel_label(bob).unwrap(), b"announced");
        let remote_configuration = pair.b.channel_configuration(bob).unwrap();
        assert!(remote_configuration.ordered && remote_configuration.reliable);
        assert!(!remote_configuration.negotiated);
        assert!(remote_configuration.id.is_some());
        pair.wait_for_open(alice, bob);
        exchange_messages(&mut pair, alice, bob);
        pair.a.close_channel(alice).unwrap();
        pair.b.close_channel(bob).unwrap();
    }

    let mut pair = Pair::new(11);
    let configuration = DataChannelConfiguration {
        negotiated: true,
        id: Some(7),
        ..Default::default()
    };
    let alice = pair
        .a
        .create_channel(pair.alice, "negotiated", configuration.clone())
        .unwrap();
    let bob = pair
        .b
        .create_channel(pair.bob, "negotiated", configuration.clone())
        .unwrap();
    pair.negotiate();
    pair.wait_for_open(alice, bob);
    assert_eq!(
        pair.a.channel_configuration(alice).unwrap().id,
        configuration.id
    );
    assert_eq!(
        pair.b.channel_configuration(bob).unwrap().id,
        configuration.id
    );
    exchange_messages(&mut pair, alice, bob);
}

#[test]
fn advisory_notifications_coalesce_while_messages_remain_ordered() {
    if isolated::run_in_child("advisory_notifications_coalesce_while_messages_remain_ordered") {
        return;
    }

    let mut pair = Pair::new(13);
    let configuration = DataChannelConfiguration {
        negotiated: true,
        id: Some(9),
        ..Default::default()
    };
    let alice = pair
        .a
        .create_channel(pair.alice, "advisory", configuration.clone())
        .unwrap();
    let bob = pair
        .b
        .create_channel(pair.bob, "advisory", configuration)
        .unwrap();
    pair.negotiate();
    // Do not consume channel events during connection establishment.
    for _ in 0..10_000 {
        pair.tick();
        if pair.a.channel_state(alice).unwrap() == DataChannelState::Open
            && pair.b.channel_state(bob).unwrap() == DataChannelState::Open
        {
            break;
        }
    }
    assert_eq!(pair.a.channel_state(alice).unwrap(), DataChannelState::Open);
    assert_eq!(pair.b.channel_state(bob).unwrap(), DataChannelState::Open);
    for (session, channel) in [(&mut pair.a, alice), (&mut pair.b, bob)] {
        let events = drain_channel(session, channel);
        assert!(events.contains(&DataChannelEvent::StateChanged(DataChannelState::Open)));
        assert!(events.iter().any(|event| matches!(
            event, DataChannelEvent::MaxMessageSizeChanged { max_message_size } if *max_message_size > 0
        )));
        assert_eq!(events.len(), 2);
    }

    let mut messages = Vec::new();
    for sequence in 0..64u8 {
        assert_eq!(
            pair.a
                .send(alice, DataChannelMessage::binary(vec![sequence; 128]))
                .unwrap(),
            DataChannelSendResult::Sent
        );
        // Await each receive and local queue drain, keeping native progress
        // active without taking Alice's advisory events between sends.
        for _ in 0..10_000 {
            pair.tick();
            for event in drain_channel(&mut pair.b, bob) {
                if let DataChannelEvent::Message(message) = event {
                    messages.push(message);
                }
            }
            if messages.len() == usize::from(sequence) + 1
                && pair.a.channel_buffered_amount(alice).unwrap() == 0
            {
                break;
            }
        }
        assert_eq!(messages.len(), usize::from(sequence) + 1);
        assert_eq!(pair.a.channel_buffered_amount(alice).unwrap(), 0);
    }
    assert_eq!(messages.len(), 64);
    for (sequence, message) in messages.iter().enumerate() {
        assert_eq!(
            message,
            &DataChannelMessage::binary(vec![sequence as u8; 128])
        );
    }
    assert_eq!(pair.a.channel_buffered_amount(alice).unwrap(), 0);
    assert_eq!(
        drain_channel(&mut pair.a, alice),
        [DataChannelEvent::BufferedAmountChanged {
            sent_data_size: 64 * 128
        }]
    );
}

#[test]
fn native_stream_ids_can_be_reused_after_reset() {
    if isolated::run_in_child("native_stream_ids_can_be_reused_after_reset") {
        return;
    }

    let mut pair = Pair::new(14);
    let first = pair
        .a
        .create_channel(pair.alice, "first", Default::default())
        .unwrap();
    let events = pair.negotiate();
    let first_remote = pair.wait_for_remote_channel(events);
    pair.wait_for_open(first, first_remote);
    let sid = pair.a.channel_configuration(first).unwrap().id;
    assert!(sid.is_some());
    assert_eq!(pair.a.channel_error(first).unwrap(), None);
    pair.a.close_channel(first).unwrap();
    pair.a.close_channel(first).unwrap();
    for _ in 0..10_000 {
        pair.tick();
        if pair.a.channel_state(first).unwrap() == DataChannelState::Closed
            && pair.b.channel_state(first_remote).unwrap() == DataChannelState::Closed
        {
            break;
        }
    }
    assert_eq!(
        pair.a.channel_state(first).unwrap(),
        DataChannelState::Closed
    );
    assert_eq!(
        pair.b.channel_state(first_remote).unwrap(),
        DataChannelState::Closed
    );
    assert_eq!(pair.a.channel_error(first).unwrap(), None);
    assert_eq!(pair.b.channel_error(first_remote).unwrap(), None);

    let next = pair
        .a
        .create_channel(pair.alice, "next", Default::default())
        .unwrap();
    let next_remote = pair.wait_for_remote_channel(Vec::new());
    pair.wait_for_open(next, next_remote);
    assert_eq!(pair.a.channel_configuration(next).unwrap().id, sid);
    assert_eq!(pair.b.channel_configuration(next_remote).unwrap().id, sid);
    assert_eq!(pair.a.channel_label(next).unwrap(), b"next");
    exchange_messages(&mut pair, next, next_remote);
}

#[test]
fn native_observer_registration_preserves_ordered_delivery() {
    if isolated::run_in_child("native_observer_registration_preserves_ordered_delivery") {
        return;
    }
    let (mut pair, alice, bob) = Pair::open(16, "observation");
    pair.b.set_channel_event_observation(bob, false).unwrap();
    let expected: Vec<_> = (0..3)
        .map(|index| DataChannelMessage::binary([index]))
        .collect();
    for message in &expected {
        assert_eq!(
            pair.a.send(alice, message.clone()).unwrap(),
            DataChannelSendResult::Sent
        );
    }
    for _ in 0..1_000 {
        pair.tick();
    }
    assert!(drain_channel(&mut pair.b, bob).is_empty());
    assert_eq!(pair.b.channel_state(bob).unwrap(), DataChannelState::Open);
    assert_eq!(pair.b.channel_error(bob).unwrap(), None);
    pair.b.set_channel_event_observation(bob, true).unwrap();
    pair.b.set_channel_event_observation(bob, true).unwrap();
    let mut received = Vec::new();
    for _ in 0..10_000 {
        pair.tick();
        for event in drain_channel(&mut pair.b, bob) {
            if let DataChannelEvent::Message(message) = event {
                received.push(message);
            }
        }
        if received.len() == expected.len() {
            break;
        }
    }
    assert_eq!(received, expected);
}

#[test]
fn owned_receive_inbox_bounds_count_and_bytes_without_closing_native_channel() {
    if isolated::run_in_child(
        "owned_receive_inbox_bounds_count_and_bytes_without_closing_native_channel",
    ) {
        return;
    }
    let (mut pair, alice, bob) = Pair::open(19, "bounded");
    let limits = Managed::channel_receive_queue_limits();
    assert!(limits.max_messages > 0 && limits.max_bytes >= 64 * 1024);
    let mut delivered = 0u32;
    for size in [4, 64 * 1024, 0] {
        let capacity = limits
            .max_bytes
            .checked_div(size)
            .map_or(limits.max_messages, |count| limits.max_messages.min(count));
        let total = capacity + 3;
        for index in 0..total {
            let mut payload = vec![0xa5; size];
            if size >= 4 {
                payload[..4].copy_from_slice(&(index as u32).to_be_bytes());
            }
            assert_eq!(
                pair.a
                    .send(alice, DataChannelMessage::binary(payload))
                    .unwrap(),
                DataChannelSendResult::Sent
            );
            delivered += 1;
            for _ in 0..10_000 {
                pair.tick();
                if pair.b.channel_counters(bob).unwrap().messages_received == delivered {
                    break;
                }
            }
            assert_eq!(
                pair.b.channel_counters(bob).unwrap().messages_received,
                delivered
            );
        }
        let mut messages = Vec::new();
        let mut dropped = (0, 0);
        for event in drain_channel(&mut pair.b, bob) {
            match event {
                DataChannelEvent::Message(message) => messages.push(message),
                DataChannelEvent::MessagesDropped { messages, bytes } => {
                    dropped.0 += messages;
                    dropped.1 += bytes;
                }
                _ => {}
            }
        }
        assert_eq!(messages.len(), capacity);
        assert_eq!(dropped, (3, 3 * size as u64));
        for (index, message) in messages.into_iter().enumerate() {
            assert_eq!(message.kind, DataChannelMessageKind::Binary);
            assert_eq!(message.bytes.len(), size);
            if size >= 4 {
                assert_eq!(&message.bytes[..4], &(index as u32).to_be_bytes());
            }
        }
        assert_eq!(pair.b.channel_state(bob).unwrap(), DataChannelState::Open);
        assert_eq!(pair.b.channel_error(bob).unwrap(), None);
        assert!(pair.b.try_channel_event(bob).unwrap().is_none());
    }
    // An overflow notification survives peer close even though close retires
    // undelivered messages.
    for _ in 0..limits.max_messages + 1 {
        assert_eq!(
            pair.a.send(alice, DataChannelMessage::binary([])).unwrap(),
            DataChannelSendResult::Sent
        );
        delivered += 1;
        for _ in 0..10_000 {
            pair.tick();
            if pair.b.channel_counters(bob).unwrap().messages_received == delivered {
                break;
            }
        }
        assert_eq!(
            pair.b.channel_counters(bob).unwrap().messages_received,
            delivered
        );
    }
    pair.b.close_peer(pair.bob).unwrap();
    assert_eq!(pair.b.channel_state(bob).unwrap(), DataChannelState::Closed);
    let events = drain_channel(&mut pair.b, bob);
    assert!(events.contains(&DataChannelEvent::MessagesDropped {
        messages: 1,
        bytes: 0
    }));
    assert!(events.contains(&DataChannelEvent::StateChanged(DataChannelState::Closed)));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, DataChannelEvent::Message(_)))
    );
}

#[test]
fn native_pre_observer_overflow_is_an_owned_resource_error() {
    if isolated::run_in_child("native_pre_observer_overflow_is_an_owned_resource_error") {
        return;
    }
    let (mut pair, alice, bob) = Pair::open(15, "unobserved");
    assert_eq!(pair.a.channel_error(alice).unwrap(), None);
    pair.b.set_channel_event_observation(bob, false).unwrap();
    pair.b.set_channel_event_observation(bob, false).unwrap();

    // Unregister Bob's native observer without creating another receive policy.
    // Exercise the pinned engine's own 16 MiB pre-observer queue, not a Rust
    // inbox cap or a consumer-credit implementation.
    let payload = vec![0xa5; 64 * 1024];
    let mut accepted = 0u64;
    while accepted <= Managed::channel_send_queue_capacity() + payload.len() as u64 {
        if pair.b.channel_state(bob).unwrap() == DataChannelState::Closed {
            break;
        }
        assert_eq!(
            pair.a
                .send(alice, DataChannelMessage::binary(payload.clone()))
                .unwrap(),
            DataChannelSendResult::Sent
        );
        accepted += payload.len() as u64;
        for _ in 0..10_000 {
            pair.tick();
            if pair.a.channel_buffered_amount(alice).unwrap() == 0
                || pair.a.channel_state(alice).unwrap() == DataChannelState::Closed
            {
                break;
            }
        }
        assert!(
            pair.a.channel_buffered_amount(alice).unwrap() == 0
                || pair.a.channel_state(alice).unwrap() == DataChannelState::Closed
        );
    }
    assert!(accepted > Managed::channel_send_queue_capacity());
    for _ in 0..10_000 {
        pair.tick();
        if pair.b.channel_state(bob).unwrap() == DataChannelState::Closed {
            break;
        }
    }
    assert_eq!(pair.b.channel_state(bob).unwrap(), DataChannelState::Closed);
    let error = pair
        .b
        .channel_error(bob)
        .unwrap()
        .expect("native pre-observer overflow must report an error");
    assert_eq!(error.kind, PeerErrorKind::ResourceExhausted);
    assert_eq!(error.detail, None);
    assert_eq!(error.sctp_cause_code, None);
    assert!(!error.message.is_empty());
    pair.b.set_channel_event_observation(bob, true).unwrap();
    assert_eq!(
        drain_channel(&mut pair.b, bob),
        [DataChannelEvent::StateChanged(DataChannelState::Closed)]
    );
    assert_eq!(pair.b.channel_error(bob).unwrap(), Some(error.clone()));
    drop(pair);
    assert_eq!(error.kind, PeerErrorKind::ResourceExhausted);
    assert!(!error.to_string().is_empty());
}

#[test]
fn remote_arrivals_are_bounded_and_close_preserves_pending_stats() {
    if isolated::run_in_child("remote_arrivals_are_bounded_and_close_preserves_pending_stats") {
        return;
    }
    let (mut pair, _, _) = Pair::open(919, "initial");
    while pair.b.try_peer_event(pair.bob).unwrap().is_some() {}
    for _ in 0..129 {
        pair.a
            .create_channel(pair.alice, "queued", Default::default())
            .unwrap();
    }
    for _ in 0..5000 {
        pair.tick();
        if pair
            .b
            .peer_event_observation(pair.bob)
            .unwrap()
            .dropped_control_events
            > 0
        {
            break;
        }
    }
    let full = pair.b.peer_event_observation(pair.bob).unwrap();
    assert_eq!(full.dropped_control_events, 1);
    assert_eq!(full.retained_control_events, 128);
    let stats = pair.b.request_stats(pair.bob).unwrap();
    assert!(
        matches!(pair.b.try_peer_event(pair.bob).unwrap(), Some(SessionEvent::DataChannel { label, .. }) if label == b"queued")
    );
    let pending = pair.b.peer_event_observation(pair.bob).unwrap();
    assert_eq!(pending.retained_control_events, 127);
    assert_eq!(pending.pending_operations, 1);
    pair.b.close_peer(pair.bob).unwrap();
    assert_eq!(
        pair.b
            .peer_event_observation(pair.bob)
            .unwrap()
            .retained_control_events,
        0
    );
    match pair.b.try_peer_event(pair.bob).unwrap().unwrap() {
        SessionEvent::OperationComplete(done) => {
            assert_eq!(done.operation_id, stats);
            assert!(done.result.is_err());
        }
        SessionEvent::Stats(report) => assert_eq!(report.operation_id, stats),
        _ => panic!("missing terminal stats event"),
    }
    assert!(matches!(
        pair.b.try_peer_event(pair.bob).unwrap(),
        Some(SessionEvent::Closed)
    ));
    assert!(!pair.world.pump(1024).blocked);
    assert!(pair.b.try_peer_event(pair.bob).unwrap().is_none());
}

#[test]
fn close_and_drop_orders_quiesce_observers_and_reject_sends() {
    if isolated::run_in_child("close_and_drop_orders_quiesce_observers_and_reject_sends") {
        return;
    }
    {
        let (mut pair, alice, _bob) = Pair::open(12, "teardown");

        assert_eq!(
            pair.a
                .send(
                    alice,
                    DataChannelMessage::binary(vec![
                        0;
                        Managed::channel_send_queue_capacity() as usize
                            + 1
                    ])
                )
                .unwrap(),
            DataChannelSendResult::Backpressure
        );
        assert_eq!(
            pair.a
                .send(alice, DataChannelMessage::binary(vec![42; 64 * 1024]))
                .unwrap(),
            DataChannelSendResult::Sent
        );
        pair.a.close_channel(alice).unwrap();
        assert_eq!(
            pair.a
                .send(alice, DataChannelMessage::text("during close"))
                .unwrap(),
            DataChannelSendResult::NotOpen
        );

        let mut saw_terminal = false;
        for _ in 0..10_000 {
            pair.tick();
            for event in drain_channel(&mut pair.a, alice) {
                assert!(
                    !saw_terminal,
                    "event arrived after terminal close: {event:?}"
                );
                saw_terminal = matches!(
                    event,
                    DataChannelEvent::StateChanged(DataChannelState::Closed)
                );
            }
            if saw_terminal {
                break;
            }
        }
        assert!(saw_terminal);
        // Dispatch pending close timers after jumping across the original 2,000s
        // virtual horizon, rather than spinning on the host scheduler.
        pair.world.advance(Duration::from_secs(2000)).unwrap();
        pair.tick();
        assert!(pair.a.try_channel_event(alice).unwrap().is_none());

        pair.a.close_peer(pair.alice).unwrap();
        assert_eq!(
            pair.a.channel_state(alice).unwrap(),
            DataChannelState::Closed
        );
    }
    for peer_first in [false, true] {
        let mut session = Session::new(Default::default()).unwrap();
        for _ in 0..16 {
            let peer = session.create_peer(Default::default()).unwrap();
            let channel = session
                .create_channel(peer, "partial", Default::default())
                .unwrap();
            if peer_first {
                session.close_peer(peer).unwrap();
                session.close_channel(channel).unwrap();
            }
            session.release_channel(channel);
            assert!(session.try_channel_event(channel).is_err());
            if !peer_first {
                session.close_peer(peer).unwrap();
            }
        }
    }
}

#[test]
fn native_defaults_signed_reliability_and_byte_metadata_are_not_normalized_in_rust() {
    let mut session = Session::new(Default::default()).unwrap();
    let peer = session.create_peer(Default::default()).unwrap();
    let implicit = session
        .create_channel_bytes(peer, b"implicit", None)
        .unwrap();
    let explicit = session
        .create_channel(peer, "explicit", Default::default())
        .unwrap();
    assert_eq!(
        session.channel_configuration(implicit).unwrap(),
        session.channel_configuration(explicit).unwrap()
    );
    assert!(session.channel_configuration(implicit).unwrap().reliable);
    for (index, (time, retries, expected_time, expected_retries)) in [
        (Some(-5), Some(i32::MAX), None, Some(65535)),
        (Some(i32::MAX), Some(-5), Some(65535), None),
        (Some(-5), Some(-7), None, None),
        (None, Some(0), None, Some(0)),
    ]
    .into_iter()
    .enumerate()
    {
        let value = session
            .create_channel_bytes(
                peer,
                b"signed\xff\0",
                Some(DataChannelConfiguration {
                    negotiated: true,
                    id: Some(100 + index as i32),
                    max_retransmit_time_ms: time,
                    max_retransmits: retries,
                    protocol: b"opaque\x80\0".to_vec(),
                    ..Default::default()
                }),
            )
            .unwrap();
        let snapshot = session.channel_configuration(value).unwrap();
        assert_eq!(snapshot.max_retransmit_time_ms, expected_time);
        assert_eq!(snapshot.max_retransmits, expected_retries);
        assert_eq!(
            snapshot.reliable,
            expected_time.is_none() && expected_retries.is_none()
        );
        assert_eq!(snapshot.protocol, b"opaque\x80\0");
        assert_eq!(session.channel_label(value).unwrap(), b"signed\xff\0");
    }
    let ignored = session
        .create_channel_bytes(
            peer,
            b"ignored",
            Some(DataChannelConfiguration {
                id: Some(i32::MIN),
                ..Default::default()
            }),
        )
        .unwrap();
    assert_eq!(session.channel_configuration(ignored).unwrap().id, None);
    let rejected = session
        .create_channel_bytes(
            peer,
            b"rejected",
            Some(DataChannelConfiguration {
                max_retransmit_time_ms: Some(1),
                max_retransmits: Some(1),
                ..Default::default()
            }),
        )
        .unwrap_err();
    assert_eq!(rejected.kind, PeerErrorKind::InvalidParameter);
    assert!(!rejected.message.is_empty());
    session.close_peer(peer).unwrap();
    let rejected = session
        .create_channel_bytes(peer, b"closed", None)
        .unwrap_err();
    assert_eq!(rejected.kind, PeerErrorKind::InvalidState);
    assert!(!rejected.message.is_empty());
}

#[test]
fn native_channel_metadata_and_stats_retain_bytes_across_actual_exchange() {
    if isolated::run_in_child(
        "native_channel_metadata_and_stats_retain_bytes_across_actual_exchange",
    ) {
        return;
    }

    let mut pair = Pair::new(25);
    let label = b"wire\xff\0\x80";
    let protocol = b"application\xfe\0";
    let alice = pair
        .a
        .create_channel_bytes(
            pair.alice,
            label,
            Some(DataChannelConfiguration {
                max_retransmit_time_ms: Some(-1),
                max_retransmits: Some(i32::MAX),
                protocol: protocol.to_vec(),
                ..Default::default()
            }),
        )
        .unwrap();
    let events = pair.negotiate();
    let bob = pair.wait_for_remote_channel(events);
    pair.wait_for_open(alice, bob);
    for (session, value) in [(&mut pair.a, alice), (&mut pair.b, bob)] {
        assert_eq!(session.channel_label(value).unwrap(), label);
        let snapshot = session.channel_configuration(value).unwrap();
        assert_eq!(snapshot.protocol, protocol);
        assert_eq!(snapshot.max_retransmit_time_ms, None);
        assert_eq!(snapshot.max_retransmits, Some(65535));
        assert!(!snapshot.reliable);
    }
    exchange_messages(&mut pair, alice, bob);
    let operation = pair.b.request_stats(pair.bob).unwrap();
    let mut snapshot = None;
    for _ in 0..10_000 {
        pair.tick();
        if let Some(SessionEvent::Stats(value)) = pair.b.try_peer_event(pair.bob).unwrap()
            && value.operation_id == operation
        {
            snapshot = Some(value);
            break;
        }
    }
    assert!(snapshot.expect("native stats result").records().iter().any(|record| matches!(record,
        pulsebeam_webrtc_sys::PeerStatsRecord::DataChannel(value)
        if value.label.as_deref() == Some(label.as_slice()) && value.protocol.as_deref() == Some(protocol.as_slice()))));
}

#[test]
fn invalid_data_channel_configuration_is_explicit() {
    let mut session = Session::new(Default::default()).unwrap();
    let peer = session.create_peer(Default::default()).unwrap();

    // SCTP reserves 65535. Keep the owned native validation outcome rather
    // than treating arbitrary integer inputs as an admitted stream-id range.
    assert_eq!(
        session
            .create_channel(
                peer,
                "reserved-id",
                DataChannelConfiguration {
                    negotiated: true,
                    id: Some(i32::from(u16::MAX)),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .kind,
        PeerErrorKind::InvalidRange
    );
    // The native engine admits a negotiated channel without an assigned id.
    // It will allocate the stream id when the DTLS role becomes known.
    let channel = session
        .create_channel(
            peer,
            "native-assigned",
            DataChannelConfiguration {
                negotiated: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(session.channel_configuration(channel).unwrap().id, None);
    let inband = session
        .create_channel(
            peer,
            "native-inband",
            DataChannelConfiguration {
                id: Some(42),
                ..Default::default()
            },
        )
        .unwrap();
    // Upstream intentionally ignores an id for in-band negotiation.
    assert_eq!(session.channel_configuration(inband).unwrap().id, None);
    for (id, priority) in [(13, 17), (15, u16::MAX)] {
        let config = DataChannelConfiguration {
            ordered: false,
            max_retransmit_time_ms: Some(0),
            protocol: "opaque/application-protocol".into(),
            negotiated: true,
            id: Some(id),
            priority: Some(pulsebeam_webrtc_sys::DataChannelPriority::Custom(priority)),
            ..Default::default()
        };
        let channel = session.create_channel(peer, "custom", config).unwrap();
        assert_eq!(
            session.channel_configuration(channel).unwrap(),
            DataChannelSnapshot {
                reliable: false,
                ordered: false,
                max_retransmit_time_ms: Some(0),
                max_retransmits: None,
                protocol: b"opaque/application-protocol".to_vec(),
                negotiated: true,
                id: Some(id),
                priority: DataChannelPriority::Custom(priority),
            }
        );
    }
}

#[test]
fn async_native_completion_size_and_counters() {
    if isolated::run_in_child("async_native_completion_size_and_counters") {
        return;
    }

    let mut pair = Pair::new(20);
    let alice = pair
        .a
        .create_channel(pair.alice, "async", Default::default())
        .unwrap();
    let events = pair.negotiate();
    let bob = pair.wait_for_remote_channel(events);
    // Collect negotiation advisories while waiting for open. The shared
    // wait_for_open helper drains these events as well as state changes.
    let mut limits = Vec::new();
    for _ in 0..10_000 {
        pair.tick();
        for event in drain_channel(&mut pair.a, alice) {
            if let DataChannelEvent::MaxMessageSizeChanged { max_message_size } = event {
                limits.push(max_message_size);
            }
        }
        if pair.a.channel_state(alice).unwrap() == DataChannelState::Open
            && pair.b.channel_state(bob).unwrap() == DataChannelState::Open
        {
            break;
        }
    }
    assert_eq!(pair.a.channel_state(alice).unwrap(), DataChannelState::Open);
    assert_eq!(pair.b.channel_state(bob).unwrap(), DataChannelState::Open);
    assert_eq!(limits.len(), 1);
    let limit = usize::try_from(limits[0]).unwrap();
    assert!(limit > 0);
    assert!(pair.a.channel_configuration(alice).unwrap().reliable);
    assert_eq!(
        pair.a.channel_counters(alice).unwrap(),
        DataChannelCounters::default()
    );
    pair.a.set_channel_event_observation(alice, false).unwrap();
    let first = pair
        .a
        .send_async(alice, DataChannelMessage::text("hello"))
        .unwrap();
    let second = pair
        .a
        .send_async(alice, DataChannelMessage::binary([1, 2, 3]))
        .unwrap();
    let mut completed = std::collections::HashMap::new();
    let mut received = Vec::new();
    for _ in 0..10_000 {
        pair.tick();
        for event in drain_channel(&mut pair.a, alice) {
            if let DataChannelEvent::SendComplete(done) = event {
                assert!(completed.insert(done.send_id, done.result).is_none());
            }
        }
        for event in drain_channel(&mut pair.b, bob) {
            if let DataChannelEvent::Message(message) = event {
                received.push(message);
            }
        }
        if completed.len() == 2 && received.len() == 2 {
            break;
        }
    }
    assert_eq!(completed.remove(&first), Some(Ok(())));
    assert_eq!(completed.remove(&second), Some(Ok(())));
    assert_eq!(
        received,
        [
            DataChannelMessage::text("hello"),
            DataChannelMessage::binary([1, 2, 3])
        ]
    );
    assert_eq!(pair.a.channel_counters(alice).unwrap().messages_sent, 2);
    assert_eq!(pair.a.channel_counters(alice).unwrap().bytes_sent, 8);
    assert_eq!(pair.b.channel_counters(bob).unwrap().messages_received, 2);
    assert_eq!(pair.b.channel_counters(bob).unwrap().bytes_received, 8);

    // The pinned SCTP engine reports oversized messages as a network failure
    // and closes the channel. Observe that native result, not a fabricated
    // InvalidRange error, after the valid sends have reached the receiver.
    let oversized = pair
        .a
        .send_async(alice, DataChannelMessage::binary(vec![0; limit + 1]))
        .unwrap();
    let mut rejection = None;
    for _ in 0..10_000 {
        pair.tick();
        for event in drain_channel(&mut pair.a, alice) {
            if let DataChannelEvent::SendComplete(done) = event {
                assert_eq!(done.send_id, oversized);
                assert!(rejection.replace(done.result).is_none());
            }
        }
        if rejection.is_some() {
            break;
        }
    }
    match rejection.unwrap().unwrap_err() {
        DataChannelSendError::Native(error) => {
            assert_eq!(error.kind, PeerErrorKind::Network);
            assert!(!error.message.is_empty());
        }
        error => panic!("expected native size rejection, got {error:?}"),
    }
    assert_eq!(pair.a.channel_counters(alice).unwrap().messages_sent, 2);
    assert_eq!(
        pair.a.channel_error(alice).unwrap().unwrap().kind,
        PeerErrorKind::Network
    );
    pair.a.close_channel(alice).unwrap();
    for _ in 0..10_000 {
        pair.tick();
        if pair.a.channel_state(alice).unwrap() == DataChannelState::Closed {
            break;
        }
    }
    assert_eq!(
        pair.a.channel_state(alice).unwrap(),
        DataChannelState::Closed
    );
    let closed = pair
        .a
        .send_async(alice, DataChannelMessage::text("closed"))
        .unwrap();
    for _ in 0..10_000 {
        pair.tick();
        if let Some(DataChannelEvent::SendComplete(done)) = pair.a.try_channel_event(alice).unwrap()
        {
            assert_eq!(done.send_id, closed);
            assert!(done.result.is_err());
            return;
        }
    }
    panic!("closed send never settled");
}

#[test]
fn async_admission_and_native_completions_are_bounded_until_observed() {
    let mut session = Session::new(Default::default()).unwrap();
    let peer = session.create_peer(Default::default()).unwrap();
    let channel = session
        .create_channel(peer, "detached", Default::default())
        .unwrap();

    let mut admitted = std::collections::HashSet::new();
    for _ in 0..64 {
        assert!(
            admitted.insert(
                session
                    .send_async(channel, DataChannelMessage::binary([1]))
                    .unwrap()
            )
        );
    }
    assert_eq!(
        session
            .send_async(channel, DataChannelMessage::binary([2]))
            .unwrap_err()
            .kind,
        PeerErrorKind::ResourceExhausted
    );
    assert_eq!(
        session
            .send_async(
                channel,
                DataChannelMessage::binary(vec![
                    0;
                    Session::<ThreadedRuntime>::channel_send_queue_capacity()
                        as usize
                        + 1
                ])
            )
            .unwrap_err()
            .kind,
        PeerErrorKind::ResourceExhausted
    );
    let settle = |session: &mut Session, admitted: &mut std::collections::HashSet<_>| {
        // The synchronous getter fences the SDK network queue used by SendAsync.
        assert_eq!(session.channel_buffered_amount(channel).unwrap(), 0);
        for event in drain_channel(session, channel) {
            if let DataChannelEvent::SendComplete(done) = event {
                assert!(
                    admitted.remove(&done.send_id),
                    "duplicate or unknown result"
                );
                assert_eq!(
                    done.result,
                    Err(DataChannelSendError::Native(DataChannelError {
                        kind: PeerErrorKind::InvalidState,
                        message: vec![],
                        detail: None,
                        sctp_cause_code: None,
                    }))
                );
            }
        }
        assert!(admitted.is_empty(), "missing completions: {admitted:?}");
    };
    settle(&mut session, &mut admitted);
    assert!(
        admitted.insert(
            session
                .send_async(channel, DataChannelMessage::binary([3]))
                .unwrap()
        )
    );
    settle(&mut session, &mut admitted);
}
