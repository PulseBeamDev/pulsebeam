use super::common::{LinkProfile, LocalNodeSim, Participant, Reorder, Room, Step};
use pulsebeam_agent_native::agent_core::DataDelivery;
use std::time::Duration;

/// Validates end-to-end data-channel pub/sub forwarding through the SFU.
#[test]
fn data_channel_pubsub_forwarding_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room-data")
                .with_participant(Participant::data_participant("pub"))
                .with_participant(Participant::data_participant("sub"))
                .with_participant(Participant::data_participant("sub2")),
        )
        .run(vec![
            Step::DeclarePublishTopic {
                mode: DataDelivery::Latest,
                description: "Publisher declares topic",
                participant: "pub",
                topic: "sim_topic",
            },
            Step::DeclareSubscribeTopic {
                mode: DataDelivery::Latest,
                description: "Subscriber selects the latest mode",
                participant: "sub",
                topic: "sim_topic",
            },
            Step::Run {
                description: "Let data-channel setup complete",
                duration: Duration::from_millis(500),
            },
            Step::PublishData {
                mode: DataDelivery::Latest,
                description: "Publisher sends payload",
                participant: "pub",
                topic: "sim_topic",
                data: b"hello-data-channel",
            },
            Step::Run {
                description: "Let payload travel through SFU to subscriber",
                duration: Duration::from_millis(200),
            },
            Step::CheckDataReceived {
                description: "Subscriber received the payload",
                participant: "sub",
                topic: "sim_topic",
                expected: b"hello-data-channel",
            },
            Step::CheckDataCount {
                description: "Subscriber received exactly one payload",
                participant: "sub",
                topic: "sim_topic",
                expected: 1,
            },
            // The bystander. `sub2` is in the room and never subscribed, so delivery to it would
            // be the SFU sending a topic to someone who did not ask for it. Nothing asserted this
            // before, and a plan that creates a participant it never checks is how the
            // cross-worker fanout defect stayed green.
            Step::CheckDataNotReceived {
                description: "A participant that never subscribed receives nothing",
                participant: "sub2",
                topic: "sim_topic",
                excluded: b"hello-data-channel",
            },
            Step::CheckDataCount {
                description: "A participant that never subscribed receives zero payloads",
                participant: "sub2",
                topic: "sim_topic",
                expected: 0,
            },
        ]);
}

#[test]
fn data_channel_does_not_loop_back_to_publisher_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room-data-no-loopback")
                .with_participant(Participant::data_participant("publisher"))
                .with_participant(Participant::data_participant("subscriber")),
        )
        .run(vec![
            Step::DeclarePublishTopic {
                mode: DataDelivery::Latest,
                description: "Publisher declares the topic",
                participant: "publisher",
                topic: "no_loopback",
            },
            Step::DeclareSubscribeTopic {
                mode: DataDelivery::Latest,
                description: "Publisher opens a receive subscription to the same topic",
                participant: "publisher",
                topic: "no_loopback",
            },
            Step::DeclareSubscribeTopic {
                mode: DataDelivery::Latest,
                description: "A second participant subscribes to the topic",
                participant: "subscriber",
                topic: "no_loopback",
            },
            Step::Run {
                description: "Install both subscriptions",
                duration: Duration::from_secs(2),
            },
            Step::PublishData {
                mode: DataDelivery::Latest,
                description: "Publisher sends one payload",
                participant: "publisher",
                topic: "no_loopback",
                data: b"must-not-return",
            },
            Step::Run {
                description: "Deliver the payload",
                duration: Duration::from_millis(500),
            },
            Step::CheckDataReceived {
                description: "The other participant receives the payload",
                participant: "subscriber",
                topic: "no_loopback",
                expected: b"must-not-return",
            },
            Step::CheckDataCount {
                description: "The publisher receives no looped-back payload",
                participant: "publisher",
                topic: "no_loopback",
                expected: 0,
            },
            Step::CheckDataCount {
                description: "The subscriber receives exactly one payload",
                participant: "subscriber",
                topic: "no_loopback",
                expected: 1,
            },
        ]);
}

