//! Replaceable projection demand on an authorized media route.

use std::num::NonZeroU64;

use pulsebeam_core::dd::evidence::{ProjectionContext, TargetSet};
use pulsebeam_runtime::time::{Duration, Instant};

pub const MAX_LEASE: Duration = Duration::from_secs(1);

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
