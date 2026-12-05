//! Finite projection of the receiver owner, not of the network. WAN supplies
//! install and media observations; the mesh supplies independent geometry.
//! The gate reuses the WAN funding owner rather than simulating byte credit.

use std::collections::{HashSet, VecDeque};

use pulsebeam_core::{
    fabric::{ExtensionKind, MAJOR, Profile, REGISTRY_REVISION, wan::Window},
    identity::NodeId,
};
use pulsebeam_link::{FabricIngress, FabricPurpose, LinkControl, LinkTime, NodeRouteKey};

use super::*;
use crate::{
    entity::{ConnectionId, ProjectId, ProjectRoomKey, RoomId, TrackKind},
    link::{
        WanDelivery,
        routing::{LiveNetworkChild, repair::MediaInterest},
    },
    route::RoutePartition,
    route::{NodeRouteAddress, RouteId, publication::PublisherAnchor},
};
use pulsebeam_fabric::media::fanout::Emission;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Observation {
    Pending,
    Quiet,
    Fresh,
    Stale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Arm {
    source: usize,
    observation: Observation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Topology {
    Pair,
    Reversed,
    Left,
    SharedAssociation,
    Isolated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct State {
    selected: Option<usize>,
    topology: Topology,
    arms: [Option<Arm>; 2],
    drained: Option<usize>,
}

impl State {
    const INITIAL: Self = Self {
        selected: Some(0),
        topology: Topology::Pair,
        arms: [None; 2],
        drained: None,
    };

    fn expected_fresh(self) -> [bool; 2] {
        std::array::from_fn(|i| {
            let offered = match self.topology {
                Topology::Pair | Topology::Reversed => true,
                Topology::Left | Topology::SharedAssociation => i == 0,
                Topology::Isolated => false,
            };
            offered
                && self.arms.get(i).copied().flatten().is_some_and(|arm| {
                    Some(arm.source) == self.selected && arm.observation == Observation::Fresh
                })
        })
    }
}

struct Fixture {
    now: Instant,
    descriptor: Track,
    sources: [WanSourceWindow; 2],
    local: Member,
    relays: [Member; 2],
    edges: [Edge; 2],
}

impl Fixture {
    fn new() -> Self {
        let mut link = LinkControl::<WanDelivery>::new(|| LinkTime::from_nanos(0)).unwrap();
        let members = [1, 2, 3, 4].map(|id| Member {
            node: NodeId::from_bytes([id; 16]),
            generation: NonZeroU64::MIN,
        });
        let [local, left, right, origin] = members;
        let edges = [left, right].map(|member| Edge {
            link: super::super::Link {
                member,
                stream: NonZeroU64::MIN,
            },
            network: link.reserve_network_id().unwrap(),
        });
        let room = ProjectRoomKey {
            project: ProjectId::new(),
            room: RoomId::new("model").unwrap(),
        };
        let connection = ConnectionId::from_bytes([1; 16]);
        let publication = connection.fixture_publication(TrackKind::Video, "video");
        let emission =
            Emission::new(Profile::H264, &[ExtensionKind::DependencyDescriptor]).unwrap();
        let sources = [NonZeroU64::MIN, NonZeroU64::MAX].map(|incarnation| {
            let publisher = PublisherAnchor {
                connection,
                publication,
                incarnation,
                emission,
            };
            WanSourceWindow {
                origin: Some(origin),
                ..WanSourceWindow::from_sample(room, publisher, 42)
            }
        });
        let descriptor = Track {
            publication_id: publication.as_str(),
            kind: Some(pulsebeam_proto::state::track::Kind::Video(
                pulsebeam_proto::state::VideoTrack {
                    guarantees_video_dd: true,
                    ..Default::default()
                },
            )),
            ..Track::default()
        };
        Self {
            now: Instant::now(),
            descriptor,
            sources,
            local,
            relays: [left, right],
            edges,
        }
    }

    fn permit(&self, source: usize) -> Permit<'_> {
        Permit {
            source: *self.sources.get(source).expect("model source index"),
            descriptor: &self.descriptor,
            signed: &[],
            issued_ms: 0,
            expires: self.now + Duration::from_secs(1),
        }
    }

    fn hop(&self, arm: usize) -> Hop {
        Hop {
            upstream: *self.edges.get(arm).expect("model arm index"),
            path: ProtectionPath::new(
                vec![
                    self.local,
                    *self.relays.get(arm).expect("model relay index"),
                    self.sources[0].origin.unwrap(),
                ],
                NonZeroU64::MIN,
            )
            .unwrap(),
        }
    }

    fn index(&self, hop: &Hop) -> usize {
        usize::from(hop.upstream.link.member == self.relays[1])
    }

    fn plan(&self, source: usize, topology: Topology) -> RoutePlan<'_> {
        let [left, mut right] = [self.hop(0), self.hop(1)];
        let (primary, standby) = match topology {
            Topology::Pair => (Some(left), Some(right)),
            Topology::Reversed => (Some(right), Some(left)),
            Topology::Left => (Some(left), None),
            Topology::SharedAssociation => {
                right.upstream.network = left.upstream.network;
                (Some(left), Some(right))
            }
            Topology::Isolated => (None, None),
        };
        RoutePlan::new(self.permit(source), primary, standby)
    }

    fn input(&self, permit: Permit<'_>, hop: Hop) -> Input<()> {
        let source = permit.source;
        let label = u32::try_from(self.index(&hop)).unwrap() + 1;
        let ack = WanLiveRouteAck {
            room: source.room,
            publication: source.publisher.publication,
            incarnation: source.publisher.incarnation,
            sequence_anchor: source.sequence_anchor,
            offer_cut: source.offer_cut,
            window: Window::new(
                Profile::H264,
                source.window_start,
                source.forms(),
                NonZeroU32::new(label).unwrap(),
                source.publisher.emission.wire_profile().1,
            )
            .unwrap(),
        };
        Input::new(permit, hop, ack, (), self.now)
    }

    fn legs(&self, state: State) -> ReceiveLegs {
        let legs = state
            .arms
            .iter()
            .enumerate()
            .filter_map(|(i, arm)| Some(self.input(self.permit(arm.as_ref()?.source), self.hop(i))))
            .collect();
        ReceiveLegs {
            canonical: self.edges[0].network,
            legs,
        }
    }

    fn fresh(&self, state: State, leg: &Input<()>) -> bool {
        let installed_media = state
            .arms
            .get(self.index(&leg.hop))
            .copied()
            .flatten()
            .and_then(|arm| match arm.observation {
                Observation::Pending | Observation::Quiet => None,
                Observation::Fresh => Some(self.now),
                Observation::Stale => Some(self.now - MEDIA_FRESH),
            });
        media_is_fresh(installed_media, self.now)
    }

    fn count(&self, state: State) -> usize {
        state.selected.map_or(0, |source| {
            self.legs(state)
                .fresh_count(&self.plan(source, state.topology), self.now, |leg| {
                    self.fresh(state, leg)
                })
        })
    }

    fn interest(&self, leg: &Input<()>) -> MediaInterest {
        MediaInterest {
            parent: LiveNetworkChild {
                ingress: FabricIngress {
                    association: leg.hop.upstream.network,
                    key: NodeRouteKey::from_bytes(leg.ack.window.ssrc().get().to_be_bytes()),
                    purpose: FabricPurpose::Live,
                },
                destination: NodeRouteAddress::new(RouteId::new(RoutePartition::new(1), 1), 1),
                publication: leg.ack.publication,
                incarnation: leg.ack.incarnation,
                major: MAJOR,
                revision: REGISTRY_REVISION,
                sequence_anchor: leg.ack.sequence_anchor,
                emission: leg.source.publisher.emission,
                window: Some(leg.ack.window),
            },
            branch: NonZeroU64::MIN,
            position: leg.ack.sequence_anchor,
            expires: self.now + Duration::from_millis(1),
        }
    }
}

struct Effects<'a> {
    fixture: &'a Fixture,
    arms: [Option<Arm>; 2],
}

