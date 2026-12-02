//! Replaceable projection demand on an authorized media route.

use std::{
    future::Future,
    num::NonZeroU64,
    pin::Pin,
    task::{Context, Poll},
};

use pulsebeam_core::dd::evidence::{ProjectionContext, TargetSet};
use pulsebeam_runtime::{
    sync::oneshot,
    time::{Duration, Instant},
};

pub const MAX_LEASE: Duration = Duration::from_secs(1);
const SAMPLE_INTERVAL: Duration = Duration::from_millis(150);
const SAMPLE_LIFETIME: Duration = Duration::from_millis(350);
const SEND_WINDOW: Duration = Duration::from_millis(150);
const WHOLE_TTL: Duration = Duration::from_millis(600);
const MIN_TTL: Duration = Duration::from_millis(1);
const MIN_TARGET_LIFETIME: Duration = Duration::from_millis(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Projection {
    Whole,
    Targets {
        context: ProjectionContext,
        targets: TargetSet,
    },
}

impl Projection {
    pub fn targets(context: ProjectionContext, targets: TargetSet) -> Option<Self> {
        (targets.mask() & !context.active_targets == 0)
            .then_some(Self::Targets { context, targets })
    }

    pub fn union(self, other: Self) -> Self {
        match (self, other) {
            (
                Self::Targets { context, targets },
                Self::Targets {
                    context: other_context,
                    targets: other_targets,
                },
            ) if context == other_context => Self::Targets {
                context,
                targets: targets.union(other_targets),
            },
            _ => Self::Whole,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Update {
    Lease {
        projection: Projection,
        expires: Instant,
    },
    Withdraw,
}

#[derive(Clone, Copy, Debug)]
pub struct VersionedUpdate {
    pub generation: NonZeroU64,
    pub update: Update,
}

/// State of one authorized, directed live route. Replacing the route replaces
/// this state; renewing, withdrawing or expiring its demand does not.
#[derive(Default)]
pub struct Demand {
    generation: Option<NonZeroU64>,
    current: Option<(Projection, Instant)>,
}

impl Demand {
    pub fn apply(
        &mut self,
        now: Instant,
        route_expires: Instant,
        generation: NonZeroU64,
        update: Update,
    ) -> bool {
        if now >= route_expires
            || self
                .generation
                .is_some_and(|previous| generation <= previous)
        {
            return false;
        }
        let current = match update {
            Update::Lease {
                projection,
                expires,
            } if now < expires
                && expires <= route_expires
                && expires.saturating_duration_since(now) <= MAX_LEASE =>
            {
                Some((projection, expires))
            }
            Update::Lease { .. } => return false,
            Update::Withdraw => None,
        };
        self.generation = Some(generation);
        self.current = current;
        true
    }

    pub fn live(&self, now: Instant) -> Option<Projection> {
        let (projection, expires) = self.current?;
        (now < expires).then_some(projection)
    }
}

/// One child's observation of its authorized viewers. Absence is evidence too:
/// a stale report of no viewers must not narrow or withdraw a fresh summary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Observation {
    pub projection: Option<Projection>,
    pub expires: Instant,
}

pub type Receipt = oneshot::Receiver<Observation>;

/// Relative lease and the latest local admission time for that lease. The lane
/// must honor `send_before`; the peer starts `ttl` on receipt.
#[derive(Clone, Copy, Debug)]
pub struct Advertisement {
    pub generation: NonZeroU64,
    pub projection: Option<Projection>,
    pub send_before: Instant,
    pub ttl: Duration,
}

/// Samples the children of one selected directed live route. The adapter owns
/// route identity, selection and the live binding checks, not lease refresh.
#[derive(Default)]
pub struct SummaryTx {
    next: Option<Instant>,
    generation: u64,
    last_budget: u64,
    targeting: bool,
    budgets: [Option<(NonZeroU64, Instant)>; 2],
    sample: Option<Sample>,
}

struct Sample {
    expires: Instant,
    receipts: Vec<Receipt>,
    projection: Option<Projection>,
    attempted: bool,
}

impl SummaryTx {
    pub fn poll_delivery(&mut self, cx: &mut Context<'_>) -> bool {
        let Some(sample) = self.sample.as_mut().filter(|sample| !sample.attempted) else {
            return false;
        };
        sample.collect(|receipt| Pin::new(receipt).poll(cx).map(Result::ok));
        self.delivery_ready()
    }

    pub fn delivery_ready(&self) -> bool {
        self.sample
            .as_ref()
            .is_some_and(|sample| !sample.attempted && sample.receipts.is_empty())
    }

    pub fn accepts_budget(&mut self, now: Instant, generation: NonZeroU64) -> bool {
        if generation.get() <= self.last_budget
            || self.budgets[0].is_none_or(|(_, expires)| now >= expires)
            || self.sample.as_ref().is_some_and(|sample| {
                sample.receipts.is_empty()
                    && (now >= sample.expires
                        || !matches!(sample.projection, Some(Projection::Targets { .. })))
            })
            || !self
                .budgets
                .iter()
                .flatten()
                .any(|&(sent, expires)| sent == generation && now < expires)
        {
            return false;
        }
        self.last_budget = generation.get();
        true
    }

    /// The adapter has observed a missing child in the installed cohort.
    /// Discard all outstanding observations and fail open on the live route.
    pub fn invalidate(
        &mut self,
        now: Instant,
        route_expires: Instant,
        send: impl FnOnce(Advertisement) -> bool,
    ) {
        self.sample = None;
        self.send_update(now, route_expires, Some(Projection::Whole), send);
    }

    pub fn step(
        &mut self,
        now: Instant,
        route_expires: Instant,
        sample: impl FnOnce(Instant) -> Vec<Receipt>,
        mut send: impl FnMut(Advertisement) -> bool,
    ) {
        if now >= route_expires {
            self.sample = None;
            self.budgets = [None; 2];
            return;
        }
        for (_, expires) in self.budgets.iter_mut().flatten() {
            *expires = (*expires).min(route_expires);
        }
        if let Some(pending) = &mut self.sample {
            pending.expires = pending.expires.min(route_expires);
            pending.poll();
            if pending.expires.saturating_duration_since(now) < MIN_TARGET_LIFETIME {
                pending.receipts.clear();
                pending.attempted = true;
                if !self.send_update(now, route_expires, Some(Projection::Whole), &mut send) {
                    return;
                }
                self.sample = None;
            } else {
                if !pending.receipts.is_empty() {
                    return;
                }
                let projection = pending.projection;
                let expires = if matches!(projection, Some(Projection::Targets { .. })) {
                    pending.expires
                } else {
                    route_expires
                };
                // A blocked lane is retried on the regular ownership turn.
                pending.attempted = true;
                if self.send_update(now, expires, projection, &mut send) {
                    self.sample = None;
                }
                return;
            }
        }
        if self.next.is_none_or(|next| now >= next) {
            self.next = now.checked_add(SAMPLE_INTERVAL);
            let Some(expires) = now.checked_add(SAMPLE_LIFETIME) else {
                return;
            };
            let expires = expires.min(route_expires);
            self.sample = Some(Sample {
                expires,
                receipts: sample(expires),
                projection: None,
                attempted: false,
            });
        }
    }

    fn send_update(
        &mut self,
        now: Instant,
        expires: Instant,
        projection: Option<Projection>,
        send: impl FnOnce(Advertisement) -> bool,
    ) -> bool {
        let targeting = matches!(projection, Some(Projection::Targets { .. }));
        if !targeting {
            self.budgets = [None; 2];
            if !self.targeting {
                return true;
            }
        }
        let Some(generation) = self.generation.checked_add(1).and_then(NonZeroU64::new) else {
            return false;
        };
        let remaining = expires.saturating_duration_since(now);
        // Reserve local queue time before computing the receiver-relative TTL.
        let hold = SEND_WINDOW.min(remaining.checked_div(2).unwrap_or_default());
        let Some(send_before) = now.checked_add(hold) else {
            return false;
        };
        let ttl = match projection {
            None => Duration::ZERO,
            Some(_) => {
                remaining
                    .saturating_sub(hold)
                    .min(if targeting { MAX_LEASE } else { WHOLE_TTL })
            }
        };
        if send_before <= now || (projection.is_some() && ttl < MIN_TTL) {
            return false;
        }
        if !send(Advertisement {
            generation,
            projection,
            send_before,
            ttl,
        }) {
            return false;
        }
        self.generation = generation.get();
        self.targeting = targeting;
        if targeting {
            self.budgets = [Some((generation, expires)), self.budgets[0]];
        }
        true
    }
}

impl Sample {
    fn poll(&mut self) {
        self.collect(|receipt| match receipt.try_recv() {
            Ok(result) => Poll::Ready(Some(result)),
            Err(oneshot::error::TryRecvError::Empty) => Poll::Pending,
            Err(oneshot::error::TryRecvError::Closed) => Poll::Ready(None),
        });
    }

    fn collect(&mut self, mut read: impl FnMut(&mut Receipt) -> Poll<Option<Observation>>) {
        self.receipts.retain_mut(|receipt| {
            let Poll::Ready(result) = read(receipt) else {
                return true;
            };
            let projection = match result {
                Some(observation) => {
                    self.expires = self.expires.min(observation.expires);
                    observation.projection
                }
                None => Some(Projection::Whole),
            };
            if let Some(projection) = projection {
                self.projection = Some(
                    self.projection
                        .map_or(projection, |previous| previous.union(projection)),
                );
            }
            false
        });
    }
}
