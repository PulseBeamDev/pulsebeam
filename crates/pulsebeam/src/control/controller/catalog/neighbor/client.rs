//! Bounded viewer-side read windows. The association owns request IDs, never
//! the tenant's credential. Callers recheck the current watch and declaration
//! before sending, receiving, or using a window.

use super::super::{
    CurrentFuture, ParticipantId, REGIONAL_WATCHES, WatchKey, owner,
    responders::{DeclarationId, ReadScope, ReadStep, RoomRead},
    wire,
};
use pulsebeam_fabric::query::{Cancellation, Requests};
use pulsebeam_runtime::time::Instant;
use std::{collections::BTreeMap, num::NonZeroU64, time::Duration};

const REQUEST_TTL: Duration = Duration::from_secs(1);
const WINDOW_TTL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::control::controller) struct Demand {
    pub(in crate::control::controller) watch: CurrentFuture,
    pub(in crate::control::controller) round: NonZeroU64,
    pub(in crate::control::controller) after: Option<ParticipantId>,
    pub(in crate::control::controller) revision: Option<owner::Revision>,
}

impl Demand {
    fn key(self) -> WatchKey {
        (self.watch.scope.viewer, self.watch.watch_id)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::control::controller) struct Order {
    pub(in crate::control::controller) demand: Demand,
    pub(in crate::control::controller) declaration: DeclarationId,
}

impl Order {
    fn same_read(self, other: Self) -> bool {
        self.declaration == other.declaration
            && self.demand.watch == other.demand.watch
            && self.demand.round == other.demand.round
    }
}

struct ReadPosition {
    after: Option<ParticipantId>,
    floor: Option<ParticipantId>,
    revision: Option<owner::Revision>,
}

pub(in crate::control::controller) struct Window {
    order: Order,
    after: Option<ParticipantId>,
    expires: Instant,
    result: owner::NeighborWindow,
}

impl Window {
    fn matches(&self, order: Order) -> bool {
        self.order.same_read(order)
            && order
                .demand
                .revision
                .is_none_or(|revision| revision == self.revision())
    }

    fn floor(&self) -> Option<&str> {
        self.after.as_ref().map(ParticipantId::as_str)
    }

    fn refill_after(&self, order: Order) -> Option<ParticipantId> {
        let after = order.demand.after;
        if let owner::NeighborWindow::ScanMore {
            scanned_through, ..
        } = &self.result
            && after.as_ref().map(ParticipantId::as_str) >= self.floor()
            && after.as_ref().map(ParticipantId::as_str) < Some(scanned_through.as_str())
        {
            return ParticipantId::new(scanned_through).ok();
        }
        after
    }

    pub(in crate::control::controller) fn fresh_until(&self) -> Instant {
        self.expires
    }
}

impl RoomRead for Window {
    fn scope(&self) -> ReadScope {
        self.order.demand.watch.scope
    }

    fn revision(&self) -> owner::Revision {
        match self.result {
            owner::NeighborWindow::Row { revision, .. }
            | owner::NeighborWindow::ScanMore { revision, .. }
            | owner::NeighborWindow::Exhausted { revision } => revision,
        }
    }

    fn next(&self, after: Option<&str>) -> Result<ReadStep, wire::FailureCode> {
        if after < self.floor() {
            return Ok(ReadStep::Refill);
        }
        match &self.result {
            owner::NeighborWindow::Exhausted { .. } => Ok(ReadStep::Exhausted),
            owner::NeighborWindow::Row { candidate, .. }
                if after < Some(candidate.canonical.as_str()) =>
            {
                Ok(ReadStep::Row(candidate.clone()))
            }
            _ => Ok(ReadStep::Refill),
        }
    }
}

#[derive(Default)]
pub(in crate::control::controller) struct Reads {
    windows: BTreeMap<WatchKey, Window>,
    requests: Requests<WatchKey, Order, ReadPosition>,
}

impl Reads {
    pub(in crate::control::controller) fn window(
        &self,
        order: Order,
        now: Instant,
    ) -> Option<&Window> {
        Self::active_window(&self.windows, order, now)
    }

