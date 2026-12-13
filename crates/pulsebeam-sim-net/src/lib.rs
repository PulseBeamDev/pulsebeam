//! Virtual-time network for deterministic, single-threaded simulations.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    io,
    net::{IpAddr, SocketAddr},
    ops::RangeInclusive,
    pin::Pin,
    rc::Rc,
    time::Duration,
};

use tokio::{
    runtime::{Builder, RngSeed, Runtime, UnhandledPanic},
    task::{JoinHandle, LocalSet},
    time::Instant,
};
pub use turmoil_net::shim::tokio::net;
use turmoil_net::{EnterGuard, HostId, KernelConfig, Net, Packet};

mod link;
pub use link::{Counters, Path, set_pair, set_path};
use link::{Links, with_links};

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
    pub latency: RangeInclusive<Duration>,
    pub stop: Duration,
    pub packets_per_path: usize,
    pub tcp_window: Option<std::num::NonZeroUsize>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            tick: Duration::from_millis(1),
            seed: 0,
            latency: Duration::ZERO..=Duration::ZERO,
            stop: Duration::from_secs(10),
            packets_per_path: 4096,
            tcp_window: None,
        }
    }
}

impl Config {
    pub fn hosts(self, addresses: impl IntoIterator<Item = IpAddr>) -> io::Result<Driver> {
        Driver::new(self, addresses.into_iter().map(|ip| (ip, None)))
    }

    fn kernel(&self) -> io::Result<KernelConfig> {
        if self.tick.is_zero() || self.latency.is_empty() || self.packets_per_path == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // The kernel counts egress sweeps, not task polls. One second per retry.
        let sweeps = Duration::from_secs(1)
            .as_nanos()
            .div_ceil(self.tick.as_nanos());
        let threshold = u32::try_from(sweeps).map_err(|_| io::ErrorKind::InvalidInput)?;
        // Controlled RTC sockets choose their own ports from 49152..=65535
        // before binding in the kernel. Give auto-binds a disjoint equal range.
        let mut kernel = KernelConfig::default()
            .ephemeral_ports(32768..=49151)
            .retx_threshold(threshold);
        if let Some(window) = self.tcp_window {
            kernel = kernel.send_buf_cap(window.get()).recv_buf_cap(window.get());
        }
        Ok(kernel)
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

type Boot = Box<dyn Fn() -> Pin<Box<dyn Future<Output = Result>>>>;

struct Slot {
    id: HostId,
    seed: u64,
    boot: Option<Boot>,
    instance: Option<Host>,
}

impl Slot {
    fn launch<F: Future<Output = Result> + 'static>(
        &mut self,
        task: impl FnOnce() -> F,
    ) -> io::Result<()> {
        let host = self.instance.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        if host.task.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let _entered = host.runtime.enter();
        host.task = Some(host.local.spawn_local(task()));
        Ok(())
    }
}

struct Host {
    started: Duration,
    local: LocalSet,
    runtime: Runtime,
    origin: Instant,
    task: Option<JoinHandle<Result>>,
}

impl Host {
    fn new(seed: u64, started: Duration) -> io::Result<Self> {
        let runtime = Builder::new_current_thread()
            .enable_time()
            .unhandled_panic(UnhandledPanic::ShutdownRuntime)
            .rng_seed(RngSeed::from_bytes(&seed.to_le_bytes()))
            .start_paused(true)
            .build()?;
        let (origin, local) = {
            let _entered = runtime.enter();
            let mut local = LocalSet::new();
            local.unhandled_panic(UnhandledPanic::ShutdownRuntime);
            (Instant::now(), local)
        };
        Ok(Self {
            started,
            local,
            runtime,
            origin,
            task: None,
        })
    }

    fn drive(&self, now: Duration) -> io::Result<()> {
        let now = now
            .checked_sub(self.started)
            .ok_or(io::ErrorKind::InvalidInput)?;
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
    guard: Option<EnterGuard>,
    hosts: BTreeMap<IpAddr, Slot>,
    names: Rc<BTreeMap<String, IpAddr>>,
    tick: Duration,
    now: Duration,
    egress: Vec<Packet>,
    stop: Duration,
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
            hosts.insert(
                ip,
                Slot {
                    id: net.add_host(ip),
                    seed,
                    boot: None,
                    instance: Some(Host::new(seed, Duration::ZERO)?),
                },
            );
        }
        let guard = net.enter();
        Links::install(&config, hosts.keys().copied());
        Ok(Self {
            guard: Some(guard),
            hosts,
            names,
            tick: config.tick,
            now: Duration::ZERO,
            egress: Vec::new(),
            stop: config.stop,
        })
    }

