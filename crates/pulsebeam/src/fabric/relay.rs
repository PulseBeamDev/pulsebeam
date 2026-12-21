use pulsebeam_core::fabric::canonical::Priority;
use pulsebeam_runtime::time::Instant;

use super::{Dd, LinkBranch, LinkProjection, Packet, Projection};

impl LinkBranch {
    pub(super) fn transit(&self) -> bool {
        matches!(self.projection, LinkProjection::Selected)
    }

    pub(super) fn send(&self, now: Instant, packet: &Packet, dd: Option<&Dd>) {
        let request = match &self.projection {
            // This is an additional source-only protection arm, never a transit decision.
            LinkProjection::Base => {
                let Some(dd) = dd else { return };
                let descriptor = &dd.qualified.descriptor;
                if packet.parent().is_some()
                    || descriptor.spatial_id() != 0
                    || descriptor.temporal_id() != 0
                    || dd.proof.is_contradicted()
                {
                    return;
                }
                Some(Projection::Whole)
            }
            LinkProjection::Selected => self.tx.request(now),
        };
        let Some(request) = request else { return };
        let Ok(dependencies) = packet.image.dependencies() else {
            metrics::counter!("fabric_wan_unqualified_descriptor").increment(1);
            return;
        };
        let Some(decision) = dependencies.select(request.mask()) else {
            return;
        };
        if decision.invalid_selection {
            metrics::counter!("fabric_wan_invalid_selection").increment(1);
            tracing::debug!(
                mask = request.mask(),
                targets = dependencies.count(),
                "out-of-range peer selection"
            );
        }
        if decision.priority == Priority::Prune {
            #[cfg(feature = "sim")]
            if packet.parent().is_some() {
                crate::sim_metrics::record_routing_counter("fabric_wan_relay_pruned_packets");
            }
            return;
        }
        let _sent = self.tx.send_live(now, packet);
        #[cfg(feature = "sim")]
        if _sent {
            if let Some(parent) = packet.parent() {
                crate::sim_metrics::wan_repair::admitted(packet, parent.ingress.association, 1);
            } else if matches!(self.projection, LinkProjection::Base)
                && packet.image.header().marker
            {
                crate::sim_metrics::wan_repair::select_protected_base(
                    packet.position,
                    packet.position,
                    packet.image.header().timestamp,
                );
            }
        }
    }
}