impl ReceiveEffects for Effects<'_> {
    fn retain(&mut self, leg: &mut Input<()>, _: Permit<'_>) -> bool {
        self.arms
            .get(self.fixture.index(&leg.hop))
            .is_some_and(Option::is_some)
    }

    fn stage(&mut self, permit: Permit<'_>, hop: Hop, _: NetworkId) -> Option<Input<()>> {
        let source = self
            .fixture
            .sources
            .iter()
            .position(|source| *source == permit.source)
            .unwrap();
        let slot = self
            .arms
            .get_mut(self.fixture.index(&hop))
            .expect("model arm index");
        assert!(slot.is_none(), "staging overwrote a live arm");
        *slot = Some(Arm {
            source,
            observation: Observation::Pending,
        });
        Some(self.fixture.input(permit, hop))
    }

    fn retire(&mut self, leg: Input<()>) {
        assert!(
            self.arms
                .get_mut(self.fixture.index(&leg.hop))
                .and_then(Option::take)
                .is_some()
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum Event {
    Topology(Topology),
    Select(Option<usize>),
    Reconcile,
    Install(usize),
    Media(usize),
    Age,
    Drain,
}

impl Event {
    const ALL: [Self; 15] = [
        Self::Topology(Topology::Pair),
        Self::Topology(Topology::Reversed),
        Self::Topology(Topology::Left),
        Self::Topology(Topology::SharedAssociation),
        Self::Topology(Topology::Isolated),
        Self::Select(None),
        Self::Select(Some(0)),
        Self::Select(Some(1)),
        Self::Reconcile,
        Self::Install(0),
        Self::Install(1),
        Self::Media(0),
        Self::Media(1),
        Self::Age,
        Self::Drain,
    ];

    fn apply(self, fixture: &Fixture, mut state: State) -> State {
        match self {
            Self::Topology(topology) => state.topology = topology,
            Self::Select(source) => {
                if source != state.selected {
                    state.drained = None;
                }
                state.selected = source;
            }
            Self::Install(i) => {
                if let Some(Some(arm)) = state.arms.get_mut(i)
                    && arm.observation == Observation::Pending
                {
                    arm.observation = Observation::Quiet;
                }
            }
            Self::Media(i) => {
                if let Some(Some(arm)) = state.arms.get_mut(i)
                    && arm.observation != Observation::Pending
                {
                    arm.observation = Observation::Fresh;
                }
            }
            Self::Age => {
                for arm in state.arms.iter_mut().flatten() {
                    if arm.observation == Observation::Fresh {
                        arm.observation = Observation::Stale;
                    }
                }
            }
            Self::Reconcile | Self::Drain => {
                let mut effects = Effects {
                    fixture,
                    arms: state.arms,
                };
                let mut old = fixture.legs(state);
                if let Some(source) = state.selected {
                    let plan = fixture.plan(source, state.topology);
                    if matches!(self, Self::Reconcile) {
                        let canonical = old.canonical;
                        old = ReceiveLegs::reconcile(
                            Some(old),
                            &plan,
                            canonical,
                            state
                                .drained
                                .map(|i| *fixture.relays.get(i).expect("drained relay")),
                            fixture.now,
                            &mut effects,
                        );
                    } else if let Some(primary) = plan.hops.first() {
                        let i = fixture.index(primary);
                        let relay = *fixture.relays.get(i).expect("primary relay");
                        if old
                            .drainable_primary(&plan, relay, fixture.now, |leg| {
                                fixture.fresh(state, leg)
                            })
                            .is_some()
                        {
                            // The ordinary owner has accepted the drain; execute the protected withdrawal.
                            state.drained = Some(i);
                            old.retire_relay(relay, |leg| effects.retire(leg));
                        }
                    }
                } else if matches!(self, Self::Reconcile) {
                    old.retire(|leg| effects.retire(leg));
                    assert_eq!(effects.arms, [None; 2]);
                    state.arms = effects.arms;
                    return state;
                }
                assert_eq!(old.legs.len(), effects.arms.iter().flatten().count());
                for leg in &old.legs {
                    let arm = effects
                        .arms
                        .get(fixture.index(&leg.hop))
                        .copied()
                        .flatten()
                        .unwrap();
                    assert_eq!(leg.source, fixture.permit(arm.source).source);
                }
                state.arms = effects.arms;
            }
        }
        state
    }
}

#[test]
fn finite_receiver_transitions() {
    let fixture = Fixture::new();
    let initial = State::INITIAL;
    let mut queue = VecDeque::from([initial]);
    let mut seen = HashSet::from([initial]);
    let mut rejected = [false; 5];
    let mut edges = 0;
    while let Some(state) = queue.pop_front() {
        let expected = state
            .expected_fresh()
            .into_iter()
            .filter(|fresh| *fresh)
            .count();
        assert_eq!(fixture.count(state), expected, "{state:?}");
        if let Some(source) = state.selected {
            let plan = fixture.plan(source, state.topology);
            let legs = fixture.legs(state);
            // Dropping one guard at a time must let an otherwise plausible pair through.
            rejected[0] |= expected != 2 && legs.fresh_count(&plan, fixture.now, |_| true) == 2;
            rejected[1] |= expected != 2
                && legs.fresh_count(&plan, fixture.now, |leg| {
                    state
                        .arms
                        .get(fixture.index(&leg.hop))
                        .copied()
                        .flatten()
                        .is_some_and(|arm| {
                            matches!(arm.observation, Observation::Fresh | Observation::Stale)
                        })
                }) == 2;
            rejected[2] |= expected != 2
                && matches!(state.topology, Topology::Pair | Topology::Reversed)
                && legs.legs.len() == 2
                && legs.legs.iter().all(|leg| fixture.fresh(state, leg));
            if state.topology == Topology::SharedAssociation
                && state.arms.iter().all(|arm| {
                    arm.is_some_and(|arm| {
                        arm.source == source && arm.observation == Observation::Fresh
                    })
                })
            {
                let mut right = fixture.hop(1);
                right.upstream.network = fixture.edges[0].network;
                let left = fixture.hop(0);
                let bypass = RoutePlan {
                    permit: plan.permit,
                    hops: [left.clone(), right.clone()].into_iter().collect(),
                };
                let correlated = ReceiveLegs {
                    canonical: legs.canonical,
                    legs: [left, right]
                        .map(|hop| fixture.input(plan.permit, hop))
                        .into_iter()
                        .collect(),
                };
                assert_eq!(correlated.fresh_count(&plan, fixture.now, |_| true), 1);
                rejected[3] |= correlated.fresh_count(&bypass, fixture.now, |_| true) == 2;
            }
            for leg in &legs.legs {
                let mut interest = fixture.interest(leg);
                let other = legs.alternate_repair_leg(&plan, interest, fixture.now, |leg| {
                    fixture.fresh(state, leg)
                });
                assert_eq!(other.is_some(), expected == 2, "{state:?}");
                if let Some(other) = other {
                    assert_ne!(leg.hop.upstream.network, other.hop.upstream.network);
                    interest.expires = fixture.now;
                    let expired = legs.alternate_repair_leg(&plan, interest, fixture.now, |leg| {
                        fixture.fresh(state, leg)
                    });
                    assert!(expired.is_none());
                    // Keeping the otherwise identical request live admits the counterfactual late attempt.
                    rejected[4] = true;
                }
            }
        }
        for event in Event::ALL {
            let next = event.apply(&fixture, state);
            edges += 1;
            if seen.insert(next) {
                queue.push_back(next);
            }
        }
    }
    assert_eq!(
        rejected, [true; 5],
        "negative controls: pending, stale, source, association, deadline"
    );
    println!(
        "checked {} reachable receiver states and {edges} transitions; all five negative controls reached",
        seen.len()
    );
}

#[test]
fn lifecycle_witnesses() {
    use Event::{Drain, Install, Media, Reconcile, Select, Topology as SetTopology};
    let fixture = Fixture::new();
    let run = |state, events: &[Event]| {
        events
            .iter()
            .fold(state, |s, event| event.apply(&fixture, s))
    };
    let staged = run(State::INITIAL, &[Reconcile]);
    assert_eq!(fixture.count(staged), 0);
    let protected = run(staged, &[Install(0), Media(0), Install(1), Media(1)]);
    assert_eq!(fixture.count(protected), 2);

    // Ordinary ingress consults this exact fresh_on predicate before moving a
    // viewer to the already-live base leg. Reordering the pair keeps both arms.
    let warm = |state, i| {
        fixture
            .legs(state)
            .fresh_on(fixture.sources[0], fixture.hop(i).upstream, |leg| {
                fixture.fresh(state, leg)
            })
    };
    assert!(!warm(staged, 1));
    assert!(warm(protected, 1));
    let handoff = run(protected, &[SetTopology(Topology::Reversed), Reconcile]);
    assert_eq!(handoff.arms, protected.arms);
    assert_eq!(fixture.count(handoff), 2);

    let single = run(protected, &[SetTopology(Topology::Left), Reconcile]);
    assert_eq!(fixture.count(single), 1);
    assert!(single.arms[1].is_none());
    let isolated = run(single, &[SetTopology(Topology::Isolated), Reconcile]);
    assert_eq!(isolated.arms, [None; 2]);
    let restoring = run(
        isolated,
        &[
            SetTopology(Topology::Pair),
            Reconcile,
            Install(0),
            Media(0),
            Install(1),
        ],
    );
    assert_eq!(fixture.count(restoring), 1);
    assert_eq!(fixture.count(run(restoring, &[Media(1)])), 2);
    let stopped = run(protected, &[Select(None), Reconcile]);
    assert_eq!(stopped.arms, [None; 2]);
    assert_eq!(fixture.count(stopped), 0);

    assert_eq!(run(staged, &[Drain]), staged);
    let drained = run(protected, &[Drain, Reconcile]);
    assert_eq!(drained.drained, Some(0));
    assert!(drained.arms[0].is_none());
    assert!(warm(drained, 1));
    assert_eq!(fixture.count(drained), 1);
    let replacement = run(drained, &[Select(Some(1)), Reconcile]);
    assert_eq!(replacement.drained, None);
    assert_eq!(fixture.count(replacement), 0);
    assert_eq!(
        fixture.count(run(
            replacement,
            &[Install(0), Media(0), Install(1), Media(1)]
        )),
        2
    );
    println!(
        "reached warm handoff, standby and both loss, degraded and full restoration, stop, drain refusal and drain survivor, and replacement"
    );
}
