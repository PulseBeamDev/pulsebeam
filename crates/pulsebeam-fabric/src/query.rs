//! Association-local request correlation and exact responder coverage.

use std::{collections::BTreeMap, num::NonZeroU64};

use pulsebeam_runtime::time::{Duration, Instant};

struct Flight<S, V> {
    id: NonZeroU64,
    scope: S,
    context: V,
    deadline: Instant,
}

/// One in-flight request on a bounded lane. IDs are never reused, including
/// after cancellation. Routing, authorization, and typed reply validation stay
/// with the caller.
pub struct Requests<K, S, V> {
    flight: Option<Flight<S, V>>,
    serial: u64,
    last: Option<K>,
}

impl<K, S, V> Default for Requests<K, S, V> {
    fn default() -> Self {
        Self {
            flight: None,
            serial: 0,
            last: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cancellation<S> {
    Expired(S),
    Withdrawn(S),
}

impl<K: Ord, S: Copy, V> Requests<K, S, V> {
    /// Dispatch one candidate in round-robin order by key. A refused send
    /// does not occupy the lane or advance the cursor.
    pub fn dispatch(
        &mut self,
        now: Instant,
        ttl: Duration,
        candidates: impl IntoIterator<Item = (K, S)>,
        send: impl FnOnce(NonZeroU64, S) -> Option<V>,
    ) -> Option<NonZeroU64> {
        if self.flight.is_some() {
            return None;
        }
        let id = NonZeroU64::new(self.serial.checked_add(1)?)?;
        let deadline = now.checked_add(ttl)?;
        if now >= deadline {
            return None;
        }
        let (key, scope) = candidates.into_iter().min_by(|(left, _), (right, _)| {
            let rank = |key| self.last.as_ref().is_some_and(|last| key <= last);
            (rank(left), left).cmp(&(rank(right), right))
        })?;
        let context = send(id, scope)?;
        self.serial = id.get();
        self.last = Some(key);
        self.flight = Some(Flight {
            id,
            scope,
            context,
            deadline,
        });
        Some(id)
    }

    pub fn cancel(
        &mut self,
        now: Instant,
        still_authorized: impl FnOnce(S) -> bool,
    ) -> Option<Cancellation<S>> {
        let flight = self.flight.as_ref()?;
        let outcome = if now >= flight.deadline {
            Cancellation::Expired(flight.scope)
        } else if !still_authorized(flight.scope) {
            Cancellation::Withdrawn(flight.scope)
        } else {
            return None;
        };
        self.flight = None;
        Some(outcome)
    }

    /// Wrong request IDs do not affect a live slot. A matching reply consumes
    /// the slot even if it arrives after expiration or scope withdrawal.
    pub fn resolve(
        &mut self,
        id: NonZeroU64,
        now: Instant,
        still_authorized: impl FnOnce(S) -> bool,
    ) -> Option<(S, V)> {
        if self.flight.as_ref()?.id != id {
            return None;
        }
        let flight = self.flight.take()?;
        (now < flight.deadline && still_authorized(flight.scope))
            .then_some((flight.scope, flight.context))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CoverageError {
    Conflict,
    Capacity,
}

/// A missing responder remains a gap. Only one fresh result from the expected
/// incarnation can cover each key in a cut.
pub struct Coverage<K, E, V> {
    entries: BTreeMap<K, (E, Option<V>)>,
    fresh_until: Option<Instant>,
}

impl<K: Ord, E: Eq, V> Coverage<K, E, V> {
    pub fn new(
        limit: usize,
        expected: impl IntoIterator<Item = (K, E)>,
    ) -> Result<Self, CoverageError> {
        let mut entries = BTreeMap::new();
        for (key, epoch) in expected {
            if let Some((prior, _)) = entries.get(&key) {
                if prior != &epoch {
                    return Err(CoverageError::Conflict);
                }
            } else {
                if entries.len() >= limit {
                    return Err(CoverageError::Capacity);
                }
                entries.insert(key, (epoch, None));
            }
        }
        Ok(Self {
            entries,
            fresh_until: None,
        })
    }

    pub fn expects(&self, key: &K, epoch: &E) -> bool {
        self.entries
            .get(key)
            .is_some_and(|(current, _)| current == epoch)
    }

    pub fn observe(
        &mut self,
        key: &K,
        epoch: &E,
        now: Instant,
        deadline: Instant,
        value: V,
    ) -> Result<bool, CoverageError> {
        let Some((current, slot)) = self.entries.get_mut(key) else {
            return Ok(false);
        };
        if current != epoch || now >= deadline {
            return Ok(false);
        }
        if slot.is_some() {
            return Err(CoverageError::Conflict);
        }
        *slot = Some(value);
        self.fresh_until = Some(
            self.fresh_until
                .map_or(deadline, |prior| prior.min(deadline)),
        );
        Ok(true)
    }

    pub fn fresh_until(&self) -> Option<Instant> {
        self.fresh_until
    }

    pub fn into_entries(self) -> impl Iterator<Item = ((K, E), Option<V>)> {
        self.entries
            .into_iter()
            .map(|(key, (epoch, value))| ((key, epoch), value))
    }
}

/// Per-drain work budget for typed queryable handlers. The adapter checks
/// scope before producing a reply; rejected requests still consume work.
pub struct DispatchBudget {
    remaining: usize,
}

impl DispatchBudget {
    pub const fn new(limit: usize) -> Self {
        Self { remaining: limit }
    }

    pub fn dispatch<T>(&mut self, serve: impl FnOnce() -> Option<T>) -> Option<T> {
        self.remaining = self.remaining.checked_sub(1)?;
        serve()
    }
}
