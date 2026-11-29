//! Bounded safety over complete local Chitchat observations, not over gossip schedules.

use chitchat::transport::ChannelTransport;
use chitchat::{ChitchatId, DeletionStatus, VersionedValue, spawn_chitchat};
use tokio::{sync::watch, time};

use super::fixtures::{incarnation, protocol_config};
use super::*;

#[derive(Clone, Copy, Debug)]
struct Record<'a> {
    id: &'a Incarnation,
    liveness: Liveness,
    build: Option<&'a str>,
}

impl<'a> Record<'a> {
    fn new(id: &'a Incarnation, liveness: Liveness) -> Self {
        Self {
            id,
            liveness,
            build: Some("original"),
        }
    }

    fn wire(self) -> Vec<(String, String)> {
        vec![
            ("pb.schema".into(), "1".into()),
            match self.build {
                Some(build) => ("meta.build".into(), build.into()),
                None => ("meta.bad key".into(), "invalid".into()),
            },
        ]
    }
}

fn observer() -> Incarnation {
    Incarnation {
        node_id: NodeId::from_bytes([0, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 2]),
        ..incarnation(9, 7950)
    }
}

fn chitchat_id(id: &Incarnation) -> ChitchatId {
    ChitchatId::new(
        id.node_id.to_string(),
        id.generation_id,
        id.gossip_advertise_addr,
    )
}

fn install(state: &mut Chitchat, record: Record<'_>) {
    let wire = record.wire();
    let max_version = wire.len() as u64;
    state.reset_node_state_if_update(
        &chitchat_id(record.id),
        wire.into_iter().zip(1..).map(|((key, value), version)| {
            (
                key,
                VersionedValue {
                    value,
                    version,
                    status: DeletionStatus::Set,
                },
            )
        }),
        max_version,
        0,
    );
}

