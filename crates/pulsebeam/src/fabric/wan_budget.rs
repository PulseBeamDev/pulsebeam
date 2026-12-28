use pulsebeam_core::fabric::measurement::{MAX_LADDER_TARGETS, MeasuredTargetLadder};
pub(crate) fn apply(ladder: MeasuredTargetLadder, bps: u32) -> MeasuredTargetLadder {
    let admitted = restrict(ladder, bps);
    #[cfg(feature = "sim")]
    if let Some(cost) = (0..MAX_LADDER_TARGETS)
        .filter(|&index| {
            let bit = 1 << index;
            ladder.context.active_targets & bit != 0 && admitted.context.active_targets & bit == 0
        })
        .filter_map(|index| ladder.target(index).map(|(_, _, rate)| rate))
        .max()
        .filter(|&cost| cost > bps)
    {
        use crate::sim_metrics::{record_routing_counter, record_routing_work};
        record_routing_counter("fabric_wan_spatial_over_budget_ladder");
        record_routing_work("fabric_wan_spatial_excluded_target_bps_sum", cost as usize);
        record_routing_work("fabric_wan_spatial_applied_share_bps_sum", bps as usize);
    }
    admitted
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
