//! Room boundaries.
//!
//! A room is an isolation boundary, not a label. No state - media, data, discovery, selection or
//! routing - may be shared across one, and nothing a participant does in room A may be observable
//! from room B.
//!
//! Every other plan in this suite runs a single room, which is what let a worker-wide audio
//! selector go unnoticed: with one room, "worker-wide" and "room-wide" are the same thing and
//! nothing can tell them apart. These plans exist to tell them apart. Each gives both rooms the
//! same shape, so a leak in either direction is a failure rather than an asymmetry nobody looked
//! at.
//!
//! Topic names are deliberately identical across the two rooms. A boundary that holds only because
//! the two sides picked different names is not a boundary.

use super::common::{LocalNodeSim, Participant, Room, Step};
use pulsebeam_agent_native::agent_core::DataDelivery;
use std::time::Duration;

/// A participant discovers publishers in its own room and nowhere else.
///
/// The gate everything else depends on: a subscriber cannot ask for a track it was never told
/// about, so if discovery is scoped then video, audio and data have no name to cross the boundary
/// with. Asserted in both directions - a leak that only ran one way would otherwise pass here and
/// fail in production for whichever room happened to be second.
#[test]
fn discovery_does_not_cross_rooms_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room-alpha")
                .with_participant(Participant::publisher("alpha_pub", &["q"]))
                .with_participant(Participant::subscriber("alpha_sub")),
        )
        .with_room(
            Room::new("room-beta")
                .with_participant(Participant::publisher("beta_pub", &["q"]))
                .with_participant(Participant::subscriber("beta_sub")),
        )
        .run(vec![
            Step::Run {
                description: "Both rooms join and publish",
                duration: Duration::from_secs(5),
            },
            Step::CheckParticipantsKnown {
                description: "Alpha's subscriber knows only alpha's publisher",
                participant: "alpha_sub",
                expected: &["alpha_pub"],
            },
            Step::CheckParticipantsKnown {
                description: "Beta's subscriber knows only beta's publisher",
                participant: "beta_sub",
                expected: &["beta_pub"],
            },
        ]);
}

/// Video reaches its own room, and only its own room.
///
/// `SubscribeAll` asks for every track the participant has discovered, which is the strongest
/// thing a client can do to pull media toward itself. If the boundary holds, that request cannot
/// name the other room's publisher and the subscriber ends up with exactly its own room's video.
///
/// Each subscriber must decode its own publisher and receive or render no foreign video.
/// Roster isolation and aggregate bytes alone cannot prove the source of the delivered video.
#[test]
fn video_does_not_cross_rooms_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room-alpha")
                .with_participant(Participant::publisher("alpha_pub", &["q"]))
                .with_participant(Participant::subscriber("alpha_sub")),
        )
        .with_room(
            Room::new("room-beta")
                .with_participant(Participant::publisher("beta_pub", &["q"]))
                .with_participant(Participant::subscriber("beta_sub")),
        )
        .run(vec![
            Step::Run {
                description: "Both rooms join and publish",
                duration: Duration::from_secs(5),
            },
            Step::SubscribeAll {
                description: "Alpha's subscriber asks for everything it can see",
                participant: "alpha_sub",
                heights: &[720],
            },
            Step::SubscribeAll {
                description: "Beta's subscriber asks for everything it can see",
                participant: "beta_sub",
                heights: &[720],
            },
            Step::Run {
                description: "Forward whatever that resolved to",
                duration: Duration::from_secs(10),
            },
            Step::CheckParticipantsKnown {
                description: "Asking for everything did not reveal the other room",
                participant: "beta_sub",
                expected: &["beta_pub"],
            },
            Step::CheckParticipantsKnown {
                description: "Alpha still sees only its own room's publisher",
                participant: "alpha_sub",
                expected: &["alpha_pub"],
            },
            Step::CheckRxBytesInterval {
                description: "Beta's subscriber is receiving its own room's video",
                participant: "beta_sub",
                min_bytes: 1,
            },
            Step::CheckVideoDecodedFrom {
                description: "Alpha decodes its own room's publisher",
                participant: "alpha_sub",
                publisher: "alpha_pub",
                min_frames: 1,
                min_resolution: (1, 1),
            },
            Step::CheckVideoNotReceivedFrom {
                description: "Alpha never receives or renders beta's video",
                participant: "alpha_sub",
                publisher: "beta_pub",
            },
            Step::CheckVideoDecodedFrom {
                description: "Beta decodes its own room's publisher",
                participant: "beta_sub",
                publisher: "beta_pub",
                min_frames: 1,
                min_resolution: (1, 1),
            },
            Step::CheckVideoNotReceivedFrom {
                description: "Beta never receives or renders alpha's video",
                participant: "beta_sub",
                publisher: "alpha_pub",
            },
        ]);
}