// Materialize each input once. The finite polling budget is fixture setup:
// the safety checks below don't require Chitchat to deliver any given sequence.
async fn observation(records: &[Record<'_>]) -> Chitchat {
    let local = observer();
    let transport = ChannelTransport::default();
    let source = spawn_chitchat(
        protocol_config(&local),
        Record::new(&local, Liveness::Live).wire(),
        &transport,
    )
    .await
    .unwrap();
    let mut peers = Vec::new();
    for &record in records {
        match record.liveness {
            Liveness::Live => {
                let mut config = protocol_config(record.id);
                config.seed_nodes = vec![local.gossip_advertise_addr.to_string()];
                peers.push(
                    spawn_chitchat(config, record.wire(), &transport)
                        .await
                        .unwrap(),
                );
            }
            Liveness::Suspected => source.with_chitchat(|state| install(state, record)).await,
            Liveness::Known => (),
        }
    }
    let protocol = source.chitchat();
    time::timeout(Duration::from_secs(16), async {
        loop {
            let ready = source
                .with_chitchat(|state| {
                    records.iter().all(|record| {
                        let id = chitchat_id(record.id);
                        match record.liveness {
                            Liveness::Live => {
                                state.live_nodes().any(|live| live == &id)
                                    && state.node_state(&id).and_then(|node| node.get("pb.schema"))
                                        == Some("1")
                            }
                            Liveness::Suspected => state.dead_nodes().any(|dead| dead == &id),
                            Liveness::Known => true,
                        }
                    })
                })
                .await;
            if ready {
                break;
            }
            time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("could not materialize complete input: {records:?}"));
    source.shutdown().await.unwrap();
    for peer in peers {
        peer.shutdown().await.unwrap();
    }
    #[expect(
        clippy::disallowed_types,
        reason = "take exclusive ownership of Chitchat's shared state after joining its task"
    )]
    let mut state = std::sync::Arc::into_inner(protocol).unwrap().into_inner();
    for &record in records {
        if record.liveness == Liveness::Known {
            install(&mut state, record);
        }
    }
    state
}

#[tokio::test(start_paused = true)]
async fn bounded_traces_match_the_full_observation_oracle() {
    use Liveness::{Known, Live, Suspected};

    let a = incarnation(1, 7946);
    let b = incarnation(1, 7947);
    let c = incarnation(2, 7948);
    let d = incarnation(2, 7949);
    let malformed = Record {
        build: None,
        ..Record::new(&c, Live)
    };
    let inputs: [&[Record<'_>]; 13] = [
        &[],
        &[Record::new(&a, Known)],
        &[Record::new(&a, Live)],
        &[Record::new(&a, Suspected)],
        &[Record::new(&b, Live)],
        &[Record::new(&a, Live), Record::new(&b, Live)],
        &[Record::new(&c, Live)],
        &[Record::new(&d, Live)],
        &[Record::new(&a, Live), Record::new(&c, Known)],
        &[Record::new(&a, Live), Record::new(&c, Suspected)],
        &[Record::new(&a, Live), malformed],
        &[Record::new(&a, Live), Record::new(&c, Live)],
        &[Record::new(&c, Live), Record::new(&d, Known)],
    ];
    let mut protocols = Vec::new();
    for input in inputs {
        protocols.push(observation(input).await);
    }

    let local = observer();
    for i in 0..inputs.len() {
        for j in 0..inputs.len() {
            for k in 0..inputs.len() {
                let trace = [i, j, k];
                let mut view = View::new();
                for (step, &index) in trace.iter().enumerate() {
                    view.reconcile(&protocols[index]).unwrap();
                    // No time elapses during the trace. Derive both expectations
                    // from the input prefix, without a mutable history algorithm.
                    let seen: Vec<_> = trace[..=step].iter().flat_map(|&t| inputs[t]).collect();
                    let highest = seen.iter().map(|record| record.id.generation_id).max();
                    let mut generations = BTreeMap::from([(local.node_id, local.generation_id)]);
                    generations.extend(highest.map(|generation| (a.node_id, generation)));
                    let context = (trace, step);
                    assert_eq!(
                        view.snapshot.highest_generations, generations,
                        "{context:?}"
                    );
                    assert_eq!(
                        view.snapshot.members.len(),
                        inputs[index].len() + 1,
                        "{context:?}"
                    );
                    for record in inputs[index]
                        .iter()
                        .copied()
                        .chain([Record::new(&local, Live)])
                    {
                        let member = &view.snapshot.members[record.id];
                        let generation = record.id.generation_id;
                        let current = generations[&record.id.node_id] == generation;
                        let different_address = |other: &Record<'_>| {
                            other.id.node_id == record.id.node_id
                                && other.id.generation_id == generation
                                && other.id.gossip_advertise_addr != record.id.gossip_advertise_addr
                        };
                        let conflict = inputs[index].iter().any(different_address)
                            || (current && seen.iter().copied().any(different_address));
                        let expected = Member {
                            liveness: record.liveness,
                            superseded: !current,
                            conflicting: conflict,
                            supported: record.build.is_some(),
                            metadata: record
                                .build
                                .into_iter()
                                .map(|value| ("build".into(), value.into()))
                                .collect(),
                        };
                        assert_eq!(member, &expected, "{context:?} {record:?}");
                        assert_eq!(
                            member.is_usable(),
                            record.liveness == Live
                                && record.build.is_some()
                                && current
                                && !conflict,
                            "{context:?} {record:?}",
                        );
                    }
                }
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_coalesced_reader_gets_retained_evidence_without_intermediate_deltas() {
    let a = incarnation(1, 7946);
    let b = incarnation(2, 7947);
    let c = incarnation(2, 7948);
    let initial = observation(&[Record::new(&a, Liveness::Live)]).await;
    let conflicting = observation(&[
        Record::new(&b, Liveness::Live),
        Record::new(&c, Liveness::Known),
    ])
    .await;
    let absent = observation(&[]).await;
    let rejoined = observation(&[
        Record::new(&a, Liveness::Live),
        Record::new(&b, Liveness::Live),
    ])
    .await;
    let mut view = View::new();
    view.reconcile(&initial).unwrap();
    let (publisher, mut reader) = watch::channel(view.snapshot.clone());
    let initial_revision = reader.borrow_and_update().revision;
    for protocol in [&conflicting, &absent, &rejoined] {
        assert!(view.reconcile(protocol).unwrap());
        publisher.send_replace(view.snapshot.clone());
    }

    assert!(reader.has_changed().unwrap());
    let latest = reader.borrow_and_update();
    assert_eq!(latest.revision, initial_revision + 3);
    assert_eq!(
        latest.changes,
        [Change::Joined(a.clone()), Change::Joined(b.clone())]
    );
    assert_eq!(latest.highest_generations[&a.node_id], 2);
    assert!(latest.members[&a].superseded);
    assert!(latest.members[&b].conflicting);
    assert!(!latest.members[&a].is_usable() && !latest.members[&b].is_usable());
    assert!(!latest.members.contains_key(&c));

    // An observer restart deliberately doesn't recover that old conflict, even
    // though the current protocol observation is exactly the same.
    let mut restarted = View::new();
    restarted.reconcile(&rejoined).unwrap();
    assert_eq!(restarted.snapshot.revision, 1);
    assert!(restarted.snapshot.members[&b].is_usable());
    assert!(restarted.snapshot.members[&a].superseded);
    let mut restarted_without_high = View::new();
    restarted_without_high.reconcile(&initial).unwrap();
    assert!(restarted_without_high.snapshot.members[&a].is_usable());
}

#[tokio::test(start_paused = true)]
async fn absent_high_water_and_conflict_expire_after_48_hours() {
    let low = incarnation(1, 7946);
    let high = incarnation(2, 7947);
    let alternate = incarnation(2, 7948);
    let conflicted = observation(&[
        Record::new(&high, Liveness::Live),
        Record::new(&alternate, Liveness::Known),
    ])
    .await;
    let low_only = observation(&[Record::new(&low, Liveness::Live)]).await;
    let high_only = observation(&[Record::new(&high, Liveness::Live)]).await;
    let absent = observation(&[]).await;
    let mut observers = [View::new(), View::new(), View::new()];
    for view in &mut observers {
        view.reconcile(&conflicted).unwrap();
        view.reconcile(&low_only).unwrap();
        assert!(view.snapshot.members[&low].superseded);
    }
    let mut refreshed = View::new();
    refreshed.reconcile(&high_only).unwrap();
    // The lower live record cannot extend the retention of the higher record.
    let horizon = Duration::from_secs(48 * 60 * 60);
    time::advance(horizon).await;
    assert!(!refreshed.reconcile(&high_only).unwrap());
    for view in &mut observers {
        assert!(!view.reconcile(&low_only).unwrap());
        assert_eq!(view.snapshot.highest_generations[&low.node_id], 2);
        assert!(!view.snapshot.members[&low].is_usable());
    }
    time::advance(Duration::from_millis(1)).await;
    observers[0].reconcile(&absent).unwrap();
    assert!(
        !observers[0]
            .snapshot
            .highest_generations
            .contains_key(&low.node_id)
    );
    observers[1].reconcile(&low_only).unwrap();
    assert_eq!(observers[1].snapshot.highest_generations[&low.node_id], 1);
    assert!(observers[1].snapshot.members[&low].is_usable());
    observers[2].reconcile(&high_only).unwrap();
    assert!(observers[2].snapshot.members[&high].is_usable());
    refreshed.reconcile(&low_only).unwrap();
    assert!(refreshed.snapshot.members[&low].superseded);
}

#[tokio::test(start_paused = true)]
async fn malformed_records_contribute_only_valid_identity_evidence() {
    let id = incarnation(2, 7946);
    let old = incarnation(1, 7947);
    let schema = || ("pb.schema".to_owned(), "1".to_owned());
    let cases = [
        Vec::new(),
        vec![("pb.schema".into(), "99".into())],
        vec![schema(), ("meta.bad key".into(), "x".into())],
        vec![schema(), ("meta.large".into(), "x".repeat(1025))],
        std::iter::once(schema())
            .chain((0..17).map(|n| (format!("meta.key{n}"), "x".into())))
            .collect(),
        std::iter::once(schema())
            .chain((0..8).map(|n| (format!("meta.key{n}"), "x".repeat(1024))))
            .collect(),
    ];
    let protocol = |config, wire| {
        Chitchat::with_chitchat_id_and_seeds(config, watch::channel(Default::default()).1, wire)
    };
    for wire in cases {
        let mut state = protocol(protocol_config(&id), wire);
        install(&mut state, Record::new(&old, Liveness::Known));
        let mut view = View::new();
        view.reconcile(&state).unwrap();
        assert_eq!(view.snapshot.highest_generations[&id.node_id], 2);
        assert!(view.snapshot.members[&old].superseded);
        let member = &view.snapshot.members[&id];
        assert_eq!(member.liveness, Liveness::Live);
        assert!(!member.supported && !member.is_usable() && member.metadata.is_empty());
    }

    let zero_port = incarnation(2, 0);
    let mut state = protocol(protocol_config(&zero_port), vec![schema()]);
    install(&mut state, Record::new(&old, Liveness::Known));
    install(&mut state, Record::new(&id, Liveness::Known));
    let mut view = View::new();
    view.reconcile(&state).unwrap();
    assert_eq!(view.snapshot.highest_generations[&id.node_id], 2);
    assert!(view.snapshot.members[&old].superseded);
    assert!(view.snapshot.members[&id].conflicting);
    assert!(!view.snapshot.members[&zero_port].supported);
    assert!(!view.snapshot.members[&zero_port].is_usable());

    let mut invalid_node = protocol_config(&id);
    invalid_node.chitchat_id.node_id = "not-a-node-id".into();
    for config in [invalid_node, protocol_config(&incarnation(0, 7946))] {
        let mut view = View::new();
        view.reconcile(&protocol(config, vec![schema()])).unwrap();
        assert!(view.snapshot.members.is_empty() && view.snapshot.highest_generations.is_empty());
    }
}