    pub fn lookup(&self, name: &str) -> Option<IpAddr> {
        self.names.get(name).copied()
    }

    fn selected(&mut self, ip: IpAddr) -> io::Result<(Selected, &mut Slot)> {
        let slot = self
            .hosts
            .get_mut(&ip)
            .ok_or(io::ErrorKind::AddrNotAvailable)?;
        let selected = Selected::enter(
            self.guard.as_ref().ok_or(io::ErrorKind::NotConnected)?,
            ip,
            slot.id,
        );
        Ok((selected, slot))
    }

    pub fn start(
        &mut self,
        ip: IpAddr,
        task: impl Future<Output = Result> + 'static,
    ) -> io::Result<()> {
        let (_selected, slot) = self.selected(ip)?;
        if slot.boot.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        slot.launch(|| task)
    }

    pub fn serve<F: Future<Output = Result> + 'static>(
        &mut self,
        ip: IpAddr,
        boot: impl Fn() -> F + 'static,
    ) -> io::Result<()> {
        let (_selected, slot) = self.selected(ip)?;
        slot.launch(&boot)?;
        slot.boot = Some(Box::new(move || Box::pin(boot())));
        Ok(())
    }

    pub fn crash(&mut self, ip: IpAddr) -> io::Result<()> {
        let slot = self
            .hosts
            .get_mut(&ip)
            .ok_or(io::ErrorKind::AddrNotAvailable)?;
        let guard = self.guard.take().ok_or(io::ErrorKind::NotConnected)?;
        {
            let _selected = Selected::enter(&guard, ip, slot.id);
            drop(slot.instance.take());
        }
        let mut net = guard.exit();
        net.reset_host(slot.id);
        let fenced = with_links(|links| links.restart(ip, false));
        self.guard = Some(net.enter());
        fenced
    }

    pub fn bounce(&mut self, ip: IpAddr) -> io::Result<()> {
        if self
            .hosts
            .get(&ip)
            .is_some_and(|slot| slot.instance.is_some())
        {
            self.crash(ip)?;
        }
        let now = self.now;
        let (_selected, slot) = self.selected(ip)?;
        let mut host = Host::new(slot.seed, now)?;
        if let Some(boot) = &slot.boot {
            let _entered = host.runtime.enter();
            host.task = Some(host.local.spawn_local(boot()));
        }
        slot.instance = Some(host);
        with_links(|links| links.restart(ip, true))
    }

    pub fn latency(
        &self,
        from: IpAddr,
        to: IpAddr,
        range: RangeInclusive<Duration>,
    ) -> io::Result<()> {
        with_links(|links| links.latency((from, to), range))
    }

    pub fn counters(&self) -> io::Result<Counters> {
        with_links(|links| Ok(links.counters()))
    }

    pub fn udp_flights(
        &self,
        src: IpAddr,
        dst: SocketAddr,
    ) -> io::Result<Vec<(SocketAddr, SocketAddr)>> {
        with_links(|links| Ok(links.udp_flights(src, dst)))
    }

    pub fn run(&mut self) -> Result {
        while !self.step()? {}
        Ok(())
    }

    /// Advance one quantum. Returns true once all foreground tasks have settled.
    pub fn step(&mut self) -> Result<bool> {
        self.now = self
            .now
            .checked_add(self.tick)
            .ok_or("virtual time exhausted")?;
        if self.now > self.stop {
            return Err(
                io::Error::new(io::ErrorKind::TimedOut, "simulation stop time reached").into(),
            );
        }
        ELAPSED.set(self.now);
        let guard = self.guard.as_ref().ok_or("network unavailable")?;
        with_links(|links| links.deliver(self.now, guard))?;
        let mut finished = true;
        for (&ip, slot) in &mut self.hosts {
            let Some(host) = &mut slot.instance else {
                continue;
            };
            let _selected = Selected::enter(guard, ip, slot.id);
            host.drive(self.now)?;
            if host.task.as_ref().is_some_and(JoinHandle::is_finished)
                && let Some(task) = host.task.take()
            {
                host.runtime.block_on(task)??;
            }
            finished &= slot.boot.is_some() || host.task.is_none();
        }
        guard.egress_all(&mut self.egress);
        with_links(|links| {
            for packet in self.egress.drain(..) {
                links.schedule(self.now, packet)?;
            }
            Ok(())
        })?;
        Ok(finished)
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(guard) = &self.guard {
            while let Some((ip, slot)) = self.hosts.pop_first() {
                let _selected = Selected::enter(guard, ip, slot.id);
                drop(slot);
            }
        }
        Links::remove();
        ELAPSED.set(Duration::ZERO);
    }
}

#[cfg(test)]
mod tests;
