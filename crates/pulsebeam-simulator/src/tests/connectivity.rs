use super::common::{
    LinkProfile, LocalNodeSim, Participant, Playback, PlaybackExpectation, Room, Step, UdpDelay,
    VideoQuality,
};
use pulsebeam_agent_native::agent_core::TopicMode;
use std::time::Duration;

#[test]
fn simulation_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room1")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("bob"))
                .with_participant(Participant::subscriber("carol"))
                .with_participant(Participant::single_publisher("churn1").starts_disconnected())
                .with_participant(Participant::single_publisher("churn2").starts_disconnected()),
        )
        .run(vec![
            Step::Run {
                description: "Establish initial flow",
                duration: Duration::from_secs(20),
            },
            Step::CheckRxBytes {
                description: "Bob receives video",
                participant: "bob",
                min_bytes: 1,
            },
            Step::Partition {
                description: "Alice ↔ server",
                from: "alice",
                to: "server",
            },
            Step::Hold {
                description: "Hold Bob packets",
                from: "bob",
                to: "server",
            },
            Step::Run {
                description: "Partitioned + held",
                duration: Duration::from_secs(10),
            },
            Step::Release {
                description: "Release Bob",
                from: "bob",
                to: "server",
            },
            Step::Repair {
                description: "Restore Alice",
                from: "alice",
                to: "server",
            },
            Step::Run {
                description: "Recovery",
                duration: Duration::from_secs(5),
            },
            Step::Join {
                description: "Churn 1 joins",
                participant: "churn1",
            },
            Step::Join {
                description: "Churn 2 joins",
                participant: "churn2",
            },
            Step::Run {
                description: "Churn cycle",
                duration: Duration::from_secs(6),
            },
            Step::Disconnect {
                description: "Churn 1 leaves",
                participant: "churn1",
            },
            Step::Disconnect {
                description: "Churn 2 leaves",
                participant: "churn2",
            },
            Step::Disconnect {
                description: "Alice disconnects",
                participant: "alice",
            },
            Step::Disconnect {
                description: "Bob disconnects",
                participant: "bob",
            },
            Step::Disconnect {
                description: "Carol disconnects",
                participant: "carol",
            },
            Step::Run {
                description: "Wait for disconnections",
                duration: Duration::from_secs(20),
            },
            Step::CheckNotConnected {
                description: "Alice is disconnected",
                participant: "alice",
            },
        ]);
}

#[test]
fn owned_publication_relabel_uses_a_fresh_wire_session() {
    LocalNodeSim::new()
        .with_room(
            Room::new("owned-relabel")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("bob")),
        )
        .run(vec![
            Step::Run {
                description: "connect owned publisher and subscriber",
                duration: Duration::from_secs(10),
            },
            Step::WaitForVideo {
                description: "initial owned publication reaches Bob",
                participant: "bob",
                publishers: &["alice"],
                timeout: Duration::from_secs(20),
            },
            Step::RelabelOwnedVideo {
                description: "release camera and reuse v0 for screen",
                participant: "alice",
                label: "screen",
            },
            Step::Run {
                description: "fresh session publishes the relabeled source",
                duration: Duration::from_secs(20),
            },
            Step::CheckVideoDecodedPublication {
                description: "Bob decodes the relabeled publication",
                participant: "bob",
                publisher: "alice",
                min_frames: 25,
            },
        ]);
}

#[test]
fn tcp_simulation_test() {
    LocalNodeSim::new()
        .with_passive_tcp_expiry(Duration::from_millis(750))
        .with_room(
            Room::new("room1")
                .with_participant(Participant::single_publisher("alice").starts_disconnected())
                .with_participant(Participant::subscriber("bob").starts_disconnected()),
        )
        .run(vec![
            Step::Join {
                description: "Start Alice's fresh SDK session after passive TCP expiry",
                participant: "alice",
            },
            Step::Join {
                description: "Start Bob's fresh SDK session after passive TCP expiry",
                participant: "bob",
            },
            Step::Run {
                description: "Establish fresh TCP flow",
                duration: Duration::from_secs(20),
            },
            Step::CheckVideoDecodedPublication {
                description: "Bob decodes Alice's current publication over ICE-TCP",
                participant: "bob",
                publisher: "alice",
                min_frames: 50,
            },
            Step::CheckVideoQuality {
                description: "Bob decodes valid TCP-framed video",
                participant: "bob",
                quality: VideoQuality::min_frames(50),
            },
            Step::Disconnect {
                description: "Alice disconnects",
                participant: "alice",
            },
            Step::Disconnect {
                description: "Bob disconnects",
                participant: "bob",
            },
            Step::Run {
                description: "Wait for cleanup",
                duration: Duration::from_secs(20),
            },
            Step::CheckNotConnected {
                description: "Alice is disconnected",
                participant: "alice",
            },
        ]);
}

