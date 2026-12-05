use super::*;
use crate::{
    cluster::MAX_CATALOG_MEMBERS,
    entity::{ProjectId, RoomId},
};
use pulsebeam_core::identity::NodeId;
use std::{collections::BTreeMap, time::Duration};

struct View {
    scope: ReadScope,
    revision: owner::Revision,
    participants: &'static [&'static str],
}

impl RoomRead for View {
    fn scope(&self) -> ReadScope {
        self.scope
    }

    fn revision(&self) -> owner::Revision {
        self.revision
    }

    fn next(&self, after: Option<&str>) -> Result<ReadStep, wire::FailureCode> {
        Ok(self
            .participants
            .iter()
            .find(|&&id| after.is_none_or(|after| id > after))
            .map_or(ReadStep::Exhausted, |&id| {
                ReadStep::Row(owner::Candidate {
                    canonical: id.into(),
                    entry: Some(wire::CatalogParticipantEntry::default()),
                })
            }))
    }
}

fn declaration(changed_at: u64) -> DeclarationId {
    DeclarationId {
        stream: NonZeroU64::MIN,
        interest: NonZeroU64::MIN,
        changed_at: NonZeroU64::new(changed_at).unwrap(),
    }
}

fn view(participants: &'static [&'static str]) -> View {
    View {
        scope: ReadScope {
            room: ProjectRoomKey {
                project: ProjectId::from_bytes([1; 16]),
                room: RoomId::new("room").unwrap(),
            },
            viewer: ConnectionId::new(),
            authorization: 1,
        },
        revision: owner::Revision {
            presence: 5,
            publications: 7,
        },
        participants,
    }
}

#[test]
fn coverage_counts_only_fresh_distinct_expected_incarnations_and_merges_in_order() {
    let now = Instant::now();
    let fresh = now.checked_add(Duration::from_secs(1)).unwrap();
    let local = view(&["b"]);
    let remote = View {
        participants: &["a", "c"],
        ..local
    };
    let empty = View {
        participants: &[],
        ..local
    };
    let unrelated = View {
        scope: ReadScope {
            authorization: 2,
            ..local.scope
        },
        ..local
    };
    let a = (NodeId::new(), NonZeroU64::MIN);
    let b = (NodeId::new(), NonZeroU64::MIN);
    let restarted = (b.0, NonZeroU64::new(2).unwrap());
    let reply = |peer, fresh_until, view| Reply {
        peer,
        declaration: declaration(1),
        fresh_until,
        view,
    };
    let ready_reply = |peer, fresh_until, view| Observation::Ready(reply(peer, fresh_until, view));
    let missing = Responders::at_cut(
        &local,
        [a, b],
        [
            ready_reply(a, fresh, &remote),
            ready_reply(b, now, &empty),
            ready_reply(b, fresh, &unrelated),
            ready_reply(restarted, fresh, &empty),
            Observation::Gap {
                peer: b,
                scope: unrelated.scope,
            },
        ],
        now,
    )
    .unwrap();
    assert!(missing.cut().partial());
    assert_eq!(missing.scan_cost(), 1);
    assert!(matches!(missing.next(None).unwrap(), ReadStep::Row(row) if row.canonical == "b"));
    let ready = Responders::at_cut(
        &local,
        [a, b],
        [
            ready_reply(b, fresh, &empty),
            ready_reply(a, fresh, &remote),
        ],
        now,
    )
    .unwrap();
    assert!(!ready.cut().partial());
    assert_eq!(ready.scan_cost(), 3);
    assert_ne!(missing.cut(), ready.cut());
    for (after, expected) in [
        (None, Some("a")),
        (Some("a"), Some("b")),
        (Some("b"), Some("c")),
        (Some("c"), None),
    ] {
        let next = match ready.next(after).unwrap() {
            ReadStep::Row(row) => Some(row.canonical),
            ReadStep::Exhausted => None,
            ReadStep::Refill => panic!("unexpected refill"),
        };
        assert_eq!(next.as_deref(), expected);
    }
    let new_cut = Responders::at_cut(
        &local,
        [a, restarted],
        [
            ready_reply(a, fresh, &remote),
            ready_reply(restarted, fresh, &empty),
        ],
        now,
    )
    .unwrap();
    assert!(!new_cut.cut().partial());
    assert_ne!(ready.cut(), new_cut.cut());
    let resynced = Responders::at_cut(
        &local,
        [a, b],
        [
            ready_reply(a, fresh, &remote),
            Observation::Ready(Reply {
                declaration: declaration(2),
                ..reply(b, fresh, &empty)
            }),
        ],
        now,
    )
    .unwrap();
    assert!(!resynced.cut().partial());
    assert_ne!(ready.cut(), resynced.cut());
    assert!(matches!(
        Responders::at_cut(
            &local,
            [a, b],
            [
                ready_reply(a, fresh, &remote),
                ready_reply(a, fresh, &remote)
            ],
            now
        ),
        Err(wire::FailureCode::ResourceGone)
    ));
}

