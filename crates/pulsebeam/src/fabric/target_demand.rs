use std::num::NonZeroU64;

use pulsebeam_core::dd::evidence::{DecodeTarget, ProjectionContext, TargetSet};
use pulsebeam_runtime::time::{Duration, Instant};

pub(crate) const LEASE_MS: u16 = 600;
pub(crate) const MAX_LEASE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Projection {
    Whole,
    Targets { targets: TargetSet },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Viewer {
    pub parent: Option<pulsebeam_link::BindingId>,
    pub projection: Projection,
}

impl Viewer {
    pub(crate) const WHOLE: Self = Self {
        parent: None,
        projection: Projection::Whole,
    };

    pub(crate) fn for_input(self, parent: pulsebeam_link::BindingId) -> Projection {
        if self.parent == Some(parent) {
            self.projection
        } else {
            Projection::Whole
        }
    }
}

impl Projection {
    pub(crate) fn viewer(
        context: ProjectionContext,
        desired: DecodeTarget,
        incumbent: Option<DecodeTarget>,
        allowed: Option<u32>,
    ) -> Self {
        let mut targets = TargetSet::single(desired);
        if let Some(previous) = incumbent {
            let active = TargetSet::single(previous);
            // Keep the incumbent until entry unless the hop can fund only the replacement.
            if !allowed.is_some_and(|mask| mask & active.mask() == 0 && mask & targets.mask() != 0)
            {
                targets = targets.union(active);
            }
        }
        Self::targets(context, targets).unwrap_or(Self::Whole)
    }

    pub(crate) fn targets(context: ProjectionContext, targets: TargetSet) -> Option<Self> {
        (targets.mask() & !context.active_targets == 0).then(|| Self::from_targets(targets))
    }

    pub(crate) fn from_targets(targets: TargetSet) -> Self {
        if targets.mask() == u32::MAX {
            Self::Whole
        } else {
            Self::Targets { targets }
        }
    }

    pub(crate) fn mask(self) -> u32 {
        match self {
            Self::Whole => u32::MAX,
            Self::Targets { targets } => targets.mask(),
        }
    }

    pub(crate) fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::Targets { targets: a }, Self::Targets { targets: b }) => {
                Self::from_targets(a.union(b))
            }
            _ => Self::Whole,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Update {
    Lease {
        projection: Projection,
        expires: Instant,
    },
    Withdraw,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct VersionedUpdate {
    pub generation: NonZeroU64,
    pub update: Update,
}

/// State of one authorized, directed live route. Replacing the route replaces
/// this state; renewing, withdrawing or expiring its demand does not.
#[derive(Clone, Copy, Default)]
pub(crate) struct Demand {
    generation: Option<NonZeroU64>,
    current: Option<(Projection, Instant)>,
}

impl Demand {
    pub(crate) fn apply(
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

    pub(crate) fn upstream(&self, now: Instant) -> Option<Projection> {
        // Only an explicit withdrawal removes a branch from the union. Without
        // a current lease we cannot prove that dropping a layer is safe.
        if self.generation.is_some() && self.current.is_none() {
            return None;
        }
        Some(self.live(now).unwrap_or(Projection::Whole))
    }

    pub(crate) fn live(&self, now: Instant) -> Option<Projection> {
        let (projection, expires) = self.current?;
        (now < expires).then_some(projection)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_demand_retains_only_a_usable_incumbent() {
        let context = ProjectionContext {
            attachment: 100,
            active_targets: 3,
        };
        let base = DecodeTarget::new(0).unwrap();
        let high = DecodeTarget::new(1).unwrap();
        let demand =
            |next, previous, allowed| match Projection::viewer(context, next, previous, allowed) {
                Projection::Targets { targets, .. } => targets.mask(),
                Projection::Whole => panic!("expected targeted demand"),
            };
        assert_eq!(demand(base, None, None), 0b01);
        assert_eq!(demand(base, Some(high), None), 0b11);
        assert_eq!(demand(base, Some(high), Some(0b01)), 0b01);
        assert_eq!(demand(base, Some(high), Some(0b00)), 0b11);
        assert_eq!(demand(high, None, Some(0b01)), 0b10);
    }

    #[test]
    fn unions_masks_independently_of_viewer_attachment_history() {
        let context = ProjectionContext {
            attachment: 1,
            active_targets: 0b111,
        };
        let make = |context, mask| Projection::targets(context, TargetSet::new(mask).unwrap());
        let base = make(context, 0b100).unwrap();
        let other = make(context, 0b001).unwrap();
        assert_eq!(base.union(other), make(context, 0b101).unwrap());
        assert_eq!(base.union(Projection::Whole), Projection::Whole);
        let replacement = ProjectionContext {
            attachment: 9,
            ..context
        };
        assert_eq!(
            base.union(make(replacement, 0b001).unwrap()),
            make(context, 0b101).unwrap()
        );
        assert_eq!(make(context, 0b1000), None);
    }

    #[test]
    fn refresh_extends_only_the_current_generation_and_replay_cannot_change_it() {
        let mut demand = Demand::default();
        let now = Instant::now();
        let refresh = now + MAX_LEASE / 2;
        let route_expires = now + MAX_LEASE * 2;
        let context = ProjectionContext {
            attachment: 100,
            active_targets: 0b11,
        };
        let base = Projection::targets(context, TargetSet::new(0b01).unwrap()).unwrap();
        let lease = |projection, expires| Update::Lease {
            projection,
            expires,
        };
        let first = NonZeroU64::MIN;
        let next = NonZeroU64::new(2).unwrap();

        assert!(demand.apply(now, route_expires, first, lease(base, now + MAX_LEASE)));
        assert!(demand.apply(
            refresh,
            route_expires,
            next,
            lease(base, refresh + MAX_LEASE)
        ));
        assert_eq!(demand.live(now + MAX_LEASE), Some(base));
        assert!(!demand.apply(
            refresh,
            route_expires,
            first,
            lease(Projection::Whole, refresh + MAX_LEASE)
        ));
        assert!(!demand.apply(refresh, route_expires, next, Update::Withdraw));
        assert_eq!(demand.live(refresh), Some(base));
        assert_eq!(demand.live(refresh + MAX_LEASE), None);
        assert_eq!(
            demand.upstream(refresh + MAX_LEASE),
            Some(Projection::Whole)
        );
    }

    #[test]
    fn expiration_and_withdrawal_do_not_reopen_an_old_generation() {
        let mut demand = Demand::default();
        let now = Instant::now();
        let lease_expires = now + MAX_LEASE;
        let route_expires = now + MAX_LEASE * 3;
        let generation = |n| NonZeroU64::new(n).unwrap();
        let lease = |expires| Update::Lease {
            projection: Projection::Whole,
            expires,
        };

        assert!(!demand.apply(now, route_expires, generation(10), lease(route_expires)));
        assert!(demand.apply(now, route_expires, generation(1), lease(lease_expires)));
        assert_eq!(demand.live(now), Some(Projection::Whole));
        assert_eq!(demand.live(lease_expires), None);
        let renewed = lease(lease_expires + MAX_LEASE);
        assert!(!demand.apply(lease_expires, route_expires, generation(1), renewed));
        assert!(demand.apply(lease_expires, route_expires, generation(2), renewed));
        assert!(demand.apply(
            lease_expires,
            route_expires,
            generation(3),
            Update::Withdraw
        ));
        assert!(!demand.apply(lease_expires, route_expires, generation(2), renewed));
        assert_eq!(demand.live(lease_expires), None);
        assert_eq!(demand.upstream(lease_expires), None);
        assert!(!demand.apply(
            route_expires,
            route_expires,
            generation(4),
            Update::Withdraw
        ));
    }
}