/// Long per-mode labels retain independent same-label publisher tracks.
#[test]
fn latest_and_lossy_preserve_same_label_fanin_without_cross_delivery() {
    const LATEST_TOPIC: &str = "latest-12345678901234567890123456789";
    const LOSSY_TOPIC: &str = "lossy-123456789012345678901234567890";
    let mut room = Room::new("data-modes");
    for name in ["pub-a", "pub-b", "latest-sub", "lossy-sub", "all-sub"] {
        room = room.with_participant(Participant::data_participant(name));
    }
    let modes = [
        (
            DataDelivery::Latest,
            LATEST_TOPIC,
            "latest-sub",
            b"latest-a".as_slice(),
            b"latest-b".as_slice(),
        ),
        (
            DataDelivery::Unreliable,
            LOSSY_TOPIC,
            "lossy-sub",
            b"lossy-a".as_slice(),
            b"lossy-b".as_slice(),
        ),
    ];
    let mut plan = Vec::new();
    for (mode, topic, subscriber, _, _) in modes {
        for publisher in ["pub-a", "pub-b"] {
            plan.push(Step::DeclarePublishTopic {
                description: "same per-mode label, independent publisher",
                participant: publisher,
                topic,
                mode,
            });
        }
        for participant in [subscriber, "all-sub"] {
            plan.push(Step::DeclareSubscribeTopic {
                description: "mode-specific subscription",
                participant,
                topic,
                mode,
            });
        }
    }
    plan.push(Step::Run {
        description: "bind the authoritative DATA tracks",
        duration: Duration::from_secs(2),
    });
    for (mode, topic, _, first, second) in modes {
        for (participant, data) in [("pub-a", first), ("pub-b", second)] {
            plan.push(Step::PublishData {
                description: "each publisher retains its own track and sequence space",
                participant,
                topic,
                mode,
                data,
            });
        }
    }
    for (participant, data) in [
        ("pub-a", b"lossy-a-next".as_slice()),
        ("pub-b", b"lossy-b-next".as_slice()),
    ] {
        plan.push(Step::PublishData {
            description: "lossy preserves each distinct admitted value",
            participant,
            topic: LOSSY_TOPIC,
            mode: DataDelivery::Unreliable,
            data,
        });
    }
    plan.push(Step::Run {
        description: "deliver all modes over production routes",
        duration: Duration::from_secs(1),
    });
    for (mode, topic, subscriber, first, second) in modes {
        for participant in [subscriber, "all-sub"] {
            plan.push(Step::CheckTopicIdentity {
                description: "events carry external ownership and the exact authoritative track",
                participant,
                topic,
                mode,
                publishers: &["pub-a", "pub-b"],
            });
            for expected in [first, second] {
                plan.push(Step::CheckDataReceived {
                    description: "both publishers reach the matching mode",
                    participant,
                    topic,
                    expected,
                });
            }
            if mode == DataDelivery::Unreliable {
                for expected in [b"lossy-a-next".as_slice(), b"lossy-b-next".as_slice()] {
                    plan.push(Step::CheckDataReceived {
                        description: "each publisher's second lossy value remains distinct",
                        participant,
                        topic,
                        expected,
                    });
                }
            }
            plan.push(Step::CheckDataCount {
                description: "each mode retains every independent publisher stream",
                participant,
                topic,
                expected: if mode == DataDelivery::Unreliable {
                    4
                } else {
                    2
                },
            });
        }
        for (_, other_topic, _, _, _) in modes {
            if other_topic != topic {
                plan.push(Step::CheckDataCount {
                    description: "mode-specific subscribers receive no other label",
                    participant: subscriber,
                    topic: other_topic,
                    expected: 0,
                });
            }
        }
    }
    LocalNodeSim::new()
        .with_link(LinkProfile::fiber())
        .with_room(room)
        .run(plan);
}