#[test]
fn ipv6_udp_simulation_test() {
    LocalNodeSim::new()
        .with_ipv6()
        .with_room(
            Room::new("ipv6-room")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("bob")),
        )
        .run(vec![
            Step::Run {
                description: "Establish IPv6 UDP flow",
                duration: Duration::from_secs(20),
            },
            Step::CheckRxBytes {
                description: "Bob receives over IPv6 UDP",
                participant: "bob",
                min_bytes: 1,
            },
            Step::Disconnect {
                description: "Alice disconnects",
                participant: "alice",
            },
            Step::Disconnect {
                description: "Bob disconnects",
                participant: "bob",
            },
            Step::Run {
                description: "Wait for IPv6 cleanup",
                duration: Duration::from_secs(10),
            },
            Step::CheckNotConnected {
                description: "IPv6 publisher is disconnected",
                participant: "alice",
            },
        ]);
}

#[test]
fn default_udp_batch_path_coalesces_and_reassembles_media() {
    const SUBNET: u8 = 197;
    let mut link = LinkProfile::fiber();
    link.min_latency = Duration::ZERO;
    link.max_latency = Duration::ZERO;
    LocalNodeSim::new()
        .with_subnet(SUBNET)
        .with_link(link)
        .with_room(
            Room::new("batch-room")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("bob")),
        )
        .run(vec![
            Step::Run {
                description: "Drive the default batched UDP path",
                duration: Duration::from_secs(20),
            },
            Step::CheckRxBytes {
                description: "Bob receives reassembled media",
                participant: "bob",
                min_bytes: 1,
            },
        ]);

    let egress = pulsebeam_runtime::net::shaper::stats("192.168.198.2".parse().unwrap());
    assert!(
        egress.gso_batches > 0,
        "default sim never exercised UDP GSO"
    );
}

fn cross_shard_media_room() -> Room {
    Room::new("cross-shard-media")
        .with_participant(Participant::single_publisher("publisher"))
        .with_participant(Participant::subscriber("subscriber"))
}

#[test]
/// Replays a failing run with `PULSEBEAM_SIM_SEED=<seed>` from the test output.
fn controller_stall_keeps_established_media_alive() {
    LocalNodeSim::new()
        .with_room(cross_shard_media_room())
        .run(vec![
            Step::Run {
                description: "establish media before the controller stall",
                duration: Duration::from_secs(5),
            },
            Step::CheckVideoDecodedFromInterval {
                description: "The source decodes before the controller hold",
                participant: "subscriber",
                publisher: "publisher",
                min_frames: 1,
                min_resolution: (1, 180),
            },
            Step::BeginControllerStall {
                duration: Duration::from_secs(5),
            },
            Step::Run {
                description: "measure established source service inside the held interval",
                duration: Duration::from_secs(1),
            },
            Step::CheckVideoDecodedFromInterval {
                description: "Fresh source video decodes while control is held",
                participant: "subscriber",
                publisher: "publisher",
                min_frames: 1,
                min_resolution: (1, 180),
            },
            Step::CheckRxBytesInterval {
                description: "media continues while control is stalled",
                participant: "subscriber",
                min_bytes: 1,
            },
            Step::WaitForControllerStallEnd,
        ]);
}

/// A foreign-shard bootstrap supports readmission and fresh source delivery.
/// Exact packet forwarding is protected in the shard owner's unit tests.
///
/// Replays a failing run with `PULSEBEAM_SIM_SEED=<seed>` from the test output.
#[test]
fn foreign_shard_bootstrap_recovers_to_fresh_source_video() {
    LocalNodeSim::new()
        .with_room(cross_shard_media_room())
        .run(vec![
            Step::Run {
                description: "establish the media path",
                duration: Duration::from_secs(5),
            },
            Step::Run {
                description: "measure established source delivery before readmission",
                duration: Duration::from_secs(2),
            },
            Step::CheckVideoDecodedFromInterval {
                description: "The source independently decodes before the forced bootstrap",
                participant: "subscriber",
                publisher: "publisher",
                min_frames: 1,
                min_resolution: (1, 180),
            },
            Step::ReconnectThroughForeignShard {
                description: "redirect one bootstrap datagram and establish a new source incarnation",
                participant: "publisher",
            },
            Step::WaitForVideoAtResolution {
                description: "The readmitted source independently decodes after foreign-shard bootstrap",
                participant: "subscriber",
                publishers: &["publisher"],
                min_resolution: (1, 180),
                timeout: Duration::from_secs(30),
            },
            Step::CheckRxBytes {
                description: "received traffic remains nonempty after readmission",
                participant: "subscriber",
                min_bytes: 1,
            },
        ]);
}

