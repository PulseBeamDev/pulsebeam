use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use pulsebeam_runtime::sync::oneshot;

use super::cutoff::HolderProofs;
use crate::{
    entity::{ConnectionId, EndpointKey},
    route::TransportCutoffTarget,
};

pub(super) struct Submission {
    pub(super) predecessor: Option<TransportCutoffTarget>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LocalCutoffResult {
    Failed,
    WaitingForHolders,
    Drained,
}

struct RetiringPredecessor {
    target: TransportCutoffTarget,
    failed: bool,
}

struct LocalCutoff {
    endpoint: Option<EndpointKey>,
    target: TransportCutoffTarget,
    applied: oneshot::Receiver<TransportCutoffTarget>,
    holders: Option<HolderProofs>,
}

struct DrainingTransport {
    endpoint: Option<EndpointKey>,
    target: TransportCutoffTarget,
    holders: HolderProofs,
}

pub(super) struct RetiringTransports {
    reserved: HashSet<TransportCutoffTarget>,
    // Only the withdrawn tail of an endpoint, never its logical incumbent.
    withdrawn: HashMap<EndpointKey, arrayvec::ArrayVec<RetiringPredecessor, 2>>,
    local_cutoffs: Vec<VecDeque<LocalCutoff>>,
    draining: HashMap<ConnectionId, DrainingTransport>,
}

impl RetiringTransports {
    pub(super) fn new(shards: usize) -> Self {
        Self {
            reserved: HashSet::new(),
            withdrawn: HashMap::new(),
            local_cutoffs: (0..shards).map(|_| VecDeque::new()).collect(),
            draining: HashMap::new(),
        }
    }

    pub(super) fn retain(&mut self, target: TransportCutoffTarget) {
        self.reserved.insert(target);
    }

    pub(super) fn reserved_count(&self) -> usize {
        self.reserved.len()
    }

    pub(super) fn release(&mut self, target: TransportCutoffTarget) -> bool {
        self.reserved.remove(&target)
    }

    pub(super) fn withdraw(&mut self, endpoint: EndpointKey, target: TransportCutoffTarget) {
        let tail = self.withdrawn.entry(endpoint).or_default();
        if !tail.iter().any(|prior| prior.target == target)
            && tail
                .try_push(RetiringPredecessor {
                    target,
                    failed: false,
                })
                .is_err()
        {
            pulsebeam_runtime::fatal!("materialization must serialize against retiring transports");
        }
    }

    pub(super) fn contains(&self, endpoint: EndpointKey, target: TransportCutoffTarget) -> bool {
        self.withdrawn
            .get(&endpoint)
            .is_some_and(|tail| tail.iter().any(|prior| prior.target == target))
    }

    pub(super) fn submission(
        &self,
        endpoint: EndpointKey,
        incumbent: Option<TransportCutoffTarget>,
    ) -> Result<Option<Submission>, super::ControllerError> {
        let tail = self
            .withdrawn
            .get(&endpoint)
            .map_or(&[][..], |tail| tail.as_slice());
        if tail.iter().any(|prior| prior.failed) {
            return Err(super::ControllerError::ServiceUnavailable);
        }
        let predecessor = match (incumbent, tail) {
            (incumbent, []) => incumbent,
            (None, [prior]) => Some(prior.target),
            // Two unresolved removals cannot identify one physical predecessor.
            _ => return Ok(None),
        };
        Ok(Some(Submission { predecessor }))
    }

    pub(super) fn reject(&mut self, endpoint: EndpointKey, target: TransportCutoffTarget) -> bool {
        let Some(prior) = self
            .withdrawn
            .get_mut(&endpoint)
            .and_then(|tail| tail.iter_mut().find(|prior| prior.target == target))
        else {
            return false;
        };
        !std::mem::replace(&mut prior.failed, true)
    }

    pub(super) fn complete(
        &mut self,
        endpoint: EndpointKey,
        target: TransportCutoffTarget,
    ) -> bool {
        let std::collections::hash_map::Entry::Occupied(mut entry) = self.withdrawn.entry(endpoint)
        else {
            return false;
        };
        let tail = entry.get_mut();
        let Some(index) = tail.iter().position(|prior| prior.target == target) else {
            return false;
        };
        tail.swap_remove(index);
        if tail.is_empty() {
            entry.remove();
        }
        true
    }

    pub(super) fn expect_local_cutoff(
        &mut self,
        endpoint: Option<EndpointKey>,
        target: TransportCutoffTarget,
        applied: oneshot::Receiver<TransportCutoffTarget>,
        holders: Option<HolderProofs>,
    ) {
        let Some(queue) = self
            .local_cutoffs
            .get_mut(target.transport.partition().index())
        else {
            pulsebeam_runtime::fatal!("transport retirement must target a configured shard");
        };
        queue.push_back(LocalCutoff {
            endpoint,
            target,
            applied,
            holders,
        });
    }