#[test]
fn latest_is_monotonic_per_publisher_when_old_packets_arrive_after_new_state() {
    let mut plan = Vec::new();
    for participant in ["pub-a", "pub-b"] {
        plan.push(Step::DeclarePublishTopic {
            description: "independent latest publisher",
            participant,
            topic: "pose",
            mode: DataDelivery::Latest,
        });
    }
    plan.push(Step::DeclareSubscribeTopic {
        description: "aggregate latest subscription",
        participant: "sub",
        topic: "pose",
        mode: DataDelivery::Latest,
    });
    plan.push(Step::Run {
        description: "bind latest channels",
        duration: Duration::from_secs(1),
    });
    plan.push(Step::SetReorder {
        description: "hold old packets behind subsequent state",
        participant: "sub",
        reorder: Reorder {
            probability: 1.0,
            delay: Duration::from_millis(300),
        },
    });
    for (participant, data) in [
        ("pub-a", b"old-a".as_slice()),
        ("pub-b", b"old-b".as_slice()),
    ] {
        plan.push(Step::PublishData {
            description: "transmit old state before changing the path",
            participant,
            topic: "pose",
            mode: DataDelivery::Latest,
            data,
        });
        plan.push(Step::WaitForTopicPublisher {
            participant,
            topic: "pose",
            mode: DataDelivery::Latest,
            sent_units: 1,
        });
    }
    plan.push(Step::Run {
        description: "consume both old transport attempts into the reorder queue",
        duration: Duration::from_millis(40),
    });
    plan.push(Step::SetReorder {
        description: "new state overtakes the held packets",
        participant: "sub",
        reorder: Reorder::NONE,
    });
    for (participant, data) in [
        ("pub-a", b"new-a".as_slice()),
        ("pub-b", b"new-b".as_slice()),
    ] {
        plan.push(Step::PublishData {
            description: "both tracks retain independent fresh state",
            participant,
            topic: "pose",
            mode: DataDelivery::Latest,
            data,
        });
    }
    plan.push(Step::Run {
        description: "release newer and then delayed old state",
        duration: Duration::from_millis(500),
    });
    for expected in [b"new-a".as_slice(), b"new-b".as_slice()] {
        plan.push(Step::CheckDataReceived {
            description: "latest cannot collapse one publisher into another",
            participant: "sub",
            topic: "pose",
            expected,
        });
    }
    for excluded in [b"old-a".as_slice(), b"old-b".as_slice()] {
        plan.push(Step::CheckDataNotReceived {
            description: "delayed old state cannot follow a newer sequence",
            participant: "sub",
            topic: "pose",
            excluded,
        });
    }
    plan.push(Step::CheckDataCount {
        description: "only the fresh per-track values are delivered",
        participant: "sub",
        topic: "pose",
        expected: 2,
    });
    plan.push(Step::CheckTopicIdentity {
        description: "freshness and ownership are per authoritative data track",
        participant: "sub",
        topic: "pose",
        mode: DataDelivery::Latest,
        publishers: &["pub-a", "pub-b"],
    });
    plan.push(Step::CheckDataCount {
        description: "a non-subscriber receives no state",
        participant: "bystander",
        topic: "pose",
        expected: 0,
    });
    LocalNodeSim::new()
        .with_link(LinkProfile::fiber())
        .with_room(
            Room::new("room-latest")
                .with_participant(Participant::data_participant("pub-a"))
                .with_participant(Participant::data_participant("pub-b"))
                .with_participant(Participant::data_participant("sub"))
                .with_participant(Participant::data_participant("bystander")),
        )
        .run(plan);
}

