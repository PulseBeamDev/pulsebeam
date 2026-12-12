use anyhow::ensure;
use pulsebeam_sim_net::Driver;
use pulsebeam_udp::simulation::ReadWatch;
use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

type Tuple = (SocketAddr, SocketAddr);

#[derive(Default)]
pub(super) enum Flight {
    #[default]
    Idle,
    Delaying(IpAddr),
    Queued(Tuple),
    Watching {
        tuple: Tuple,
        reads: ReadWatch,
    },
}

impl Flight {
    pub(super) fn arm(
        &mut self,
        sim: &Driver,
        source: IpAddr,
        destination: SocketAddr,
        latency: Duration,
    ) -> anyhow::Result<()> {
        ensure!(matches!(self, Self::Idle), "UDP delay already armed");
        ensure!(
            sim.udp_flights(source, destination)?.is_empty(),
            "expected a quiet UDP link before the SDK send"
        );
        sim.latency(source, destination.ip(), latency..=latency)?;
        *self = Self::Delaying(source);
        Ok(())
    }

    pub(super) fn seal(
        &mut self,
        sim: &Driver,
        destination: SocketAddr,
        min_latency: Duration,
        max_latency: Duration,
    ) -> anyhow::Result<()> {
        let Self::Delaying(source) = *self else {
            anyhow::bail!("UDP delay is not armed");
        };
        let pending = sim.udp_flights(source, destination)?;
        let [tuple] = pending.as_slice() else {
            anyhow::bail!(
                "expected one in-flight UDP datagram after the SDK send, got {pending:?}"
            );
        };
        // The scheduled datagram retains its deadline. Restore ordinary signaling latency.
        sim.latency(source, destination.ip(), min_latency..=max_latency)?;
        *self = Self::Queued(*tuple);
        Ok(())
    }

    pub(super) fn watch(&mut self, sim: &Driver) -> anyhow::Result<()> {
        let Self::Queued(tuple) = *self else {
            anyhow::bail!("no sealed UDP flight to observe");
        };
        ensure!(
            sim.udp_flights(tuple.0.ip(), tuple.1)? == [tuple],
            "original UDP flight {tuple:?} did not remain queued through retirement and reconnect"
        );
        *self = Self::Watching {
            tuple,
            reads: ReadWatch::start(tuple.0, tuple.1)?,
        };
        Ok(())
    }

    pub(super) fn confirm(&mut self, sim: &Driver) -> anyhow::Result<()> {
        let Self::Watching { tuple, reads } = self else {
            anyhow::bail!("no UDP ingress observation in progress");
        };
        let count = reads.count();
        ensure!(
            count == 1 && sim.udp_flights(tuple.0.ip(), tuple.1)?.is_empty(),
            "expected one socket receive for the original UDP flight {tuple:?}, observed {count}"
        );
        tracing::info!(?tuple, "observed delayed UDP flight read at node ingress");
        *self = Self::Idle;
        Ok(())
    }
}
