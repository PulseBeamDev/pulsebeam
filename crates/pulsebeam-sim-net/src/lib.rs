//! Virtual-time network for deterministic, single-threaded simulations.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    io,
    net::IpAddr,
    rc::Rc,
    time::Duration,
};

use tokio::{
    runtime::{Builder, RngSeed, Runtime},
    task::{JoinHandle, LocalSet},
    time::Instant,
};
pub use turmoil_net::shim::tokio::net;
use turmoil_net::{EnterGuard, HostId, KernelConfig, Net, Packet};

thread_local! {
    static CURRENT_IP: Cell<Option<IpAddr>> = const { Cell::new(None) };
    static ELAPSED: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

pub fn current_ip() -> Option<IpAddr> {
    CURRENT_IP.get()
}

pub fn elapsed() -> Duration {
    ELAPSED.get()
}

pub type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

pub struct Config {
    pub tick: Duration,
    pub seed: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            tick: Duration::from_millis(1),
            seed: 0,
        }
    }
}

impl Config {
    fn kernel(&self) -> io::Result<KernelConfig> {
        if self.tick.is_zero() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // The kernel counts egress sweeps, not task polls. One second per retry.
        let sweeps = Duration::from_secs(1)
            .as_nanos()
            .div_ceil(self.tick.as_nanos());
        let threshold = u32::try_from(sweeps).map_err(|_| io::ErrorKind::InvalidInput)?;
        Ok(KernelConfig::default().retx_threshold(threshold))
    }
}

struct Selected;

impl Selected {
    fn enter(guard: &EnterGuard, ip: IpAddr, id: HostId) -> Self {
        guard.set_current(id);
        CURRENT_IP.set(Some(ip));
        Self
    }
}

impl Drop for Selected {
    fn drop(&mut self) {
        CURRENT_IP.set(None);
    }
}

struct Host {
    id: HostId,
    local: LocalSet,
    runtime: Runtime,
    origin: Instant,
    task: Option<JoinHandle<Result>>,
}

impl Host {
    fn new(id: HostId, seed: u64) -> io::Result<Self> {
        let runtime = Builder::new_current_thread()
            .enable_time()
            .rng_seed(RngSeed::from_bytes(&seed.to_le_bytes()))
            .start_paused(true)
            .build()?;
        let (origin, local) = {
            let _entered = runtime.enter();
            (Instant::now(), LocalSet::new())
        };
        Ok(Self {
            id,
            local,
            runtime,
            origin,
            task: None,
        })
    }

    fn drive(&self, now: Duration) -> io::Result<()> {
        self.runtime.block_on(self.local.run_until(async {
            let delta = now
                .checked_sub(self.origin.elapsed())
                .ok_or_else(|| io::Error::other("host clock advanced beyond the network"))?;
            tokio::time::advance(delta).await;
            // Keep the root runnable: sleeping here allows Tokio to auto-advance
            // an idle host. Bound both local and runtime-spawned child work.
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            if self.origin.elapsed() != now {
                return Err(io::Error::other("host clock drift"));
            }
            Ok(())
        }))
    }
}

/// Hosts share a virtual epoch, but never a runnable queue.
pub struct Driver {
    guard: EnterGuard,
    hosts: BTreeMap<IpAddr, Host>,
    names: Rc<BTreeMap<String, IpAddr>>,
    tick: Duration,
    now: Duration,
    egress: Vec<Packet>,
    flights: BTreeMap<(Duration, u64), Packet>,
    sequence: u64,
}

impl Driver {
    pub fn new(
        config: Config,
        interfaces: impl IntoIterator<Item = (IpAddr, Option<String>)>,
    ) -> io::Result<Self> {
        let mut net = Net::with_config(config.kernel()?);
        let mut names = BTreeMap::new();
        let mut addresses = BTreeSet::new();
        for (ip, name) in interfaces {
            if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            if !addresses.insert(ip) {
                return Err(io::ErrorKind::AddrInUse.into());
            }
            if let Some(name) = name {
                if name.is_empty() || name.parse::<IpAddr>().is_ok() {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                if names.insert(name, ip).is_some() {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
            }
        }
        let names = Rc::new(names);
        let resolver = Rc::clone(&names);
        net.set_resolver(move |name| resolver.get(name).copied());
        let mut hosts = BTreeMap::new();
        for (index, ip) in addresses.into_iter().enumerate() {
            let seed = config.seed.wrapping_add(index as u64);
            hosts.insert(ip, Host::new(net.add_host(ip), seed)?);
        }
        Ok(Self {
            guard: net.enter(),
            hosts,
            names,
            tick: config.tick,
            now: Duration::ZERO,
            egress: Vec::new(),
            flights: BTreeMap::new(),
            sequence: 0,
        })
    }

    pub fn lookup(&self, name: &str) -> Option<IpAddr> {
        self.names.get(name).copied()
    }

    pub fn start(
        &mut self,
        ip: IpAddr,
        task: impl Future<Output = Result> + 'static,
    ) -> io::Result<()> {
        let host = self
            .hosts
            .get_mut(&ip)
            .ok_or(io::ErrorKind::AddrNotAvailable)?;
        if host.task.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let _selected = Selected::enter(&self.guard, ip, host.id);
        let _entered = host.runtime.enter();
        host.task = Some(host.local.spawn_local(task));
        Ok(())
    }

    /// Advance one quantum. Returns true once all foreground tasks have settled.
    pub fn step(&mut self) -> Result<bool> {
        self.now = self
            .now
            .checked_add(self.tick)
            .ok_or("virtual time exhausted")?;
        ELAPSED.set(self.now);
        while self
            .flights
            .first_key_value()
            .is_some_and(|((due, _), _)| *due <= self.now)
        {
            if let Some((_, packet)) = self.flights.pop_first() {
                self.guard.deliver(packet);
            }
        }
        let mut finished = true;
        for (&ip, host) in &mut self.hosts {
            let _selected = Selected::enter(&self.guard, ip, host.id);
            host.drive(self.now)?;
            if host.task.as_ref().is_some_and(JoinHandle::is_finished)
                && let Some(task) = host.task.take()
            {
                host.runtime.block_on(task)??;
            }
            finished &= host.task.is_none();
        }
        self.guard.egress_all(&mut self.egress);
        for packet in self.egress.drain(..) {
            self.sequence = self
                .sequence
                .checked_add(1)
                .ok_or("flight sequence exhausted")?;
            self.flights.insert((self.now, self.sequence), packet);
        }
        Ok(finished)
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        while let Some((ip, host)) = self.hosts.pop_first() {
            let _selected = Selected::enter(&self.guard, ip, host.id);
            drop(host);
        }
        ELAPSED.set(Duration::ZERO);
    }
}

#[cfg(test)]
mod tests;