#[test]
/// Replays a failing run with `PULSEBEAM_SIM_SEED=<seed>` from the test output.
fn failed_materialization_does_not_connect_the_participant() {
    LocalNodeSim::new()
        .with_room(
            Room::new("materialization-failure")
                .with_participant(Participant::single_publisher("publisher"))
                .with_participant(Participant::subscriber("subscriber").starts_disconnected()),
        )
        .run(vec![
            Step::Run {
                description: "establish the publisher before the injected failure",
                duration: Duration::from_secs(5),
            },
            Step::FailNextMaterialization {
                description: "fail the next participant materialization",
            },
            Step::JoinOnce {
                description: "attempt admission without automatic retry after failure",
                participant: "subscriber",
            },
            Step::Run {
                description: "allow the failed command to drain",
                duration: Duration::from_secs(2),
            },
            Step::CheckAdmissionFailed {
                description: "the application receives one failed admission without an identity",
                participant: "subscriber",
                expected: 1,
            },
            Step::Reconnect {
                description: "Retry admission after the one-shot materialization failure",
                participant: "subscriber",
            },
            Step::Run {
                description: "Establish a fresh subscriber after the failed admission",
                duration: Duration::from_secs(5),
            },
            Step::CheckConnected {
                description: "Fresh admission succeeds after the failure",
                participant: "subscriber",
            },
            Step::Run {
                description: "Measure media within the fresh admitted generation",
                duration: Duration::from_secs(2),
            },
            Step::CheckVideoDecodedFromInterval {
                description: "Fresh source video decodes after the explicit admission retry",
                participant: "subscriber",
                publisher: "publisher",
                min_frames: 1,
                min_resolution: (1, 180),
            },
            Step::CheckRxBytesInterval {
                description: "Fresh media reaches the recovered subscriber",
                participant: "subscriber",
                min_bytes: 1,
            },
        ]);
}

/// Replays a failing run with `PULSEBEAM_SIM_SEED=<seed>` from the test output.
#[test]
fn track_publication_converges_to_decoded_delivery() {
    LocalNodeSim::new()
        .with_room(cross_shard_media_room())
        .run(vec![
            Step::Run {
                description: "settle observation, publication, and plan in order",
                duration: Duration::from_secs(8),
            },
            Step::CheckVideoDecodedFromInterval {
                description: "the current publisher reaches actual decoded video after publication and plan startup",
                participant: "subscriber",
                publisher: "publisher",
                min_frames: 1,
                min_resolution: (1, 1),
            },
        ]);
}

#[test]
fn ipv6_tcp_simulation_test() {
    LocalNodeSim::new()
        .with_ipv6()
        .with_tcp_only()
        .with_room(
            Room::new("ipv6-tcp-room")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("bob")),
        )
        .run(vec![
            Step::Run {
                description: "Establish IPv6 RFC 4571 flow",
                duration: Duration::from_secs(40),
            },
            Step::CheckRxBytes {
                description: "Bob receives valid framed media over IPv6 TCP",
                participant: "bob",
                min_bytes: 1,
            },
            Step::CheckVideoQuality {
                description: "Bob decodes valid IPv6 TCP-framed video",
                participant: "bob",
                quality: VideoQuality::min_frames(50),
            },
            Step::DeclarePublishTopic {
                mode: TopicMode::Latest,
                description: "Alice declares a TCP data topic",
                participant: "alice",
                topic: "ipv6_tcp_topic",
            },
            Step::DeclareSubscribeTopic {
                mode: TopicMode::Latest,
                description: "Bob subscribes to the IPv6 TCP data topic",
                participant: "bob",
                topic: "ipv6_tcp_topic",
            },
            Step::Run {
                description: "Open the application data channel over IPv6 TCP",
                duration: Duration::from_secs(1),
            },
            Step::PublishData {
                mode: TopicMode::Latest,
                description: "Alice sends one valid framed data payload",
                participant: "alice",
                topic: "ipv6_tcp_topic",
                data: b"ipv6-tcp-data",
            },
            Step::Run {
                description: "Deliver the IPv6 TCP data payload",
                duration: Duration::from_secs(1),
            },
            Step::CheckDataCount {
                description: "Bob receives exactly one IPv6 TCP data payload",
                participant: "bob",
                topic: "ipv6_tcp_topic",
                expected: 1,
            },
            Step::Disconnect {
                description: "Alice disconnects",
                participant: "alice",
            },
            Step::Disconnect {
                description: "Bob disconnects",
                participant: "bob",
            },
            Step::Run {
                description: "Wait for IPv6 TCP cleanup",
                duration: Duration::from_secs(20),
            },
            Step::CheckNotConnected {
                description: "IPv6 TCP publisher is disconnected",
                participant: "alice",
            },
        ]);
}