#[test]
fn finalized_empty_room_counts_for_only_its_live_scope_and_stream() {
    let now = Instant::now();
    let fresh = now.checked_add(Duration::from_secs(1)).unwrap();
    let local = view(&["a"]);
    let peer = (NodeId::new(), NonZeroU64::MIN);
    let old_generation = (peer.0, NonZeroU64::new(2).unwrap());
    let empty = |peer, scope, stream, fresh_until| Observation::Empty {
        peer,
        scope,
        stream,
        interest: NonZeroU64::MIN,
        changed_at: NonZeroU64::MIN,
        fresh_until,
    };
    let cut = |observations| Responders::at_cut(&local, [peer], observations, now).unwrap();
    assert!(
        cut([empty(old_generation, local.scope, NonZeroU64::MIN, fresh)])
            .cut()
            .partial()
    );
    assert!(
        cut([empty(peer, local.scope, NonZeroU64::MIN, now)])
            .cut()
            .partial()
    );
    let other_scope = ReadScope {
        authorization: 2,
        ..local.scope
    };
    assert!(
        cut([empty(peer, other_scope, NonZeroU64::MIN, fresh)])
            .cut()
            .partial()
    );
    let ready = cut([empty(peer, local.scope, NonZeroU64::MIN, fresh)]);
    assert!(!ready.cut().partial());
    assert_eq!(ready.scan_cost(), 1);
    assert!(matches!(ready.next(None).unwrap(), ReadStep::Row(row) if row.canonical == "a"));
    let restarted = cut([empty(peer, local.scope, NonZeroU64::new(2).unwrap(), fresh)]);
    assert_ne!(ready.cut(), restarted.cut());
}

#[test]
fn configured_cut_requires_current_evidence_from_each_owner() {
    let now = Instant::now();
    let soon = now.checked_add(Duration::from_secs(1)).unwrap();
    let later = now.checked_add(Duration::from_secs(2)).unwrap();
    let local = view(&[]);
    let [a, b, gateway] = std::array::from_fn(|_| NodeId::new());
    let [old, current, interest, changed_at] = [1, 2, 3, 4].map(|n| NonZeroU64::new(n).unwrap());
    let a = (a, old);
    let b = (b, current);
    let declaration = DeclarationId {
        stream: old,
        interest,
        changed_at,
    };
    let answer = View {
        revision: owner::Revision {
            presence: 19,
            publications: 23,
        },
        ..local
    };
    let first_view = View {
        revision: owner::Revision {
            presence: 11,
            publications: 13,
        },
        ..local
    };
    let ready = |peer, view, fresh_until| {
        Observation::Ready(Reply {
            peer,
            declaration,
            view,
            fresh_until,
        })
    };
    let empty = |peer, scope, fresh_until| Observation::Empty {
        peer,
        scope,
        stream: current,
        interest,
        changed_at,
        fresh_until,
    };
    let gap = |peer, scope| Observation::Gap { peer, scope };
    let unrelated_scopes = [
        ReadScope {
            room: ProjectRoomKey {
                project: ProjectId::from_bytes([2; 16]),
                ..local.scope.room
            },
            ..local.scope
        },
        ReadScope {
            room: ProjectRoomKey {
                room: RoomId::new("other").unwrap(),
                ..local.scope.room
            },
            ..local.scope
        },
        ReadScope {
            viewer: ConnectionId::new(),
            ..local.scope
        },
        ReadScope {
            authorization: local.scope.authorization + 1,
            ..local.scope
        },
    ];
    let foreign = unrelated_scopes.map(|scope| View { scope, ..answer });
    let previous_b = (b.0, old);
    let future_b = (b.0, current.checked_add(1).unwrap());
    let gateway = (gateway, current);
    let noise = [
        ready(previous_b, &answer, later),
        empty(previous_b, local.scope, later),
        gap(previous_b, local.scope),
        ready(future_b, &answer, later),
        empty(future_b, local.scope, later),
        gap(future_b, local.scope),
        ready(gateway, &answer, later),
        ready(gateway, &answer, later),
        empty(gateway, local.scope, later),
        gap(gateway, local.scope),
        ready(b, &answer, now),
        empty(b, local.scope, now),
    ]
    .into_iter()
    .chain(foreign.iter().flat_map(|view| {
        [
            ready(b, view, later),
            empty(b, view.scope, later),
            gap(b, view.scope),
        ]
    }));

    let catalog = ReadyRevision::Catalog {
        declaration,
        catalog: answer.revision,
    };
    let absent = ReadyRevision::Empty {
        stream: current,
        interest,
        changed_at,
    };
    let first_declaration = DeclarationId {
        stream: current,
        ..declaration
    };
    let first = Observation::Ready(Reply {
        peer: a,
        declaration: first_declaration,
        fresh_until: later,
        view: &first_view,
    });
    let first_revision = ReadyRevision::Catalog {
        declaration: first_declaration,
        catalog: first_view.revision,
    };
    let second = ready(b, &answer, soon);
    let finalized = empty(b, local.scope, soon);
    for (case, observation, revision, deadline, scan_cost) in [
        ("missing", None, None, None, 1),
        ("current answer", Some(second), Some(catalog), Some(soon), 3),
        (
            "finalized empty",
            Some(finalized),
            Some(absent),
            Some(soon),
            2,
        ),
    ] {
        let responders = Responders::at_cut(
            &local,
            [b, a, a],
            noise.clone().chain(observation).chain([first]),
            now,
        )
        .unwrap_or_else(|_| panic!("{case}: unexpected cut failure"));
        let partial = revision.is_none();
        let expected = BTreeMap::from([
            (a, (!partial).then(|| first_revision.clone())),
            (b, revision),
        ]);
        assert_eq!(
            responders.cut(),
            &Cut {
                local: local.revision,
                peers: expected.into_iter().collect(),
            },
            "{case}"
        );
        assert_eq!(responders.cut().partial(), partial, "{case}");
        assert_eq!(responders.fresh_until(), deadline, "{case}");
        assert_eq!(responders.scan_cost(), scan_cost, "{case}");
    }

    for (case, observations) in [
        ("identical answers", [second, second]),
        ("identical empties", [finalized, finalized]),
        ("answer and empty", [second, finalized]),
        ("answer and gap", [second, gap(b, local.scope)]),
    ] {
        for order in [observations, [observations[1], observations[0]]] {
            assert!(
                matches!(
                    Responders::at_cut(
                        &local,
                        [a, b],
                        noise.clone().chain([first]).chain(order),
                        now
                    ),
                    Err(wire::FailureCode::ResourceGone)
                ),
                "{case} must invalidate the cut"
            );
        }
    }
    assert!(matches!(
        Responders::at_cut(&local, [a, b], [first, gap(b, local.scope)], now),
        Err(wire::FailureCode::ResourceGone)
    ));
    assert!(matches!(
        Responders::at_cut(&local, [a, previous_b, b], [first, second], now),
        Err(wire::FailureCode::ResourceGone)
    ));
}