    pub(super) fn next_local_cutoff(
        &mut self,
        mut cx: Option<&mut Context<'_>>,
    ) -> Option<(
        Option<EndpointKey>,
        TransportCutoffTarget,
        LocalCutoffResult,
    )> {
        // Lifecycle cutoffs on each writer complete in generation order.
        for queue in &mut self.local_cutoffs {
            let Some(next) = queue.front_mut() else {
                continue;
            };
            let positive = match cx.as_deref_mut() {
                Some(cx) => match Pin::new(&mut next.applied).poll(cx) {
                    Poll::Ready(result) => result.is_ok_and(|held| held == next.target),
                    Poll::Pending => continue,
                },
                None => match next.applied.try_recv() {
                    Ok(held) => held == next.target,
                    Err(oneshot::error::TryRecvError::Closed) => false,
                    Err(oneshot::error::TryRecvError::Empty) => continue,
                },
            };
            let endpoint = next.endpoint;
            let target = next.target;
            let holders = next.holders.take();
            queue.pop_front();
            let Some(holders) = holders.filter(|_| positive) else {
                return Some((endpoint, target, LocalCutoffResult::Failed));
            };
            if holders.is_drained() {
                return Some((endpoint, target, LocalCutoffResult::Drained));
            }
            // A remote holder must not stall other transport receipts on this writer.
            if let std::collections::hash_map::Entry::Vacant(entry) =
                self.draining.entry(target.connection)
            {
                entry.insert(DrainingTransport {
                    endpoint,
                    target,
                    holders,
                });
            } else {
                pulsebeam_runtime::fatal!("multiple live transport retirements for one connection");
            }
            return Some((endpoint, target, LocalCutoffResult::WaitingForHolders));
        }
        None
    }

    pub(super) fn confirm_holders(
        &mut self,
        connection: ConnectionId,
    ) -> Option<(Option<EndpointKey>, TransportCutoffTarget)> {
        let std::collections::hash_map::Entry::Occupied(entry) = self.draining.entry(connection)
        else {
            return None;
        };
        if !entry.get().holders.is_drained() {
            return None;
        }
        let drained = entry.remove();
        Some((drained.endpoint, drained.target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entity::{ConnectionId, ProjectRoomKey, RoomId, fixture_participant_id},
        route::RoutePartition,
        route::{NodeTransportAddress, TransportRoute},
    };

    #[test]
    fn an_ambiguous_retiring_tail_waits_for_an_exact_completion() {
        let mut retiring = RetiringTransports::new(2);
        let endpoint = EndpointKey {
            room: ProjectRoomKey::fixture(RoomId::new("retiring-tail").unwrap()),
            participant: fixture_participant_id(),
        };
        let shard = RoutePartition::new(0);
        let first = TransportCutoffTarget {
            connection: ConnectionId::new(),
            transport: NodeTransportAddress::new(TransportRoute::new(shard, 1), 1),
        };
        let second = TransportCutoffTarget {
            connection: ConnectionId::new(),
            transport: NodeTransportAddress::new(TransportRoute::new(shard, 2), 1),
        };
        retiring.withdraw(endpoint, first);
        assert_eq!(
            retiring
                .submission(endpoint, None)
                .unwrap()
                .unwrap()
                .predecessor,
            Some(first)
        );
        assert!(
            retiring
                .submission(endpoint, Some(second))
                .unwrap()
                .is_none()
        );
        retiring.withdraw(endpoint, second);
        assert!(retiring.submission(endpoint, None).unwrap().is_none());
        let (respond, applied) = oneshot::channel();
        retiring.expect_local_cutoff(
            Some(endpoint),
            second,
            applied,
            Some(HolderProofs::default()),
        );
        respond
            .send(TransportCutoffTarget {
                transport: NodeTransportAddress::new(second.transport.route, 2),
                ..second
            })
            .unwrap();
        assert_eq!(
            retiring.next_local_cutoff(None),
            Some((Some(endpoint), second, LocalCutoffResult::Failed))
        );
        assert!(retiring.reject(endpoint, second));
        assert!(retiring.submission(endpoint, None).is_err());
        assert!(!retiring.reject(endpoint, second));
        let (respond, applied) = oneshot::channel();
        retiring.expect_local_cutoff(
            Some(endpoint),
            second,
            applied,
            Some(HolderProofs::default()),
        );
        respond.send(second).unwrap();
        assert_eq!(
            retiring.next_local_cutoff(None),
            Some((Some(endpoint), second, LocalCutoffResult::Drained))
        );
        assert!(retiring.complete(endpoint, second));
        assert_eq!(
            retiring
                .submission(endpoint, None)
                .unwrap()
                .unwrap()
                .predecessor,
            Some(first)
        );
        assert!(!retiring.complete(endpoint, second));
        assert!(retiring.complete(endpoint, first));
        assert!(
            retiring
                .submission(endpoint, None)
                .unwrap()
                .unwrap()
                .predecessor
                .is_none()
        );
    }
}