/// A topic name is scoped to its room, on the realtime lane.
///
/// Both rooms publish and subscribe the same topic string. An unscoped subscription - one that
/// names a topic and no publisher, so it takes every publisher on that topic - is the widest
/// selector the data plane offers and therefore the one most likely to reach past the room.
///
/// The positive and negative claims are both required. Delivery alone would pass if the boundary
/// were absent, and non-delivery alone would pass if the topic were broken.
#[test]
fn unreliable_data_does_not_cross_rooms_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room-alpha")
                .with_participant(Participant::data_participant("alpha_pub"))
                .with_participant(Participant::data_participant("alpha_sub")),
        )
        .with_room(
            Room::new("room-beta")
                .with_participant(Participant::data_participant("beta_pub"))
                .with_participant(Participant::data_participant("beta_sub")),
        )
        .run(vec![
            Step::DeclarePublishTopic {
                mode: DataDelivery::Latest,
                description: "Alpha publishes the topic",
                participant: "alpha_pub",
                topic: "shared_name",
            },
            Step::DeclarePublishTopic {
                mode: DataDelivery::Latest,
                description: "Beta publishes a topic of the same name",
                participant: "beta_pub",
                topic: "shared_name",
            },
            Step::DeclareSubscribeTopic {
                mode: DataDelivery::Latest,
                description: "Alpha subscribes unscoped - every publisher on the topic",
                participant: "alpha_sub",
                topic: "shared_name",
            },
            Step::DeclareSubscribeTopic {
                mode: DataDelivery::Latest,
                description: "Beta subscribes unscoped too",
                participant: "beta_sub",
                topic: "shared_name",
            },
            Step::Run {
                description: "Let both lanes come up",
                duration: Duration::from_millis(500),
            },
            Step::PublishData {
                mode: DataDelivery::Latest,
                description: "Alpha sends something only alpha should see",
                participant: "alpha_pub",
                topic: "shared_name",
                data: b"alpha-secret",
            },
            Step::PublishData {
                mode: DataDelivery::Latest,
                description: "Beta sends something only beta should see",
                participant: "beta_pub",
                topic: "shared_name",
                data: b"beta-secret",
            },
            Step::Run {
                description: "Deliver both",
                duration: Duration::from_millis(500),
            },
            Step::CheckDataReceived {
                description: "Alpha received its own room's payload",
                participant: "alpha_sub",
                topic: "shared_name",
                expected: b"alpha-secret",
            },
            Step::CheckDataNotReceived {
                description: "Alpha never saw beta's",
                participant: "alpha_sub",
                topic: "shared_name",
                excluded: b"beta-secret",
            },
            Step::CheckDataReceived {
                description: "Beta received its own room's payload",
                participant: "beta_sub",
                topic: "shared_name",
                expected: b"beta-secret",
            },
            Step::CheckDataNotReceived {
                description: "Beta never saw alpha's",
                participant: "beta_sub",
                topic: "shared_name",
                excluded: b"alpha-secret",
            },
        ]);
}