    fn active_window(
        windows: &BTreeMap<WatchKey, Window>,
        order: Order,
        now: Instant,
    ) -> Option<&Window> {
        windows
            .get(&order.demand.key())
            .filter(|window| now < window.expires && window.matches(order))
    }

    pub(in crate::control::controller) fn prune(
        &mut self,
        desired: &[Order],
        now: Instant,
        mut invalidate: impl FnMut(CurrentFuture),
    ) {
        self.windows.retain(|_, window| {
            if now < window.expires && desired.iter().any(|order| window.matches(*order)) {
                return true;
            }
            invalidate(window.order.demand.watch);
            false
        });
        if let Some(Cancellation::Expired(order)) =
            self.requests.cancel(now, |order| desired.contains(&order))
        {
            self.windows.remove(&order.demand.key());
            invalidate(order.demand.watch);
        }
    }

    pub(in crate::control::controller) fn send(
        &mut self,
        desired: &[Order],
        now: Instant,
        mut send: impl FnMut(NonZeroU64, Order, Option<ParticipantId>, Option<owner::Revision>) -> bool,
    ) {
        let windows = &self.windows;
        let candidates = desired.iter().copied().filter_map(|order| {
            let needs_read = Self::active_window(windows, order, now).is_none_or(|window| {
                matches!(
                    window.next(order.demand.after.as_ref().map(ParticipantId::as_str)),
                    Ok(ReadStep::Refill)
                )
            });
            needs_read.then_some((order.demand.key(), order))
        });
        self.requests
            .dispatch(now, REQUEST_TTL, candidates, |id, order| {
                let window = Self::active_window(windows, order, now);
                let after = window.map_or(order.demand.after, |view| view.refill_after(order));
                let floor = if after != order.demand.after {
                    // The prior scan proved there were no visible rows in this skipped range.
                    window.and_then(|window| window.after)
                } else {
                    after
                };
                let revision = window.map(RoomRead::revision).or(order.demand.revision);
                send(id, order, after, revision).then_some(ReadPosition {
                    after,
                    floor,
                    revision,
                })
            });
    }

    pub(in crate::control::controller) fn receive(
        &mut self,
        id: NonZeroU64,
        result: Result<owner::NeighborWindow, wire::FailureCode>,
        now: Instant,
        desired: &[Order],
    ) -> Option<(CurrentFuture, Result<(), wire::FailureCode>)> {
        let (
            order,
            ReadPosition {
                after,
                floor,
                revision,
            },
        ) = self
            .requests
            .resolve(id, now, |order| desired.contains(&order))?;
        let watch = order.demand.watch;
        let key = order.demand.key();
        let result = match result {
            Ok(result) => result,
            Err(code) => {
                self.windows.remove(&key);
                return Some((watch, Err(code)));
            }
        };
        let lower_bound = after.as_ref().map(ParticipantId::as_str);
        let valid = match &result {
            owner::NeighborWindow::Row { candidate, .. } => candidate
                .entry
                .as_ref()
                .and_then(|row| row.participant.as_ref())
                .is_some_and(|row| {
                    row.room_id == watch.scope.room.room.as_str()
                        && Some(row.participant_id.as_str()) > lower_bound
                }),
            owner::NeighborWindow::ScanMore {
                scanned_through, ..
            } => Some(scanned_through.as_str()) > lower_bound,
            owner::NeighborWindow::Exhausted { .. } => true,
        };
        let window = Window {
            order,
            after: floor,
            expires: now.checked_add(WINDOW_TTL)?,
            result,
        };
        if !valid || revision.is_some_and(|rev| rev != window.revision()) {
            self.windows.remove(&key);
            return Some((watch, Err(wire::FailureCode::ResourceGone)));
        }
        if self.windows.len() >= REGIONAL_WATCHES && !self.windows.contains_key(&key) {
            return Some((watch, Err(wire::FailureCode::CapacityExceeded)));
        }
        self.windows.insert(key, window);
        Some((watch, Ok(())))
    }
}

#[cfg(test)]
mod tests;