#[test]
fn latest_data_topic_survives_same_identity_connection_recovery() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room-data-reconnect")
                .with_participant(Participant::data_participant("pub"))
                .with_participant(Participant::data_participant("sub")),
        )
        .run(vec![
            Step::DeclarePublishTopic {
                mode: DataDelivery::Latest,
                description: "Declare the reconnecting publisher topic",
                participant: "pub",
                topic: "state",
            },
            Step::DeclareSubscribeTopic {
                mode: DataDelivery::Latest,
                description: "Subscribe before the connection drop",
                participant: "sub",
                topic: "state",
            },
            Step::Run {
                description: "Open the data channels",
                duration: Duration::from_secs(2),
            },
            Step::PublishData {
                mode: DataDelivery::Latest,
                description: "Send the first state update",
                participant: "pub",
                topic: "state",
                data: b"before",
            },
            Step::Run {
                description: "Deliver the first state update",
                duration: Duration::from_secs(1),
            },
            Step::CheckDataCount {
                description: "The subscriber received the first update",
                participant: "sub",
                topic: "state",
                expected: 1,
            },
            Step::Partition {
                description: "Partition the publisher connection",
                from: "pub",
                to: "server",
            },
            Step::Run {
                description: "Wait for the publisher connection to expire",
                duration: Duration::from_secs(12),
            },
            Step::Repair {
                description: "Repair the publisher path",
                from: "pub",
                to: "server",
            },
            Step::Run {
                description: "Reconnect the same publisher identity",
                duration: Duration::from_secs(12),
            },
            Step::PublishData {
                mode: DataDelivery::Latest,
                description: "Send the second state update on the remapped channel",
                participant: "pub",
                topic: "state",
                data: b"after",
            },
            Step::Run {
                description: "Deliver the second state update",
                duration: Duration::from_secs(2),
            },
            Step::CheckDataCount {
                description: "Both state updates arrived exactly once",
                participant: "sub",
                topic: "state",
                expected: 2,
            },
        ]);
}

#[test]
fn lossy_data_topic_survives_same_identity_connection_recovery() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room-lossy-data-reconnect")
                .with_participant(Participant::data_participant("pub"))
                .with_participant(Participant::data_participant("sub")),
        )
        .run(vec![
            Step::DeclarePublishTopic {
                mode: DataDelivery::Unreliable,
                description: "Declare the lossy reconnecting publisher",
                participant: "pub",
                topic: "state",
            },
            Step::DeclareSubscribeTopic {
                mode: DataDelivery::Unreliable,
                description: "Declare the lossy subscriber",
                participant: "sub",
                topic: "state",
            },
            Step::Run {
                description: "Open the lossy channels",
                duration: Duration::from_secs(2),
            },
            Step::PublishData {
                mode: DataDelivery::Unreliable,
                description: "Send the first lossy update",
                participant: "pub",
                topic: "state",
                data: b"before",
            },
            Step::Run {
                description: "Deliver the first lossy update",
                duration: Duration::from_secs(1),
            },
            Step::CheckDataSequence {
                description: "The first lossy update arrived",
                participant: "sub",
                topic: "state",
                expected: &[b"before"],
            },
            Step::Partition {
                description: "Partition the lossy publisher connection",
                from: "pub",
                to: "server",
            },
            Step::Run {
                description: "Wait for the lossy publisher connection to expire",
                duration: Duration::from_secs(12),
            },
            Step::Repair {
                description: "Repair the lossy publisher path",
                from: "pub",
                to: "server",
            },
            Step::Run {
                description: "Reconnect without redeclaring the lossy topic",
                duration: Duration::from_secs(12),
            },
            Step::PublishData {
                mode: DataDelivery::Unreliable,
                description: "Send the second lossy update on the remapped channels",
                participant: "pub",
                topic: "state",
                data: b"after",
            },
            Step::Run {
                description: "Deliver the second lossy update",
                duration: Duration::from_secs(2),
            },
            Step::CheckDataSequence {
                description: "Both lossy track incarnations delivered exactly once",
                participant: "sub",
                topic: "state",
                expected: &[b"before", b"after"],
            },
        ]);
}

#[test]
fn lossy_topic_reconfiguration_preserves_cross_worker_delivery() {
    lossy_topic_reconfiguration(true);
}

#[test]
fn lossy_topic_subscribers_can_precede_publisher() {
    lossy_topic_reconfiguration(false);
}

