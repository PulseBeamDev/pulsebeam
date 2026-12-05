use pulsebeam_runtime::time::{Duration, Instant};

use crate::route::NodeRouteAddress;
use crate::route::RoutePartition;

use super::{WanDelivery, delivery_address};

const RECEIVE_BUDGET: usize = 256;

pub(crate) struct Arrival {
    pub(crate) address: NodeRouteAddress,
    pub(crate) at: Instant,
    pub(crate) delivery: WanDelivery,
}

pub(crate) struct ReceiveAddress {
    shard: RoutePartition,
    port: pulsebeam_link::LocalPort,
}

impl ReceiveAddress {
    pub(crate) fn new(shard: RoutePartition, rx: &pulsebeam_link::LinkRx<WanDelivery>) -> Self {
        Self {
            shard,
            port: rx.local_port(),
        }
    }

    pub(crate) fn endpoint(
        &self,
        address: NodeRouteAddress,
    ) -> Option<pulsebeam_link::LocalEndpoint> {
        if address.partition() != self.shard {
            return None;
        }
        Some(self.port.endpoint(super::delivery_tag(address)))
    }
}

pub(crate) struct ReceivePort {
    shard: RoutePartition,
    rx: pulsebeam_link::LinkRx<WanDelivery>,
    clock_origin: Instant,
    batch: Vec<pulsebeam_link::Received<WanDelivery>>,
}

impl ReceivePort {
    pub(crate) fn new(
        shard: RoutePartition,
        rx: pulsebeam_link::LinkRx<WanDelivery>,
        clock_origin: Instant,
    ) -> Self {
        Self {
            shard,
            rx,
            clock_origin,
            batch: Vec::with_capacity(RECEIVE_BUDGET),
        }
    }

    pub(crate) async fn readable(&mut self) -> bool {
        self.rx.readable().await
    }

    pub(crate) fn drain(&mut self, mut receive: impl FnMut(Arrival)) -> bool {
        let count = self.rx.try_recv_batch(&mut self.batch, RECEIVE_BUDGET);
        for received in self.batch.drain(..) {
            let Some(address) =
                delivery_address(received.tag).filter(|address| address.partition() == self.shard)
            else {
                continue;
            };
            if let Some(arrival) = self.clock_origin.checked_add(Duration::from_nanos(
                received.received_at.monotonic.as_nanos(),
            )) {
                receive(Arrival {
                    address,
                    at: arrival,
                    delivery: received.packet,
                });
            }
        }
        count == RECEIVE_BUDGET
    }
}

pub(crate) fn record_wan_capture_age(
    clock: Option<&crate::clock::reference::ShardClock>,
    capture: pulsebeam_clock::deadline::Timing,
    observed_at: Instant,
    stage: &'static str,
) {
    use pulsebeam_clock::{deadline, domain::Quality};
    let age = clock.and_then(|clock| {
        let reference = clock.estimate_at(observed_at)?;
        let uncertainty_ns = reference.uncertainty_ns?;
        let now = deadline::Timing {
            instant: reference.global,
            absolute_uncertainty_ns: Some(uncertainty_ns),
            quality: Quality::Synchronized,
        };
        deadline::capture_age(capture, now).ok().flatten()
    });
    let limit = crate::link::routing::repair::MAX_REPAIR_LIFETIME;
    if let Some(age) = age
        && let Ok(latest) = u64::try_from(age.latest.as_nanos())
        && std::time::Duration::from_nanos(latest) < limit
    {
        metrics::histogram!("wan_capture_age_upper_seconds", "stage" => stage)
            .record(std::time::Duration::from_nanos(latest).as_secs_f64());
    } else {
        metrics::counter!("wan_capture_age_inconclusive", "stage" => stage).increment(1);
    }
}
