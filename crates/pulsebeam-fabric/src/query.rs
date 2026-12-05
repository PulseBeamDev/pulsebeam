//! Bounded catalog dispatch and exact responder coverage on authenticated routes.

use std::{collections::BTreeMap, num::NonZeroU64};

use pulsebeam_core::identity::NodeId;
use pulsebeam_runtime::time::{Duration, Instant};

use crate::{declarations::MAX_INTERESTS, regional::topology::MAX_CATALOG_MEMBERS};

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
    /// Prepare and reserve one candidate in round-robin order by key.
    /// The callback prepares context only; submission follows reservation.
    pub fn dispatch(
        &mut self,
        now: Instant,
        ttl: Duration,
        candidates: impl IntoIterator<Item = (K, S)>,
        prepare: impl FnOnce(NonZeroU64, S) -> Option<V>,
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
        let context = prepare(id, scope)?;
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

    fn submit(&mut self, send: impl FnOnce(&Flight<S, V>) -> bool) {
        if self.flight.as_ref().is_some_and(|flight| !send(flight)) {
            // Even a refused submission must never lend its ID to another read.
            self.flight = None;
        }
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

    pub const fn catalog() -> Self {
        Self::new(1)
    }

    pub fn dispatch<T>(&mut self, serve: impl FnOnce() -> Option<T>) -> Option<T> {
        self.remaining = self.remaining.checked_sub(1)?;
        serve()
    }
}

pub const CATALOG_WATCH_LIMIT: usize = 2 * MAX_INTERESTS;
const REQUEST_TTL: Duration = Duration::from_secs(1);
pub const CATALOG_WINDOW_TTL: Duration = Duration::from_secs(5);

/// An owner boot, not a transit hop.
pub type CatalogPeer = (NodeId, NonZeroU64);

/// The exact declaration capability on a live association. Routed queries
/// instead bind to the destination boot in regional forwarding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CatalogDeclaration {
    pub stream: NonZeroU64,
    pub interest: NonZeroU64,
    pub changed_at: NonZeroU64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CatalogDemand<W, P, R> {
    pub watch: W,
    pub round: NonZeroU64,
    pub after: Option<P>,
    pub revision: Option<R>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CatalogOrder<W, P, R> {
    pub demand: CatalogDemand<W, P, R>,
    pub declaration: CatalogDeclaration,
}

impl<W: Eq, P, R> CatalogOrder<W, P, R> {
    fn same_read(&self, other: &Self) -> bool {
        self.declaration == other.declaration
            && self.demand.watch == other.demand.watch
            && self.demand.round == other.demand.round
    }
}

/// Edge supplies typed read semantics. Fabric stores the correlation, expiry,
/// and window slots without interpreting rows or treating a failure as empty.
pub trait CatalogBody: Sized {
    type Watch: Copy + Eq;
    type Key: Ord;
    type Cursor: Copy + Eq;
    type Revision: Copy + Eq;
    type Reply;
    type Error;

    fn key(watch: Self::Watch) -> Self::Key;
    fn revision(&self) -> Self::Revision;
    /// `None` means the current window can answer at `after`; `Some` supplies
    /// the next read position, possibly skipping a range already scanned.
    fn refill(
        &self,
        floor: Option<Self::Cursor>,
        after: Option<Self::Cursor>,
    ) -> Option<Option<Self::Cursor>>;
    fn validate(
        watch: Self::Watch,
        after: Option<Self::Cursor>,
        revision: Option<Self::Revision>,
        reply: Self::Reply,
    ) -> Result<Self, Self::Error>;
}

type Order<B> = CatalogOrder<
    <B as CatalogBody>::Watch,
    <B as CatalogBody>::Cursor,
    <B as CatalogBody>::Revision,
>;

struct Position<P, R> {
    after: Option<P>,
    floor: Option<P>,
    revision: Option<R>,
}

pub struct CatalogWindow<B: CatalogBody> {
    order: Order<B>,
    floor: Option<B::Cursor>,
    expires: Instant,
    body: B,
}

impl<B: CatalogBody> CatalogWindow<B> {
    fn matches(&self, order: Order<B>) -> bool {
        self.order.same_read(&order)
            && order
                .demand
                .revision
                .is_none_or(|revision| revision == self.body.revision())
    }

    pub fn watch(&self) -> B::Watch {
        self.order.demand.watch
    }

    pub fn body(&self) -> &B {
        &self.body
    }

    pub fn floor(&self) -> Option<B::Cursor> {
        self.floor
    }

    pub fn fresh_until(&self) -> Instant {
        self.expires
    }
}

type CatalogFlights<B> = Requests<
    <B as CatalogBody>::Key,
    Order<B>,
    Position<<B as CatalogBody>::Cursor, <B as CatalogBody>::Revision>,
>;

/// One lane per authenticated direct association or routed destination boot.
/// Replacing that namespace drops its windows and pending read together.
pub struct CatalogReads<B: CatalogBody> {
    windows: BTreeMap<B::Key, CatalogWindow<B>>,
    requests: CatalogFlights<B>,
}

impl<B: CatalogBody> Default for CatalogReads<B> {
    fn default() -> Self {
        Self {
            windows: BTreeMap::new(),
            requests: Requests::default(),
        }
    }
}

type CatalogCompletion<B> = (
    <B as CatalogBody>::Watch,
    Result<(), <B as CatalogBody>::Error>,
);

impl<B: CatalogBody> CatalogReads<B> {
    pub fn window(&self, order: Order<B>, now: Instant) -> Option<&CatalogWindow<B>> {
        Self::active_window(&self.windows, order, now)
    }

    fn active_window(
        windows: &BTreeMap<B::Key, CatalogWindow<B>>,
        order: Order<B>,
        now: Instant,
    ) -> Option<&CatalogWindow<B>> {
        windows
            .get(&B::key(order.demand.watch))
            .filter(|window| now < window.expires && window.matches(order))
    }

    pub fn prune(
        &mut self,
        desired: &[Order<B>],
        now: Instant,
        mut invalidate: impl FnMut(B::Watch),
    ) {
        self.windows.retain(|_, window| {
            if now < window.expires && desired.iter().any(|order| window.matches(*order)) {
                return true;
            }
            invalidate(window.watch());
            false
        });
        if let Some(Cancellation::Expired(order)) =
            self.requests.cancel(now, |order| desired.contains(&order))
        {
            self.windows.remove(&B::key(order.demand.watch));
            invalidate(order.demand.watch);
        }
    }

    pub fn send(
        &mut self,
        desired: &[Order<B>],
        now: Instant,
        send: impl FnOnce(NonZeroU64, Order<B>, Option<B::Cursor>, Option<B::Revision>) -> bool,
    ) {
        let windows = &self.windows;
        let position = |order: Order<B>| {
            let after = order.demand.after;
            let window = Self::active_window(windows, order, now);
            let next = match window {
                Some(window) => window.body.refill(window.floor, after)?,
                None => after,
            };
            Some(Position {
                after: next,
                floor: if next != after {
                    window.and_then(CatalogWindow::floor)
                } else {
                    after
                },
                revision: window
                    .map(|window| window.body.revision())
                    .or(order.demand.revision),
            })
        };
        let candidates = desired.iter().copied().filter_map(|order| {
            let key = B::key(order.demand.watch);
            // There is one pending read per lane, so it holds this slot until
            // a reply or cancellation. A full lane cannot solicit another row.
            if windows.len() >= CATALOG_WATCH_LIMIT && !windows.contains_key(&key) {
                return None;
            }
            position(order).map(|_| (key, order))
        });
        if self
            .requests
            .dispatch(now, REQUEST_TTL, candidates, |_, order| position(order))
            .is_some()
        {
            self.requests.submit(|flight| {
                send(
                    flight.id,
                    flight.scope,
                    flight.context.after,
                    flight.context.revision,
                )
            });
        }
    }

    pub fn receive(
        &mut self,
        id: NonZeroU64,
        reply: B::Reply,
        now: Instant,
        desired: &[Order<B>],
    ) -> Option<CatalogCompletion<B>> {
        // Leave timeout settlement to prune so a late reply cannot swallow the
        // invalidation of a prior window that needed a refill.
        if self
            .requests
            .flight
            .as_ref()
            .is_some_and(|flight| now >= flight.deadline)
        {
            return None;
        }
        let (order, position) = self
            .requests
            .resolve(id, now, |order| desired.contains(&order))?;
        let watch = order.demand.watch;
        let key = B::key(watch);
        let expires = now.checked_add(CATALOG_WINDOW_TTL)?;
        match B::validate(watch, position.after, position.revision, reply) {
            Ok(body) => {
                self.windows.insert(
                    key,
                    CatalogWindow {
                        order,
                        floor: position.floor,
                        expires,
                        body,
                    },
                );
                Some((watch, Ok(())))
            }
            Err(error) => {
                self.windows.remove(&key);
                Some((watch, Err(error)))
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CatalogRevision<R> {
    Catalog {
        declaration: CatalogDeclaration,
        catalog: R,
    },
    Empty {
        stream: NonZeroU64,
        interest: NonZeroU64,
        changed_at: NonZeroU64,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CatalogCut<R> {
    pub local: R,
    pub peers: Box<[(CatalogPeer, Option<CatalogRevision<R>>)]>,
}

impl<R> CatalogCut<R> {
    pub fn partial(&self) -> bool {
        self.peers.iter().any(|(_, revision)| revision.is_none())
    }

    pub fn declarations_match(
        &self,
        expected: &[CatalogPeer],
        mut live: impl FnMut(CatalogPeer) -> Option<(CatalogDeclaration, bool)>,
    ) -> bool {
        expected.len() == self.peers.len()
            && self.peers.iter().all(|&(peer, ref old)| {
                if !expected.contains(&peer) {
                    return false;
                }
                match (old, live(peer)) {
                    (Some(CatalogRevision::Catalog { declaration, .. }), Some((live, true))) => {
                        *declaration == live
                    }
                    (
                        Some(CatalogRevision::Empty {
                            stream,
                            interest,
                            changed_at,
                        }),
                        Some((live, false)),
                    ) => {
                        (*stream, *interest, *changed_at)
                            == (live.stream, live.interest, live.changed_at)
                    }
                    _ => false,
                }
            })
    }
}

struct CatalogObservation<R, V> {
    revision: CatalogRevision<R>,
    view: Option<V>,
    deadline: Instant,
}

pub enum CatalogAnswer<R, V> {
    Head { revision: R, view: V },
    DeclaredEmpty,
}

/// A configured owner is covered only by an exact scoped observation from
/// its current boot. A synchronized empty declaration carries no row view.
pub struct CatalogCoverage<S, R, V> {
    scope: S,
    coverage: Coverage<NodeId, NonZeroU64, CatalogObservation<R, V>>,
}

pub struct CatalogSnapshot<R, V> {
    pub cut: CatalogCut<R>,
    pub views: Vec<V>,
    pub fresh_until: Option<Instant>,
}

impl<S: Eq, R, V> CatalogCoverage<S, R, V> {
    pub fn new(
        scope: S,
        expected: impl IntoIterator<Item = CatalogPeer>,
    ) -> Result<Self, CoverageError> {
        Ok(Self {
            scope,
            coverage: Coverage::new(MAX_CATALOG_MEMBERS, expected)?,
        })
    }

    pub fn expects(&self, peer: CatalogPeer, scope: S) -> bool {
        self.scope == scope && self.coverage.expects(&peer.0, &peer.1)
    }

    pub fn observe(
        &mut self,
        peer: CatalogPeer,
        scope: S,
        now: Instant,
        deadline: Instant,
        declaration: CatalogDeclaration,
        answer: CatalogAnswer<R, V>,
    ) -> Result<(), CoverageError> {
        if !self.expects(peer, scope) {
            return Ok(());
        }
        let (revision, view) = match answer {
            CatalogAnswer::Head {
                revision: catalog,
                view,
            } => (
                CatalogRevision::Catalog {
                    declaration,
                    catalog,
                },
                Some(view),
            ),
            CatalogAnswer::DeclaredEmpty => (
                CatalogRevision::Empty {
                    stream: declaration.stream,
                    interest: declaration.interest,
                    changed_at: declaration.changed_at,
                },
                None,
            ),
        };
        self.coverage.observe(
            &peer.0,
            &peer.1,
            now,
            deadline,
            CatalogObservation {
                revision,
                view,
                deadline,
            },
        )?;
        Ok(())
    }

    pub fn finish(self, local: R) -> CatalogSnapshot<R, V> {
        let complete = self
            .coverage
            .entries
            .values()
            .all(|(_, observation)| observation.is_some());
        let mut fresh_until: Option<Instant> = None;
        let mut views = Vec::new();
        let peers = self
            .coverage
            .into_entries()
            .map(|(peer, observation)| {
                // Without every head, a remote suffix could advance the merge
                // beyond a predecessor that has not arrived yet.
                let revision = observation
                    .filter(|observation| complete || observation.view.is_none())
                    .map(|observation| {
                        fresh_until = Some(fresh_until.map_or(observation.deadline, |prior| {
                            prior.min(observation.deadline)
                        }));
                        views.extend(observation.view);
                        observation.revision
                    });
                (peer, revision)
            })
            .collect();
        CatalogSnapshot {
            cut: CatalogCut { local, peers },
            views,
            fresh_until,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP: CatalogDeclaration = CatalogDeclaration {
        stream: NonZeroU64::MIN,
        interest: NonZeroU64::MIN,
        changed_at: NonZeroU64::MIN,
    };

    struct Body;

    impl CatalogBody for Body {
        type Watch = (usize, u8);
        type Key = usize;
        type Cursor = u8;
        type Revision = u8;
        type Reply = Result<(), ()>;
        type Error = ();

        fn key((key, _): Self::Watch) -> usize {
            key
        }
        fn revision(&self) -> u8 {
            1
        }
        fn refill(&self, _: Option<u8>, after: Option<u8>) -> Option<Option<u8>> {
            after.map(Some)
        }
        fn validate(
            _: Self::Watch,
            _: Option<u8>,
            _: Option<u8>,
            reply: Self::Reply,
        ) -> Result<Self, ()> {
            reply.map(|()| Self)
        }
    }

    fn order(key: usize) -> Order<Body> {
        CatalogOrder {
            demand: CatalogDemand {
                watch: (key, 1),
                round: NonZeroU64::MIN,
                after: None,
                revision: None,
            },
            declaration: CAP,
        }
    }

    fn send(
        reads: &mut CatalogReads<Body>,
        orders: &[Order<Body>],
        now: Instant,
        admit: bool,
    ) -> NonZeroU64 {
        let mut sent = None;
        reads.send(orders, now, |id, _, _, _| {
            sent = Some(id);
            admit
        });
        sent.unwrap()
    }

    #[test]
    fn refusal_timeout_and_withdrawal_do_not_lend_ids_or_cover_a_read() {
        let now = Instant::now();
        let mut reads = CatalogReads::default();
        let old = order(0);
        let refused = send(&mut reads, &[old], now, false);
        assert!(reads.receive(refused, Ok(()), now, &[old]).is_none());
        let accepted = send(&mut reads, &[old], now, true);
        assert!(accepted > refused);
        assert!(reads.receive(refused, Ok(()), now, &[old]).is_none());
        assert_eq!(
            reads.receive(accepted, Ok(()), now, &[old]),
            Some((old.demand.watch, Ok(())))
        );
        assert!(reads.receive(accepted, Ok(()), now, &[old]).is_none());

        let mut refill = old;
        refill.demand.after = Some(1);
        let expired = send(&mut reads, &[refill], now, true);
        let later = now.checked_add(REQUEST_TTL).unwrap();
        assert!(reads.receive(expired, Ok(()), later, &[refill]).is_none());
        let mut invalidated = Vec::new();
        reads.prune(&[refill], later, |watch| invalidated.push(watch));
        assert_eq!(invalidated, [old.demand.watch]);
        assert!(reads.window(refill, later).is_none());

        let withdrawn = send(&mut reads, &[refill], later, true);
        let mut current = refill;
        current.demand.watch.1 = 2;
        current.declaration.interest = NonZeroU64::MAX;
        invalidated.clear();
        reads.prune(&[current], later, |watch| invalidated.push(watch));
        assert!(invalidated.is_empty());
        let live = send(&mut reads, &[current], later, true);
        assert!(
            reads
                .receive(withdrawn, Ok(()), later, &[current])
                .is_none()
        );
        assert_eq!(
            reads.receive(live, Ok(()), later, &[current]),
            Some((current.demand.watch, Ok(())))
        );
    }

    #[test]
    fn catalog_reserves_a_bounded_window_before_submitting() {
        let now = Instant::now();
        let mut reads = CatalogReads::default();
        let desired: Vec<_> = (0..=CATALOG_WATCH_LIMIT).map(order).collect();
        let (overflow, admitted) = desired.split_last().unwrap();
        for &order in admitted {
            let id = send(&mut reads, &desired, now, true);
            assert_eq!(
                reads.receive(id, Ok(()), now, &desired),
                Some((order.demand.watch, Ok(())))
            );
        }
        let mut submitted = false;
        reads.send(&desired, now, |_, _, _, _| {
            submitted = true;
            false
        });
        assert!(!submitted);
        assert!(reads.window(*overflow, now).is_none());
        let (withdrawn, current) = desired.split_first().unwrap();
        reads.prune(current, now, |watch| {
            assert_eq!(watch, withdrawn.demand.watch);
        });
        let id = send(&mut reads, current, now, true);
        assert_eq!(
            reads.receive(id, Ok(()), now, current),
            Some((overflow.demand.watch, Ok(())))
        );
    }

    #[test]
    fn missing_owner_withholds_remote_heads_but_preserves_explicit_empty() {
        let now = Instant::now();
        let deadline = now.checked_add(REQUEST_TTL).unwrap();
        let [head, empty, missing] = std::array::from_fn(|_| (NodeId::new(), NonZeroU64::MIN));
        let mut coverage = CatalogCoverage::new(1, [head, empty, missing]).unwrap();
        coverage
            .observe(
                head,
                1,
                now,
                deadline,
                CAP,
                CatalogAnswer::Head {
                    revision: 7,
                    view: "row",
                },
            )
            .unwrap();
        coverage
            .observe(empty, 1, now, deadline, CAP, CatalogAnswer::DeclaredEmpty)
            .unwrap();
        coverage
            .observe(
                (missing.0, NonZeroU64::MAX),
                1,
                now,
                deadline,
                CAP,
                CatalogAnswer::DeclaredEmpty,
            )
            .unwrap();
        coverage
            .observe(missing, 2, now, deadline, CAP, CatalogAnswer::DeclaredEmpty)
            .unwrap();
        assert_eq!(
            coverage.observe(empty, 1, now, deadline, CAP, CatalogAnswer::DeclaredEmpty),
            Err(CoverageError::Conflict)
        );
        let partial = coverage.finish(3);
        assert!(partial.cut.partial());
        assert!(partial.views.is_empty());
        assert_eq!(partial.fresh_until, Some(deadline));
        for (peer, observation) in partial.cut.peers.into_vec() {
            if peer == empty {
                assert!(matches!(observation, Some(CatalogRevision::Empty { .. })));
            } else {
                assert!(observation.is_none());
            }
        }
    }
}