fn lossy_topic_reconfiguration(publisher_first: bool) {
    const PREFIX: &[&[u8]] = &[b"pub/v1/first", b"pub/v1/second"];
    const COMPLETE: &[&[u8]] = &[
        b"pub/v1/first",
        b"pub/v1/second",
        b"pub/v2/first",
        b"pub/v2/second",
    ];
    let mut declarations = vec![
        Step::DeclarePublishTopic {
            mode: DataDelivery::Unreliable,
            description: "Declare the publisher after initial connection",
            participant: "pub",
            topic: "state",
        },
        Step::DeclareSubscribeTopic {
            mode: DataDelivery::Unreliable,
            description: "First receiver declares the lossy topic",
            participant: "sub_a",
            topic: "state",
        },
        Step::DeclareSubscribeTopic {
            mode: DataDelivery::Unreliable,
            description: "Second receiver declares the lossy topic",
            participant: "sub_b",
            topic: "state",
        },
    ];
    if !publisher_first {
        declarations.rotate_left(1);
    }
    let mut plan = vec![Step::Run {
        description: "Connect all four agents without topic declarations",
        duration: Duration::from_secs(2),
    }];
    for (index, declaration) in declarations.into_iter().enumerate() {
        plan.push(declaration);
        if index == if publisher_first { 0 } else { 1 } {
            plan.push(Step::Run {
                description: "Settle the first declarations before submitting the other side",
                duration: Duration::from_secs(1),
            });
        }
    }
    plan.push(Step::WaitForConvergence {
        description: "Open the lossy paths after transport reconfiguration",
        timeout: Duration::from_secs(5),
    });
    for data in PREFIX {
        plan.push(Step::PublishData {
            mode: DataDelivery::Unreliable,
            description: "Send the original publisher's lossy prefix",
            participant: "pub",
            topic: "state",
            data,
        });
    }
    for participant in ["sub_a", "sub_b"] {
        plan.push(Step::WaitForDataSequence {
            participant,
            topic: "state",
            expected: PREFIX,
        });
    }
    plan.extend([
        Step::Disconnect {
            description: "Retire the original publisher connection",
            participant: "pub",
        },
        Step::Run {
            description: "Drain the original publisher's routes",
            duration: Duration::from_secs(1),
        },
        Step::Reconnect {
            description: "Rejoin the publisher without preloaded topics",
            participant: "pub",
        },
        Step::Run {
            description: "Establish the fresh publisher connection",
            duration: Duration::from_secs(2),
        },
        Step::DeclarePublishTopic {
            mode: DataDelivery::Unreliable,
            description: "Declare the lossy publisher on the new connection",
            participant: "pub",
            topic: "state",
        },
        Step::WaitForConvergence {
            description: "Reinstall the intended receiver routes",
            timeout: Duration::from_secs(5),
        },
    ]);
    for data in &COMPLETE[2..] {
        plan.push(Step::PublishData {
            mode: DataDelivery::Unreliable,
            description: "Send fresh lossy data after publisher rejoin",
            participant: "pub",
            topic: "state",
            data,
        });
    }
    for participant in ["sub_a", "sub_b"] {
        plan.push(Step::WaitForDataSequence {
            participant,
            topic: "state",
            expected: COMPLETE,
        });
    }
    plan.push(Step::Run {
        description: "Drain late traffic before checking exact delivery and isolation",
        duration: Duration::from_secs(1),
    });
    for participant in ["sub_a", "sub_b"] {
        plan.push(Step::CheckDataSequence {
            description: "Both publisher generations arrived exactly once and in order",
            participant,
            topic: "state",
            expected: COMPLETE,
        });
    }
    for participant in ["pub", "bystander"] {
        plan.push(Step::CheckDataCount {
            description: "Unsubscribed participants receive no lossy payloads",
            participant,
            topic: "state",
            expected: 0,
        });
    }
    LocalNodeSim::new()
        .without_initial_topics()
        .with_workers(2)
        .with_link(LinkProfile::fiber())
        .with_room(
            Room::new("lossy-reconfiguration")
                .with_participant(Participant::data_participant("pub"))
                .with_participant(Participant::data_participant("sub_a"))
                .with_participant(Participant::data_participant("sub_b"))
                .with_participant(Participant::data_participant("bystander")),
        )
        .run(plan);
}