/// Reproduces the Chrome-with-UDP-disabled failure: with two shards the hash of
/// a client's `peer_addr` and the hash of `room_id` can land on different shards,
/// causing TCP egress to be silently dropped.
///
/// The fix routes egress cross-shard via `CrossShardEvent::TcpEgressForward`.
#[test]
fn tcp_multi_shard_simulation_test() {
    LocalNodeSim::new()
        .with_tcp_only()
        .with_room(
            Room::new("room1")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("bob"))
                .with_participant(Participant::subscriber("carol"))
                .with_participant(Participant::subscriber("dave")),
        )
        .run(vec![
            Step::Run {
                description: "Establish multi-shard TCP flow",
                duration: Duration::from_secs(50),
            },
            Step::CheckRxBytes {
                description: "Bob receives over multi-shard TCP",
                participant: "bob",
                min_bytes: 1,
            },
            Step::CheckVideoQuality {
                description: "Bob decodes multi-shard TCP video",
                participant: "bob",
                quality: VideoQuality::min_frames(50),
            },
            Step::CheckRxBytes {
                description: "Carol receives over her multi-shard TCP route",
                participant: "carol",
                min_bytes: 1,
            },
            Step::CheckVideoQuality {
                description: "Carol decodes multi-shard TCP video",
                participant: "carol",
                quality: VideoQuality::min_frames(50),
            },
            Step::CheckRxBytes {
                description: "Dave receives over his multi-shard TCP route",
                participant: "dave",
                min_bytes: 1,
            },
            Step::CheckVideoQuality {
                description: "Dave decodes multi-shard TCP video",
                participant: "dave",
                quality: VideoQuality::min_frames(50),
            },
            Step::DeclarePublishTopic {
                mode: TopicMode::Latest,
                description: "Alice declares a multi-shard TCP data topic",
                participant: "alice",
                topic: "tcp_topic",
            },
            Step::DeclareSubscribeTopic {
                mode: TopicMode::Latest,
                description: "Bob subscribes to the multi-shard TCP data topic",
                participant: "bob",
                topic: "tcp_topic",
            },
            Step::Run {
                description: "Open the multi-shard TCP data channel",
                duration: Duration::from_secs(1),
            },
            Step::PublishData {
                mode: TopicMode::Latest,
                description: "Alice sends one multi-shard TCP data payload",
                participant: "alice",
                topic: "tcp_topic",
                data: b"tcp-data",
            },
            Step::Run {
                description: "Deliver the multi-shard TCP data payload",
                duration: Duration::from_secs(1),
            },
            Step::CheckDataCount {
                description: "Bob receives exactly one multi-shard TCP data payload",
                participant: "bob",
                topic: "tcp_topic",
                expected: 1,
            },
            Step::Disconnect {
                description: "Alice disconnects",
                participant: "alice",
            },
            Step::Disconnect {
                description: "Bob disconnects",
                participant: "bob",
            },
            Step::Disconnect {
                description: "Carol disconnects",
                participant: "carol",
            },
            Step::Disconnect {
                description: "Dave disconnects",
                participant: "dave",
            },
            Step::Run {
                description: "Wait for cleanup",
                duration: Duration::from_secs(20),
            },
            Step::CheckNotConnected {
                description: "Alice is disconnected",
                participant: "alice",
            },
        ]);
}

#[test]
fn network_impairment_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room1")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("bob")),
        )
        .run(vec![
            Step::Run {
                description: "Establish baseline flow",
                duration: Duration::from_secs(30),
            },
            Step::CheckVideoQuality {
                description: "Bob receives renderable video before partition",
                participant: "bob",
                quality: VideoQuality::min_frames(100),
            },
            Step::CheckVideoDecodedFrom {
                description: "Bob decodes Alice before the outage",
                participant: "bob",
                publisher: "alice",
                min_frames: 100,
                min_resolution: (1, 1),
            },
            Step::Partition {
                description: "Alice ↔ server outage begins",
                from: "alice",
                to: "server",
            },
            Step::Run {
                description: "Partitioned period",
                duration: Duration::from_secs(10),
            },
            Step::Repair {
                description: "Restore Alice ↔ server",
                from: "alice",
                to: "server",
            },
            Step::Run {
                description: "Recovery period",
                duration: Duration::from_secs(30),
            },
            Step::CheckVideoQualityInterval {
                description: "Bob receives renderable video after recovery",
                participant: "bob",
                quality: VideoQuality::min_frames(200).allow_gaps(1),
            },
            Step::CheckVideoDecodedFromInterval {
                description: "Bob decodes Alice in the post-repair window",
                participant: "bob",
                publisher: "alice",
                min_frames: 200,
                min_resolution: (1, 1),
            },
        ]);
}

#[test]
fn reconnection_recovery_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room1")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("bob")),
        )
        .run(vec![
            Step::Run {
                description: "Establish initial flow",
                duration: Duration::from_secs(15),
            },
            Step::CheckVideoQuality {
                description: "Bob receives renderable video before partition",
                participant: "bob",
                quality: VideoQuality::min_frames(50),
            },
            Step::CheckVideoDecodedFrom {
                description: "Bob decodes Alice before the network failure",
                participant: "bob",
                publisher: "alice",
                min_frames: 50,
                min_resolution: (1, 1),
            },
            Step::Partition {
                description: "Alice ↔ server network failure",
                from: "alice",
                to: "server",
            },
            Step::Run {
                description: "Partitioned period",
                duration: Duration::from_secs(10),
            },
            Step::Repair {
                description: "Lift partition — agent should auto-reconnect",
                from: "alice",
                to: "server",
            },
            Step::Run {
                description: "Recovery period",
                duration: Duration::from_secs(20),
            },
            Step::CheckVideoQualityInterval {
                description: "Bob receives renderable video after Alice reconnects",
                participant: "bob",
                quality: VideoQuality::min_frames(100).allow_gaps(1),
            },
            Step::CheckVideoDecodedFromInterval {
                description: "Bob decodes Alice in the post-repair window",
                participant: "bob",
                publisher: "alice",
                min_frames: 100,
                min_resolution: (1, 1),
            },
        ]);
}

