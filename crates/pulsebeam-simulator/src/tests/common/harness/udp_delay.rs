use anyhow::ensure;
use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tracing::field::{Field, Visit};
use tracing_subscriber::{Layer, layer::SubscriberExt};

type Tuple = (SocketAddr, SocketAddr);

#[derive(Default)]
pub(super) enum Flight {
    #[default]
    Idle,
    Delaying(IpAddr),
    Queued(Tuple),
    Watching {
        tuple: Tuple,
        reads: Arc<AtomicUsize>,
        dispatch: tracing::Dispatch,
    },
}

impl Flight {
    pub(super) fn arm(
        &mut self,
        sim: &turmoil::Sim<'_>,
        source: IpAddr,
        destination: SocketAddr,
        latency: Duration,
    ) -> anyhow::Result<()> {
        ensure!(matches!(self, Self::Idle), "UDP delay already armed");
        ensure!(
            in_flight(sim, source, destination).is_empty(),
            "expected a quiet UDP link before the SDK send"
        );
        sim.set_link_latency(source, destination.ip(), latency);
        *self = Self::Delaying(source);
        Ok(())
    }

    pub(super) fn seal(
        &mut self,
        sim: &turmoil::Sim<'_>,
        destination: SocketAddr,
        min_latency: Duration,
        max_latency: Duration,
    ) -> anyhow::Result<()> {
        let Self::Delaying(source) = *self else {
            anyhow::bail!("UDP delay is not armed");
        };
        let pending = in_flight(sim, source, destination);
        let [tuple] = pending.as_slice() else {
            anyhow::bail!(
                "expected one in-flight UDP datagram after the SDK send, got {pending:?}"
            );
        };
        // Turmoil chooses each delivery time when it enqueues the datagram. Resetting
        // the latency leaves this flight intact and keeps graceful signaling on time.
        sim.set_link_latency(source, destination.ip(), min_latency);
        sim.set_link_max_message_latency(source, destination.ip(), max_latency);
        *self = Self::Queued(*tuple);
        Ok(())
    }

    pub(super) fn watch(&mut self, sim: &turmoil::Sim<'_>) -> anyhow::Result<()> {
        let Self::Queued(tuple) = *self else {
            anyhow::bail!("no sealed UDP flight to observe");
        };
        ensure!(
            in_flight(sim, tuple.0.ip(), tuple.1) == [tuple],
            "original UDP flight {tuple:?} did not remain queued through retirement and reconnect"
        );
        let reads = Arc::new(AtomicUsize::new(0));
        let layer = UdpReads {
            tuple,
            reads: reads.clone(),
        }
        .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
            meta.target() == "turmoil" && meta.module_path() == Some("turmoil::net::udp")
        }));
        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(layer));
        *self = Self::Watching {
            tuple,
            reads,
            dispatch,
        };
        Ok(())
    }

    pub(super) fn confirm(&mut self, sim: &turmoil::Sim<'_>) -> anyhow::Result<()> {
        let Self::Watching { tuple, reads, .. } = self else {
            anyhow::bail!("no UDP ingress observation in progress");
        };
        let count = reads.load(Ordering::Relaxed);
        ensure!(
            count == 1 && in_flight(sim, tuple.0.ip(), tuple.1).is_empty(),
            "expected one socket receive for the original UDP flight {tuple:?}, observed {count}"
        );
        tracing::info!(?tuple, "observed delayed UDP flight read at node ingress");
        *self = Self::Idle;
        Ok(())
    }

    pub(super) fn dispatch(&self) -> Option<&tracing::Dispatch> {
        match self {
            Self::Watching { dispatch, .. } => Some(dispatch),
            _ => None,
        }
    }
}

fn in_flight(sim: &turmoil::Sim<'_>, source: IpAddr, destination: SocketAddr) -> Vec<Tuple> {
    let mut pending = Vec::new();
    sim.links(|links| {
        pending.extend(links.flatten().filter_map(|flight| {
            let tuple = flight.pair();
            (tuple.0.ip() == source
                && tuple.1 == destination
                && matches!(flight.protocol(), turmoil::Protocol::Udp(_)))
            .then_some(tuple)
        }));
    });
    pending
}

struct UdpReads {
    tuple: Tuple,
    reads: Arc<AtomicUsize>,
}

impl<S: tracing::Subscriber> Layer<S> for UdpReads {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let mut receipt = UdpReceipt::default();
        event.record(&mut receipt);
        if receipt.is_read && receipt.src.zip(receipt.dst) == Some(self.tuple) {
            self.reads.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[derive(Default)]
struct UdpReceipt {
    is_read: bool,
    src: Option<SocketAddr>,
    dst: Option<SocketAddr>,
}

impl Visit for UdpReceipt {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        // Leave the protocol field untouched: Turmoil's formatter dumps packet bytes.
        match field.name() {
            "message" => self.is_read = format!("{value:?}") == "Recv",
            "src" => self.src = format!("{value:?}").parse().ok(),
            "dst" => self.dst = format!("{value:?}").parse().ok(),
            _ => {}
        }
    }
}
