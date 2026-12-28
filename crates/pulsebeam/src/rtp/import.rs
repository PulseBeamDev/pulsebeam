use crate::fabric::{ImportMeter, Measurement, Packet};
use crate::track::VideoStats;
use pulsebeam_core::{fabric::Profile, identity::TrackKind};
use pulsebeam_endpoint::client::monitor::{StreamMonitor, StreamStats};

mod transit;

/// Price an authenticated import once, before local fanout. A declaration
/// carries no layer prices. Each physical import starts with fresh history.
pub(crate) fn meter(profile: Profile, stats: VideoStats) -> ImportMeter {
    let kind = if profile == Profile::Opaque {
        TrackKind::Data
    } else {
        TrackKind::Video
    };
    let mut monitor = StreamMonitor::new(kind, String::new(), StreamStats::new(false, 0, 0));
    let mut transit: Option<transit::Transit> = None;
    Box::new(move |packet: &Packet, measurement: Measurement| {
        let position = packet.position;
        if let Some(facts) = measurement.structure {
            monitor.apply_stream_facts(facts);
        }
        if profile == Profile::Av1
            && let Some(facts) = measurement.structure
        {
            if facts.temporal_only == Some(false)
                && facts.decode_targets.is_some_and(|count| count > 1)
            {
                transit.get_or_insert_with(Default::default);
            } else {
                transit = None;
            }
        }
        monitor.measure_fabric_targets(packet.arrival, measurement.sample);
        let ladder = monitor.measured_spatial_ladder().filter(|ladder| {
            transit.is_none()
                || ladder
                    .fps
                    .iter()
                    .enumerate()
                    .all(|(i, fps)| ladder.context.active_targets & (1 << i) == 0 || *fps > 0)
        });
        let window = transit.as_mut().map(|path| {
            path.observe(
                packet.arrival,
                position,
                packet.image.header().timestamp,
                packet.image.payload().len(),
                ladder.is_some(),
            )
        });
        #[cfg(feature = "sim")]
        if profile == Profile::Av1 && ladder.is_some() {
            crate::sim_metrics::record_routing_counter("fabric_import_av1_ladder");
        }
        let _published = stats.observe_import_ladder(ladder, window);
        #[cfg(feature = "sim")]
        if _published && matches!(window, Some(crate::track::ImportWindow::Restricted(_))) {
            crate::sim_metrics::record_routing_counter("fabric_wan_spatial_budget_published");
        }
    })
}