#[test]
fn churn_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room1")
                .with_participant(Participant::single_publisher("stable"))
                .with_participant(Participant::subscriber("churner")),
        )
        .run(vec![
            Step::Run {
                description: "Initial session",
                duration: Duration::from_secs(10),
            },
            Step::CheckVideoQuality {
                description: "Churner receives renderable video in first session",
                participant: "churner",
                quality: VideoQuality::min_frames(50),
            },
            Step::Disconnect {
                description: "Churner leaves",
                participant: "churner",
            },
            Step::Run {
                description: "Pause between sessions",
                duration: Duration::from_secs(5),
            },
            Step::Reconnect {
                description: "Churner rejoins",
                participant: "churner",
            },
            Step::Run {
                description: "Second session",
                duration: Duration::from_secs(10),
            },
            Step::CheckVideoQuality {
                description: "Churner receives renderable video in second session",
                participant: "churner",
                quality: VideoQuality::min_frames(100),
            },
        ]);
}

#[test]
fn duplicate_participant_notice_stops_the_displaced_agent() {
    LocalNodeSim::new()
        .with_room(
            Room::new("terminal-takeover")
                .with_participant(
                    Participant::data_participant("incumbent").with_external_id("same-user"),
                )
                .with_participant(
                    Participant::data_participant("replacement")
                        .with_external_id("same-user")
                        .starts_disconnected(),
                )
                .with_participant(
                    Participant::data_participant("fresh-agent")
                        .with_external_id("same-user")
                        .starts_disconnected(),
                ),
        )
        .run(vec![
            Step::Run {
                description: "Establish the incumbent signaling channel",
                duration: Duration::from_secs(5),
            },
            Step::CheckConnected {
                description: "Incumbent is connected before takeover",
                participant: "incumbent",
            },
            Step::Join {
                description: "Another Agent deliberately claims the identity",
                participant: "replacement",
            },
            Step::Run {
                description: "Deliver terminal state and tear down the old incarnation",
                duration: Duration::from_secs(5),
            },
            Step::CheckParticipantSuperseded {
                description: "Displaced Agent is terminal without a second POST",
                participant: "incumbent",
                create_requests: 1,
            },
            Step::CheckConnected {
                description: "Replacement owns the connection",
                participant: "replacement",
            },
            Step::Join {
                description: "A fresh deliberate Agent may claim the identity again",
                participant: "fresh-agent",
            },
            Step::Run {
                description: "Allow teardown callbacks and retry timers to settle",
                duration: Duration::from_secs(12),
            },
            Step::CheckParticipantSuperseded {
                description: "Original Agent remains terminal without retrying",
                participant: "incumbent",
                create_requests: 1,
            },
            Step::CheckParticipantSuperseded {
                description: "Second Agent also stops on its eviction notice",
                participant: "replacement",
                create_requests: 1,
            },
            Step::CheckConnected {
                description: "Fresh Agent stays connected",
                participant: "fresh-agent",
            },
        ]);
}

#[test]
fn clean_departure_and_rejoin_converges_without_a_ghost() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room-state-lifecycle")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("viewer")),
        )
        .run(vec![
            Step::Run {
                description: "Establish the initial room projection",
                duration: Duration::from_secs(8),
            },
            Step::CheckParticipantsKnown {
                description: "Viewer knows the live publisher",
                participant: "viewer",
                expected: &["alice"],
            },
            Step::Disconnect {
                description: "Alice leaves cleanly",
                participant: "alice",
            },
            Step::Run {
                description: "Apply participant, track and route retirement",
                duration: Duration::from_secs(5),
            },
            Step::CheckParticipantsKnown {
                description: "Viewer no longer knows the departed publisher",
                participant: "viewer",
                expected: &[],
            },
            Step::Reconnect {
                description: "Alice joins the room again",
                participant: "alice",
            },
            Step::Run {
                description: "Converge the replacement publication",
                duration: Duration::from_secs(8),
            },
            Step::CheckParticipantsKnown {
                description: "Viewer knows exactly the replacement publisher",
                participant: "viewer",
                expected: &["alice"],
            },
            Step::CheckVideoQualityInterval {
                description: "Viewer receives the replacement stream after rejoin",
                participant: "viewer",
                quality: VideoQuality::min_frames(50),
            },
        ]);
}