#[test]
fn late_lossy_subscriber_receives_fresh_units_without_replay() {
    const TRACK: &str = "events";
    LocalNodeSim::new()
        .with_udp_only()
        .with_room(
            Room::new("late-data-subscriber")
                .with_participant(Participant::data_participant("pub"))
                .with_participant(Participant::data_participant("current"))
                .with_participant(Participant::data_participant("late").starts_disconnected()),
        )
        .run(vec![
            Step::DeclarePublishTopic {
                mode: DataDelivery::Unreliable,
                description: "Publish the lossy track",
                participant: "pub",
                topic: TRACK,
            },
            Step::DeclareSubscribeTopic {
                mode: DataDelivery::Unreliable,
                description: "Subscribe the initial receiver",
                participant: "current",
                topic: TRACK,
            },
            Step::DeclareSubscribeTopic {
                mode: DataDelivery::Unreliable,
                description: "Prepare the late receiver",
                participant: "late",
                topic: TRACK,
            },
            Step::Run {
                description: "Install the current branch",
                duration: Duration::from_secs(1),
            },
            Step::PublishData {
                mode: DataDelivery::Unreliable,
                description: "Send before the late receiver joins",
                participant: "pub",
                topic: TRACK,
                data: b"prior",
            },
            Step::WaitForDataSequence {
                participant: "current",
                topic: TRACK,
                expected: &[b"prior"],
            },
            Step::Reconnect {
                description: "Join the late receiver",
                participant: "late",
            },
            Step::Run {
                description: "Install the new branch",
                duration: Duration::from_secs(1),
            },
            Step::PublishData {
                mode: DataDelivery::Unreliable,
                description: "Send with both branches installed",
                participant: "pub",
                topic: TRACK,
                data: b"fresh",
            },
            Step::WaitForDataSequence {
                participant: "current",
                topic: TRACK,
                expected: &[b"prior", b"fresh"],
            },
            Step::WaitForDataSequence {
                participant: "late",
                topic: TRACK,
                expected: &[b"fresh"],
            },
        ]);
}

#[test]
fn cross_worker_data_channel_forwarding_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room-data-xworker")
                .with_participant(Participant::data_participant("pub"))
                .with_participant(Participant::data_participant("sub"))
                .with_participant(Participant::data_participant("sub2")),
        )
        .run(vec![
            Step::DeclarePublishTopic {
                mode: DataDelivery::Latest,
                description: "Publisher declares topic",
                participant: "pub",
                topic: "xworker_topic",
            },
            Step::DeclareSubscribeTopic {
                mode: DataDelivery::Latest,
                description: "Subscriber on another worker subscribes",
                participant: "sub",
                topic: "xworker_topic",
            },
            Step::DeclareSubscribeTopic {
                mode: DataDelivery::Latest,
                description: "And a second, so at least one lands off-worker",
                participant: "sub2",
                topic: "xworker_topic",
            },
            Step::Run {
                description: "Let the destination install its data route",
                duration: Duration::from_secs(2),
            },
            Step::PublishData {
                mode: DataDelivery::Latest,
                description: "Publisher sends payload",
                participant: "pub",
                topic: "xworker_topic",
                data: b"hello-across-workers",
            },
            Step::Run {
                description: "Let the payload cross the worker boundary",
                duration: Duration::from_secs(1),
            },
            Step::CheckDataReceived {
                description: "Subscriber received it over a cross-worker route",
                participant: "sub",
                topic: "xworker_topic",
                expected: b"hello-across-workers",
            },
            // Both recipients must receive: success on one route cannot prove fanout.
            Step::CheckDataReceived {
                description: "So did the second subscriber, wherever it landed",
                participant: "sub2",
                topic: "xworker_topic",
                expected: b"hello-across-workers",
            },
        ]);
}
