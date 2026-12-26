use pulsebeam_core::dd::evidence::{DecodeTarget, ProjectionContext, TargetSet};
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Projection {
    Whole,
    Targets { targets: TargetSet },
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
}