#[test]
fn delayed_udp_arrives_after_graceful_retirement_and_fresh_join() {
    const TOPIC: &str = "udp-lifecycle";
    const RETIRED: &[u8] = b"retiring publisher";
    const FRESH: &[u8] = b"fresh publisher";
    const MODE: TopicMode = TopicMode::Lossy;

    LocalNodeSim::new()
        .with_udp_only()
        .with_link(LinkProfile::fiber())
        .with_room(
            Room::new("udp-lifecycle")
                .with_participant(Participant::data_participant("retiring"))
                .with_participant(Participant::data_participant("viewer"))
                .with_participant(Participant::data_participant("fresh").starts_disconnected()),
        )
        .run(vec![
            Step::DeclarePublishTopic {
                description: "Register the original publisher",
                participant: "retiring",
                topic: TOPIC,
                mode: MODE,
            },
            Step::DeclareSubscribeTopic {
                description: "Keep one recipient observing both lifetimes",
                participant: "viewer",
                topic: TOPIC,
                mode: MODE,
            },
            Step::DeclarePublishTopic {
                description: "Register the fresh publisher on admission",
                participant: "fresh",
                topic: TOPIC,
                mode: MODE,
            },
            Step::Run {
                description: "Settle initial UDP data publication and subscription",
                duration: Duration::from_secs(3),
            },
            Step::UdpDelay(UdpDelay::Arm {
                participant: "retiring",
                latency: Duration::from_secs(8),
            }),
            Step::PublishData {
                description: "Send once on the established SDK publication",
                participant: "retiring",
                topic: TOPIC,
                mode: MODE,
                data: RETIRED,
            },
            Step::WaitForTopicPublisher {
                participant: "retiring",
                topic: TOPIC,
                mode: MODE,
                sent_units: 1,
            },
            Step::UdpDelay(UdpDelay::Seal),
            Step::Disconnect {
                description: "Retire the original participant with normal signaling",
                participant: "retiring",
            },
            Step::Run {
                description: "Confirm retirement converged before replacement admission",
                duration: Duration::from_secs(3),
            },
            Step::Reconnect {
                description: "Start a fresh SDK connection on its own host",
                participant: "fresh",
            },
            Step::Run {
                description: "Converge the new UDP connection while the original is still queued",
                duration: Duration::from_secs(3),
            },
            Step::UdpDelay(UdpDelay::WatchIngress),
            Step::Run {
                description: "Let the original UDP flight reach node ingress on schedule",
                duration: Duration::from_secs(3),
            },
            Step::UdpDelay(UdpDelay::CheckIngress),
            Step::CheckDataCount {
                description: "The retired send produced no recipient application message",
                participant: "viewer",
                topic: TOPIC,
                expected: 0,
            },
            Step::PublishData {
                description: "Send once from the freshly admitted publisher",
                participant: "fresh",
                topic: TOPIC,
                mode: MODE,
                data: FRESH,
            },
            Step::WaitForDataSequence {
                participant: "viewer",
                topic: TOPIC,
                expected: &[FRESH],
            },
            Step::CheckTopicIdentity {
                description: "Only the fresh admission and its authoritative publication delivered",
                participant: "viewer",
                topic: TOPIC,
                mode: MODE,
                publishers: &["fresh"],
            },
        ]);
}

#[test]
fn abrupt_exit_chaos_test() {
    let room = Room::new("room1")
        .with_participant(Participant::single_publisher("stable"))
        .with_participant(Participant::subscriber("observer"))
        .with_participant(Participant::single_publisher("crasher1").starts_disconnected())
        .with_participant(Participant::single_publisher("crasher2").starts_disconnected())
        .with_participant(Participant::single_publisher("crasher3").starts_disconnected())
        .with_participant(Participant::single_publisher("crasher4").starts_disconnected());

    LocalNodeSim::new().with_room(room).run(vec![
        Step::Run {
            description: "Stable pair establishes",
            duration: Duration::from_secs(3),
        },
        Step::Join {
            description: "Crasher 1 enters",
            participant: "crasher1",
        },
        Step::Run {
            description: "Crasher 1 active",
            duration: Duration::from_secs(2),
        },
        Step::AbruptExit {
            description: "Crasher 1 exits",
            participant: "crasher1",
        },
        Step::Run {
            description: "Gap",
            duration: Duration::from_secs(2),
        },
        Step::Join {
            description: "Crasher 2 enters",
            participant: "crasher2",
        },
        Step::Run {
            description: "Crasher 2 active",
            duration: Duration::from_secs(2),
        },
        Step::AbruptExit {
            description: "Crasher 2 exits",
            participant: "crasher2",
        },
        Step::Run {
            description: "Gap",
            duration: Duration::from_secs(2),
        },
        Step::Join {
            description: "Crasher 3 enters",
            participant: "crasher3",
        },
        Step::Run {
            description: "Crasher 3 active",
            duration: Duration::from_secs(2),
        },
        Step::AbruptExit {
            description: "Crasher 3 exits",
            participant: "crasher3",
        },
        Step::Run {
            description: "Gap",
            duration: Duration::from_secs(2),
        },
        Step::Join {
            description: "Crasher 4 enters",
            participant: "crasher4",
        },
        Step::Run {
            description: "Crasher 4 active",
            duration: Duration::from_secs(2),
        },
        Step::AbruptExit {
            description: "Crasher 4 exits",
            participant: "crasher4",
        },
        Step::Run {
            description: "Final observation window",
            duration: Duration::from_secs(8),
        },
        Step::CheckVideoQuality {
            description: "Observer kept receiving renderable frames despite chaos",
            participant: "observer",
            quality: VideoQuality::min_frames(100)
                .allow_gaps(4)
                .allow_keyframe_parameter_set_losses(1),
        },
    ]);
}

