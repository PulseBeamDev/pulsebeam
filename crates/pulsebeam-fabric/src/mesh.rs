//! Weighted paths in one admitted regional mesh.
//! Discovery never grants publication authority.

use std::{collections::BTreeMap, num::NonZeroU16};

use pulsebeam_core::identity::NodeId;
use pulsebeam_runtime::time::Instant;

use crate::{declarations::Role, regional::Member};

mod exchange;
mod lifecycle;
mod search;

pub use exchange::{Exchange, Outbound};
pub use search::MAX_MEMBERS;
pub const MAX_PROVISIONED_PEERS: usize = 16;

#[cfg(test)]
const fn default_link_cost() -> NonZeroU16 {
    const { NonZeroU16::new(100).unwrap() }
}

#[cfg(test)]
pub(crate) fn fixture_member(node: u8, generation: std::num::NonZeroU64) -> Member {
    // Canonical UUIDv7 shape, with a stable identity and ordering in each fixture.
    Member {
        node: NodeId::from_bytes([node, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, 0]),
        generation,
    }
}

#[cfg(test)]
#[allow(
    clippy::arithmetic_side_effects,
    reason = "bounded test graph enumeration"
)]
mod tests;

#[derive(Clone, PartialEq, Eq)]
struct Advertisement {
    pub(super) origin: Member,
    pub(super) role: Role,
    pub(super) neighbors: BTreeMap<Member, NonZeroU16>,
}

/// The graph consumes the current, fresh advertisements from the regional lane.
/// It does not admit or retain remote state itself.
struct Graph<'a>(BTreeMap<NodeId, &'a Advertisement>);

impl<'a> Graph<'a> {
    fn from_reports(reports: impl IntoIterator<Item = &'a Advertisement>) -> Option<Self> {
        let mut nodes = BTreeMap::new();
        for report in reports {
            if nodes.len() == MAX_MEMBERS
                || report.neighbors.len() > MAX_PROVISIONED_PEERS
                || report
                    .neighbors
                    .keys()
                    .any(|peer| peer.node == report.origin.node)
                || nodes.insert(report.origin.node, report).is_some()
            {
                return None;
            }
        }
        Some(Self(nodes))
    }

    fn advertisement(&self, member: Member) -> Option<&Advertisement> {
        self.0
            .get(&member.node)
            .copied()
            .filter(|report| report.origin == member)
    }

    fn cost(a: &Advertisement, b: &Advertisement) -> Option<NonZeroU16> {
        let outgoing = a
            .neighbors
            .get(&b.origin)
            .copied()
            .map_or(0, NonZeroU16::get);
        let incoming = b
            .neighbors
            .get(&a.origin)
            .copied()
            .map_or(0, NonZeroU16::get);
        NonZeroU16::new(search::bilateral_weight(
            a.role.adjacent(b.role),
            outgoing,
            incoming,
        ))
    }

    fn carries(&self, source: Member, path: &[Member]) -> bool {
        let Some(mut from) = self.advertisement(source) else {
            return false;
        };
        for (index, &node) in path.iter().enumerate() {
            let Some(to) = self.advertisement(node) else {
                return false;
            };
            if Self::cost(from, to).is_none()
                || (index < path.len().saturating_sub(1) && to.role != Role::Router)
            {
                return false;
            }
            from = to;
        }
        true
    }

    fn shortest_paths(&self, source: Member) -> BTreeMap<Member, Vec<Member>> {
        self.shortest_paths_with(source, |_, _| true)
    }

    fn standby_for(&self, source: Member, active: &[Member]) -> Option<Vec<Member>> {
        let (&destination, active_relays) = active.split_last()?;
        if !self.carries(source, active) {
            return None;
        }
        let excluded: Vec<_> = active_relays
            .iter()
            .map(|relay| u128::from_be_bytes(*relay.node.as_bytes()))
            .collect();
        self.shortest_paths_with(source, |from, to| {
            lifecycle::standby_admits(
                &excluded,
                u128::from_be_bytes(*to.node.as_bytes()),
                from == source,
                to == destination,
            )
        })
        .remove(&destination)
    }

    // The permit predicate describes a fixed directed graph for this search.
    fn shortest_paths_with(
        &self,
        source: Member,
        permits: impl Fn(Member, Member) -> bool,
    ) -> BTreeMap<Member, Vec<Member>> {
        // Unique NodeIds make map order identical to Member order.
        let members: Vec<_> = self.0.values().copied().collect();
        let index_of = |member| members.binary_search_by_key(&member, |report| report.origin);
        let Ok(source_index) = index_of(source) else {
            return BTreeMap::new();
        };

        let mut weights = vec![vec![0; members.len()]; members.len()];
        for (from, row) in members.iter().zip(&mut weights) {
            for &peer in from.neighbors.keys() {
                let Ok(to_index) = index_of(peer) else {
                    continue;
                };
                if let (Some(to), Some(weight)) = (members.get(to_index), row.get_mut(to_index))
                    && let Some(cost) = Self::cost(from, to)
                    && permits(from.origin, to.origin)
                {
                    *weight = cost.get();
                }
            }
        }
        let network = search::Network {
            weights,
            routers: members
                .iter()
                .map(|report| report.role == Role::Router)
                .collect(),
        };

        members
            .iter()
            .zip(search::shortest_paths(&network, source_index))
            .enumerate()
            .filter_map(|(destination, (report, label))| {
                if destination == source_index {
                    return None;
                }
                let path = label?
                    .hops
                    .into_iter()
                    .skip(1)
                    .map(|hop| members.get(hop).map(|report| report.origin))
                    .collect::<Option<Vec<_>>>()?;
                Some((report.origin, path))
            })
            .collect()
    }
}

struct Route {
    active: Vec<Member>,
    pending: Option<(Vec<Member>, Instant)>,
}

/// Hold only live paths. A lost link or incarnation bypasses the hold; a
/// cheaper healthy path must remain preferred before displacing the old one.
#[derive(Default)]
struct Routes(BTreeMap<Member, Route>);

impl Routes {
    fn reconcile(&mut self, source: Member, graph: &Graph<'_>, now: Instant) {
        let mut preferred = graph.shortest_paths(source);
        self.0.retain(|destination, route| {
            let Some(best) = preferred.remove(destination) else {
                return false;
            };
            let same_path = route.active == best;
            let active_valid = same_path || graph.carries(source, &route.active);
            let preferred_age_s = route.pending.as_ref().and_then(|(candidate, since)| {
                (*candidate == best).then(|| now.saturating_duration_since(*since).as_secs())
            });
            match lifecycle::route_action(same_path, active_valid, preferred_age_s) {
                lifecycle::HoldAction::ClearPending => route.pending = None,
                lifecycle::HoldAction::Switch => {
                    *route = Route {
                        active: best,
                        pending: None,
                    };
                }
                lifecycle::HoldAction::PreserveHold => {}
                lifecycle::HoldAction::RestartHold => route.pending = Some((best, now)),
            }
            true
        });
        self.0.extend(preferred.into_iter().map(|(member, active)| {
            (
                member,
                Route {
                    active,
                    pending: None,
                },
            )
        }));
    }

    fn path(&self, destination: Member) -> Option<&[Member]> {
        Some(&self.0.get(&destination)?.active)
    }
}