#[test]
fn catalog_responder_limit_refuses_overload_and_recovers_a_complete_cut() {
    assert_eq!(MAX_CATALOG_MEMBERS, 16);
    let local = view(&["local"]);
    let remote = View {
        participants: &["remote"],
        ..local
    };
    let peers: Vec<_> = (0..=MAX_CATALOG_MEMBERS)
        .map(|_| (NodeId::new(), NonZeroU64::MIN))
        .collect();
    let now = Instant::now();
    let until = now + Duration::from_secs(1);
    let observations = |count: usize, deadline| {
        let (remote, scope) = (&remote, local.scope);
        peers[..count]
            .iter()
            .copied()
            .enumerate()
            .map(move |(i, peer)| {
                if i == 0 {
                    Observation::Ready(Reply {
                        peer,
                        declaration: declaration(1),
                        fresh_until: deadline,
                        view: remote,
                    })
                } else {
                    Observation::Empty {
                        peer,
                        scope,
                        stream: NonZeroU64::MIN,
                        interest: NonZeroU64::MIN,
                        changed_at: NonZeroU64::MIN,
                        fresh_until: deadline,
                    }
                }
            })
    };
    let partial = Responders::at_cut(&local, peers[..16].iter().copied(), [], now).unwrap();
    assert!(partial.cut().partial());
    assert!(matches!(partial.next(None).unwrap(), ReadStep::Row(row) if row.canonical == "local"));
    for count in [15, 16, 17, 16] {
        let cut = Responders::at_cut(
            &local,
            peers[..count].iter().copied(),
            observations(count, until),
            now,
        );
        if count == 17 {
            assert!(matches!(cut, Err(wire::FailureCode::CapacityExceeded)));
        } else {
            let cut = cut.unwrap();
            assert!(!cut.cut().partial());
            assert_eq!(cut.scan_cost(), 2);
            assert!(
                matches!(cut.next(Some("local")).unwrap(), ReadStep::Row(row) if row.canonical == "remote")
            );
            assert!(matches!(
                cut.next(Some("remote")).unwrap(),
                ReadStep::Exhausted
            ));
        }
    }
}

#[test]
fn conflicting_visible_owners_fail_closed() {
    let now = Instant::now();
    let local = view(&["a"]);
    let peer = (NodeId::new(), NonZeroU64::MIN);
    let responders = Responders::at_cut(
        &local,
        [peer],
        [Observation::Ready(Reply {
            peer,
            declaration: declaration(1),
            fresh_until: now.checked_add(Duration::from_secs(1)).unwrap(),
            view: &local,
        })],
        now,
    )
    .unwrap();
    assert!(matches!(
        responders.next(None),
        Err(wire::FailureCode::ResourceGone)
    ));
}