/// Media crossing a shard boundary, end to end, over UDP.
///
/// With `room_partition_size(1)` the publisher and each subscriber land on
/// *different* shards, so every forwarded packet is addressed by a route the
/// destination allocated, wrapped in a `MediaEnvelope`, resolved by index and
/// epoch, and restamped onto the receiving shard's timeline. A room below the
/// spill threshold is co-located and reaches none of that — which is why the
/// older multi-shard test, with four participants and a slot of sixteen, never
/// exercised it despite the name.
///
/// Over UDP, so the shard each participant lands on is chosen by the
/// `SO_REUSEPORT` group hashing its 4-tuple — the same mechanism a deployment
/// relies on, rather than the TCP fallback the multi-shard tests started on.
#[test]
fn cross_shard_video_is_forwarded_decodably_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room1")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("bob"))
                .with_participant(Participant::subscriber("carol")),
        )
        .run(vec![
            Step::Run {
                description: "Alice publishes; Bob and Carol subscribe from other shards",
                duration: Duration::from_secs(20),
            },
            Step::CheckVideoDecodedFromInterval {
                description: "Bob independently decodes Alice across owner shards",
                participant: "bob",
                publisher: "alice",
                min_frames: 1,
                min_resolution: (1, 180),
            },
            Step::CheckVideoDecodedFromInterval {
                description: "Carol independently decodes Alice over her own route",
                participant: "carol",
                publisher: "alice",
                min_frames: 1,
                min_resolution: (1, 180),
            },
            Step::CheckVideoQuality {
                description: "Bob decodes a stream that crossed a shard boundary",
                participant: "bob",
                quality: VideoQuality::min_frames(100).allow_gaps(5),
            },
            Step::CheckVideoQuality {
                description: "Carol decodes it too, over her own route",
                participant: "carol",
                quality: VideoQuality::min_frames(100).allow_gaps(5),
            },
        ]);
}

/// A publisher who leaves and comes back is shown to a viewer who never went away.
///
/// The reconnect churn plans all move the *subscriber*. This moves the publisher, which is a
/// different path: the viewer keeps its slot and its subscription, and the room hands that slot a
/// new track id belonging to a participant it has never seen. Nothing was covering it.
#[test]
fn a_rejoining_publisher_is_shown_to_an_existing_viewer_test() {
    LocalNodeSim::new()
        .with_link(LinkProfile::cellular())
        .with_room(
            Room::new("room1")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("viewer").with_native_playback()),
        )
        .run(vec![
            Step::BeginNativePlayback {
                description: "Measure the initial native camera playback",
                participant: "viewer",
                after_pause: false,
            },
            Step::Run {
                description: "Alice is on screen",
                duration: Duration::from_secs(8),
            },
            Step::CheckNativePlayback {
                description: "The viewer sees fresh changing native camera output from Alice",
                participant: "viewer",
                publisher: "alice",
                expected: PlaybackExpectation {
                    content: Playback::Camera,
                    min_frames: 50,
                    min_resolution: (180, 180),
                },
                fresh_receiver: false,
            },
            Step::Disconnect {
                description: "Alice drops out",
                participant: "alice",
            },
            Step::Run {
                description: "The tile is empty",
                duration: Duration::from_secs(3),
            },
            Step::Reconnect {
                description: "Alice comes back, as a participant the room has never seen",
                participant: "alice",
            },
            Step::BeginNativePlayback {
                description: "Exclude only the intentional absence before resumed playback",
                participant: "viewer",
                after_pause: true,
            },
            Step::Run {
                description: "The rejoined publisher becomes visible within ten seconds",
                duration: Duration::from_secs(10),
            },
            Step::CheckNativePlayback {
                description: "The viewer sees fresh native output from Alice's new admission",
                participant: "viewer",
                publisher: "alice",
                expected: PlaybackExpectation {
                    content: Playback::Camera,
                    min_frames: 50,
                    min_resolution: (180, 180),
                },
                fresh_receiver: true,
            },
        ]);
}