/// A topic name is scoped to its room, on the reliable lane.
///
/// The reliable lane resolves through a different arena and carries a reverse route the realtime
/// lane does not, so its room scoping is a separate claim rather than a corollary of the plan
/// above.
///
/// `CheckDataSequence` asserts the exact delivered sequence, so a leak from the other room shows
/// up as an extra element rather than having to be excluded by name.
#[test]
fn latest_data_does_not_cross_rooms_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room-alpha")
                .with_participant(Participant::data_participant("alpha_pub"))
                .with_participant(Participant::data_participant("alpha_sub")),
        )
        .with_room(
            Room::new("room-beta")
                .with_participant(Participant::data_participant("beta_pub"))
                .with_participant(Participant::data_participant("beta_sub")),
        )
        .run(vec![
            Step::DeclarePublishTopic {
                mode: DataDelivery::Latest,
                description: "Alpha declares the latest topic",
                participant: "alpha_pub",
                topic: "shared_name",
            },
            Step::DeclarePublishTopic {
                mode: DataDelivery::Latest,
                description: "Beta declares an latest topic of the same name",
                participant: "beta_pub",
                topic: "shared_name",
            },
            Step::DeclareSubscribeTopic {
                mode: DataDelivery::Latest,
                description: "Alpha subscribes",
                participant: "alpha_sub",
                topic: "shared_name",
            },
            Step::DeclareSubscribeTopic {
                mode: DataDelivery::Latest,
                description: "Beta subscribes",
                participant: "beta_sub",
                topic: "shared_name",
            },
            Step::Run {
                description: "Open the latest channels",
                duration: Duration::from_millis(500),
            },
            Step::PublishData {
                mode: DataDelivery::Latest,
                description: "Alpha sends",
                participant: "alpha_pub",
                topic: "shared_name",
                data: b"alpha-1",
            },
            Step::PublishData {
                mode: DataDelivery::Latest,
                description: "Beta sends",
                participant: "beta_pub",
                topic: "shared_name",
                data: b"beta-1",
            },
            Step::Run {
                description: "Deliver both",
                duration: Duration::from_millis(500),
            },
            Step::CheckDataSequence {
                description: "Alpha's sequence contains its own room's message and nothing else",
                participant: "alpha_sub",
                topic: "shared_name",
                expected: &[b"alpha-1"],
            },
            Step::CheckDataSequence {
                description: "Beta's sequence contains its own room's message and nothing else",
                participant: "beta_sub",
                topic: "shared_name",
                expected: &[b"beta-1"],
            },
        ]);
}
/// Audio selection is a per-room decision. A loud room must not silence a quiet one.
///
/// Room alpha has four speakers talking over each other, one more than `MAX_SEND_AUDIO_SLOTS`.
/// Room beta has one quiet speaker and one listener, and nothing in beta competes for anything:
/// its listener has three slots and one voice to put in them.
///
/// The routing is not what is under test - control fans audio out by room, so beta's listener has
/// a correct plan naming beta's speaker. What decides this is the selector those packets pass
/// through on the way to that plan.
///
/// Four speakers in alpha rather than three, so a steal is guaranteed: a slot's owner is never
/// made to re-contend, so with exactly three the streams that sent first would keep their slots.
/// The steal always takes the quietest slot, which at -70 dBov against -30 is beta's speaker.
///
/// The claim is about a *later* window rather than the whole run. Whether beta's speaker grabs a
/// slot during startup, before alpha has ramped up, depends on arrival order and so on the seed -
/// and a cumulative "was ever heard" check passes on the strength of that one early moment even
/// though the speaker is silenced for good a second later.
#[test]
fn audio_selection_does_not_cross_rooms_test() {
    LocalNodeSim::new()
        .with_room(
            Room::new("room-alpha")
                .with_participant(Participant::data_participant("alpha_loud").speaking_at(-30))
                .with_participant(Participant::data_participant("alpha_louder").speaking_at(-25))
                .with_participant(Participant::data_participant("alpha_evenmore").speaking_at(-20))
                .with_participant(Participant::data_participant("alpha_loudest").speaking_at(-15)),
        )
        .with_room(
            Room::new("room-beta")
                .with_participant(Participant::data_participant("beta_speaker").speaking_at(-70))
                .with_participant(Participant::subscriber("beta_listener").hearing(3).with_encoded_audio()),
        )
        .run(vec![
            Step::Run {
                description: "Both rooms talk at once, until alpha has taken every slot",
                duration: Duration::from_secs(10),
            },
            Step::Run {
                description: "Steady state: alpha is saturated and stays that way",
                duration: Duration::from_secs(10),
            },
            Step::CheckEncodedAudioInterval {
                description: "Beta independently decodes actual Opus during the steady-state window, including valid quiet samples",
                participant: "beta_listener",
                corrupt: false,
            },
            Step::CheckAudioCatalogFrom {
                description: "The public source assignment belongs to its own room",
                participant: "beta_listener",
                expected: &["beta_speaker"],
            },
        ]);
}
