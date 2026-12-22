use pulsebeam_link::BindingCutoff;
use pulsebeam_runtime::time::Instant;

use crate::rtp::monitor::{FABRIC_SAMPLE_WINDOW, MAX_LADDER_TARGETS, MeasuredTargetLadder};

#[derive(Clone, Debug)]
pub(super) struct Lease {
    pub(super) cutoff: BindingCutoff,
    fresh_until: Instant,
    bps: u32,
    rising: Option<(Instant, u32)>,
}

impl Lease {
    pub(super) fn new(cutoff: BindingCutoff, bps: u32, expires: Instant) -> Self {
        Self {
            cutoff,
            fresh_until: expires,
            bps,
            rising: None,
        }
    }

    pub(super) fn applies(&self) -> bool {
        // A missing reply is not evidence that the hop can carry an upgrade.
        // Preserve the previous restriction until new feedback or a route fence.
        self.cutoff.is_live()
    }

    pub(super) fn refreshed(&self, bps: u32, expires: Instant, now: Instant) -> Self {
        let mut next = self.clone();
        next.fresh_until = expires;
        if bps <= self.bps {
            next.bps = bps;
            next.rising = None;
        } else {
            let (since, floor) = self
                .rising
                .filter(|_| now < self.fresh_until)
                .map_or((now, bps), |(since, floor)| (since, floor.min(bps)));
            // A downshift can empty the queue before the measured target
            // costs catch up. Require headroom for one complete cost window.
            if now.saturating_duration_since(since) >= FABRIC_SAMPLE_WINDOW {
                next.bps = floor;
                next.rising = None;
            } else {
                next.rising = Some((since, floor));
            }
        }
        next
    }

    pub(super) fn reprice(
        mut self,
        previous: MeasuredTargetLadder,
        next: MeasuredTargetLadder,
    ) -> Self {
        // A cost increase can force a downshift even without a lower share.
        // Headroom measured before that downshift cannot justify undoing it.
        if self.rising.is_some()
            && (previous.context != next.context
                || restrict(previous, self.bps).context.active_targets
                    & !restrict(next, self.bps).context.active_targets
                    != 0)
        {
            self.rising = None;
        }
        self
    }

    pub(super) fn restrict(&self, ladder: MeasuredTargetLadder) -> MeasuredTargetLadder {
        let admitted = restrict(ladder, self.bps);
        #[cfg(feature = "sim")]
        if let Some(cost) = (0..MAX_LADDER_TARGETS)
            .filter(|&index| {
                let bit = 1 << index;
                ladder.context.active_targets & bit != 0
                    && admitted.context.active_targets & bit == 0
            })
            .filter_map(|index| ladder.target(index).map(|(_, _, rate)| rate))
            .max()
            .filter(|&cost| cost > self.bps)
        {
            use crate::sim_metrics::{record_routing_counter, record_routing_work};
            record_routing_counter("fabric_wan_spatial_over_budget_ladder");
            record_routing_work("fabric_wan_spatial_excluded_target_bps_sum", cost as usize);
            record_routing_work(
                "fabric_wan_spatial_applied_share_bps_sum",
                self.bps as usize,
            );
        }
        admitted
    }
}

fn restrict(mut ladder: MeasuredTargetLadder, bps: u32) -> MeasuredTargetLadder {
    let active = |index: usize| ladder.context.active_targets & (1 << index) != 0;
    let measured = || {
        (0..MAX_LADDER_TARGETS)
            .filter(|&index| active(index))
            .filter_map(|index| Some((index, ladder.target(index)?)))
    };
    let base = measured()
        .min_by_key(|&(_, geometry)| geometry)
        .map(|(index, _)| index);
    ladder.context.active_targets = measured()
        .filter(|&(index, (_, _, rate))| base == Some(index) || rate <= bps)
        .map(|(index, _)| index)
        .fold(0, |mask, index| mask | (1 << index));
    ladder
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fabric::DecodeTargetRateContext;

    #[test]
    fn budget_filters_measured_cost_but_retains_base_by_geometry() {
        let ladder = MeasuredTargetLadder {
            context: DecodeTargetRateContext {
                structure_origin: 2,
                active_targets: 0b111,
            },
            through: 4,
            heights: [720, 180, 360],
            payload_bps: [800_000, 250_000, 460_000],
            fps: [30; 3],
        };
        assert_eq!(restrict(ladder, 200_000).context.active_targets, 0b010);
        assert_eq!(restrict(ladder, 500_000).context.active_targets, 0b110);
        assert_eq!(restrict(ladder, 820_000), ladder);
    }
}