/// A transport that drops and recovers remains the same admitted connection throughout.
///
/// This models media transport recovery without a new signaling request. A new signaling POST
/// would mint a new `ConnectionId`; matching JWT claims would still derive the same `ParticipantId`.
///
#[test]
fn a_dropped_connection_recovers_as_the_same_participant_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room1")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("viewer")),
        )
        .run(vec![
            Step::Run {
                description: "Alice is on screen",
                duration: Duration::from_secs(6),
            },
            Step::Partition {
                description: "Alice's network drops",
                from: "alice",
                to: "server",
            },
            Step::Run {
                description: "Long enough for the connection to be given up on",
                duration: Duration::from_secs(12),
            },
            Step::Repair {
                description: "Her network comes back",
                from: "alice",
                to: "server",
            },
            Step::Run {
                description: "She reconnects",
                duration: Duration::from_secs(30),
            },
            Step::CheckIdentityStable {
                description: "Alice reconnected rather than rejoining as somebody new",
                participant: "alice",
            },
            Step::CheckVideoQualityInterval {
                description: "And the viewer can see her again",
                participant: "viewer",
                quality: VideoQuality::min_frames(50).allow_gaps(3),
            },
        ]);
}

// This qualifies the simulator's generation supervisor with genuine native
// pixels and advancing decoder stats, not arrival-ordered transformer bytes.
// Keep the separate encoded recovery contract above unchanged.
#[test]
fn native_video_reacquires_sources_and_observers_after_reconnect_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("native-generation-media")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("viewer").with_native_decoded_video()),
        )
        .run(vec![
            Step::Run {
                description: "Initial native video is playing",
                duration: Duration::from_secs(6),
            },
            Step::CheckNativeDecodedVideo {
                description: "Initial observer receives genuine changing native pixels",
                participant: "viewer",
                dimensions: (320, 180),
                min_fresh_frames: 50,
            },
            Step::Partition {
                description: "Retire the publisher's native source generation",
                from: "alice",
                to: "server",
            },
            Step::Partition {
                description: "Retire the viewer's native observer generation too",
                from: "viewer",
                to: "server",
            },
            Step::Run {
                description: "Both native peers lose their media graph",
                duration: Duration::from_secs(12),
            },
            Step::Repair {
                description: "Restore the publisher's route",
                from: "alice",
                to: "server",
            },
            Step::Repair {
                description: "Restore the viewer's route",
                from: "viewer",
                to: "server",
            },
            Step::Run {
                description: "Both clients reconnect and reacquire native media handles",
                duration: Duration::from_secs(30),
            },
            Step::CheckIdentityStable {
                description: "The publisher keeps her admitted identity",
                participant: "alice",
            },
            Step::CheckIdentityStable {
                description: "The viewer keeps the admitted identity too",
                participant: "viewer",
            },
            Step::CheckNativeDecodedVideo {
                description: "Fresh-generation native pixels and decoder statistics advance",
                participant: "viewer",
                dimensions: (320, 180),
                min_fresh_frames: 50,
            },
        ]);
}

#[test]
fn a_tcp_connection_recovers_as_the_same_participant_test() {
    LocalNodeSim::new()
        .with_tcp_only()
        .with_room(
            Room::new("room-tcp-reconnect")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("viewer")),
        )
        .run(vec![
            Step::Run {
                description: "Alice is on screen over TCP",
                duration: Duration::from_secs(6),
            },
            Step::Partition {
                description: "Partition Alice's TCP path",
                from: "alice",
                to: "server",
            },
            Step::Run {
                description: "Wait for the TCP connection to be given up on",
                duration: Duration::from_secs(12),
            },
            Step::Repair {
                description: "Repair Alice's TCP path",
                from: "alice",
                to: "server",
            },
            Step::Run {
                description: "Reconnect the same participant over TCP",
                duration: Duration::from_secs(30),
            },
            Step::CheckIdentityStable {
                description: "TCP recovery keeps Alice's identity",
                participant: "alice",
            },
            Step::CheckVideoQualityInterval {
                description: "The viewer sees Alice again over TCP",
                participant: "viewer",
                quality: VideoQuality::min_frames(50).allow_gaps(3),
            },
        ]);
}

#[test]
fn an_ipv6_connection_recovers_as_the_same_participant_test() {
    LocalNodeSim::new()
        .with_ipv6()
        .with_room(
            Room::new("room-ipv6-reconnect")
                .with_participant(Participant::single_publisher("alice"))
                .with_participant(Participant::subscriber("viewer")),
        )
        .run(vec![
            Step::Run {
                description: "Alice is on screen over IPv6",
                duration: Duration::from_secs(6),
            },
            Step::Partition {
                description: "Partition Alice's IPv6 path",
                from: "alice",
                to: "server",
            },
            Step::Run {
                description: "Wait for the IPv6 connection to be given up on",
                duration: Duration::from_secs(12),
            },
            Step::Repair {
                description: "Repair Alice's IPv6 path",
                from: "alice",
                to: "server",
            },
            Step::Run {
                description: "Reconnect the same participant over IPv6",
                duration: Duration::from_secs(30),
            },
            Step::CheckIdentityStable {
                description: "IPv6 recovery keeps Alice's identity",
                participant: "alice",
            },
            Step::CheckVideoQualityInterval {
                description: "The viewer sees Alice again over IPv6",
                participant: "viewer",
                quality: VideoQuality::min_frames(50).allow_gaps(3),
            },
        ]);
}
