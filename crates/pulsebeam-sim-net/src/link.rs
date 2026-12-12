use std::{
    cell::RefCell,
    collections::BTreeMap,
    io,
    net::{IpAddr, SocketAddr},
    ops::RangeInclusive,
    time::Duration,
};

use turmoil_net::{EnterGuard, Packet, Transport};

use super::Config;

type Edge = (IpAddr, IpAddr);
type Deadline = (Duration, u64);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Path {
    #[default]
    Open,
    Held,
    Partitioned,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub scheduled: u64,
    pub delivered: u64,
    pub dropped: u64,
}

struct Flight {
    packet: Packet,
    generations: (u64, u64),
}

#[derive(Default)]
struct Link {
    state: Path,
    latency: Option<RangeInclusive<Duration>>,
    held: BTreeMap<Deadline, Flight>,
    queued: usize,
}

struct Lifetime {
    generation: u64,
    live: bool,
}

pub(super) struct Links {
    hosts: BTreeMap<IpAddr, Lifetime>,
    paths: BTreeMap<Edge, Link>,
    latency: RangeInclusive<Duration>,
    rng: fastrand::Rng,
    limit: usize,
    pending: BTreeMap<Deadline, Flight>,
    sequence: u64,
    counters: Counters,
}

// Host code can change a path during a turn. Never borrow the flight queue
// across a host task poll or teardown.
thread_local! {
    static LINKS: RefCell<Option<Links>> = const { RefCell::new(None) };
}

pub(super) fn with_links<T>(f: impl FnOnce(&mut Links) -> io::Result<T>) -> io::Result<T> {
    LINKS.with_borrow_mut(|links| f(links.as_mut().ok_or(io::ErrorKind::NotConnected)?))
}

pub fn set_path(from: IpAddr, to: IpAddr, state: Path) -> io::Result<()> {
    with_links(|links| links.change((from, to), state))
}

pub fn set_pair(a: IpAddr, b: IpAddr, state: Path) -> io::Result<()> {
    set_path(a, b, state)?;
    set_path(b, a, state)
}

impl Links {
    pub(super) fn install(config: &Config, hosts: impl Iterator<Item = IpAddr>) {
        LINKS.set(Some(Self {
            hosts: hosts
                .map(|ip| {
                    (
                        ip,
                        Lifetime {
                            generation: 0,
                            live: true,
                        },
                    )
                })
                .collect(),
            paths: BTreeMap::new(),
            latency: config.latency.clone(),
            rng: fastrand::Rng::with_seed(config.seed),
            limit: config.packets_per_path,
            pending: BTreeMap::new(),
            sequence: 0,
            counters: Counters::default(),
        }));
    }

    pub(super) fn remove() {
        LINKS.set(None);
    }

    pub(super) fn counters(&self) -> Counters {
        self.counters
    }

    pub(super) fn restart(&mut self, ip: IpAddr, live: bool) -> io::Result<()> {
        let host = self
            .hosts
            .get_mut(&ip)
            .ok_or(io::ErrorKind::AddrNotAvailable)?;
        if !live {
            host.generation = host
                .generation
                .checked_add(1)
                .ok_or(io::ErrorKind::InvalidData)?;
        }
        host.live = live;
        if !live {
            self.discard(|(src, dst)| src == ip || dst == ip);
        }
        Ok(())
    }

    fn generations(&self, (src, dst): Edge) -> Option<(u64, u64)> {
        let a = self.hosts.get(&src)?;
        let b = self.hosts.get(&dst)?;
        (a.live && b.live).then_some((a.generation, b.generation))
    }

    fn path(&mut self, edge: Edge) -> io::Result<&mut Link> {
        if !self.hosts.contains_key(&edge.0) || !self.hosts.contains_key(&edge.1) {
            return Err(io::ErrorKind::AddrNotAvailable.into());
        }
        Ok(self.paths.entry(edge).or_default())
    }

    pub(super) fn latency(
        &mut self,
        edge: Edge,
        range: RangeInclusive<Duration>,
    ) -> io::Result<()> {
        if range.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.path(edge)?.latency = Some(range);
        Ok(())
    }

    fn change(&mut self, edge: Edge, state: Path) -> io::Result<()> {
        let link = self.path(edge)?;
        link.state = state;
        match state {
            Path::Open => {
                let mut held = std::mem::take(&mut link.held);
                self.pending.append(&mut held);
            }
            Path::Held => {}
            Path::Partitioned => self.discard(|key| key == edge),
        }
        Ok(())
    }

    fn discard(&mut self, matches: impl Fn(Edge) -> bool) {
        self.pending
            .retain(|_, flight| !matches((flight.packet.src, flight.packet.dst)));
        for (&edge, link) in &mut self.paths {
            if matches(edge) {
                self.counters.dropped = self.counters.dropped.saturating_add(link.queued as u64);
                link.held.clear();
                link.queued = 0;
            }
        }
    }

    pub(super) fn schedule(&mut self, now: Duration, packet: Packet) -> io::Result<()> {
        let edge = (packet.src, packet.dst);
        let Some(generations) = self.generations(edge) else {
            self.counters.dropped = self.counters.dropped.saturating_add(1);
            return Ok(());
        };
        let link = self.paths.entry(edge).or_default();
        if link.state == Path::Partitioned || link.queued >= self.limit {
            self.counters.dropped = self.counters.dropped.saturating_add(1);
            return Ok(());
        }
        let range = link.latency.as_ref().unwrap_or(&self.latency);
        let ns = self
            .rng
            .u128(range.start().as_nanos()..=range.end().as_nanos());
        let delay =
            Duration::from_nanos(u64::try_from(ns).map_err(|_| io::ErrorKind::InvalidInput)?);
        let due = now.checked_add(delay).ok_or(io::ErrorKind::InvalidInput)?;
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or(io::ErrorKind::InvalidData)?;
        link.queued = link.queued.saturating_add(1);
        self.counters.scheduled = self.counters.scheduled.saturating_add(1);
        let queue = if link.state == Path::Held {
            &mut link.held
        } else {
            &mut self.pending
        };
        queue.insert(
            (due, self.sequence),
            Flight {
                packet,
                generations,
            },
        );
        Ok(())
    }

    pub(super) fn deliver(&mut self, now: Duration, guard: &EnterGuard) -> io::Result<()> {
        while self
            .pending
            .first_key_value()
            .is_some_and(|((due, _), _)| *due <= now)
        {
            let (key, flight) = self.pending.pop_first().ok_or(io::ErrorKind::InvalidData)?;
            let edge = (flight.packet.src, flight.packet.dst);
            let live = self.generations(edge) == Some(flight.generations);
            let link = self
                .paths
                .get_mut(&edge)
                .ok_or(io::ErrorKind::InvalidData)?;
            if live && link.state == Path::Held {
                link.held.insert(key, flight);
                continue;
            }
            link.queued = link
                .queued
                .checked_sub(1)
                .ok_or(io::ErrorKind::InvalidData)?;
            if live {
                guard.deliver(flight.packet);
                self.counters.delivered = self.counters.delivered.saturating_add(1);
            } else {
                self.counters.dropped = self.counters.dropped.saturating_add(1);
            }
        }
        Ok(())
    }

    pub(super) fn udp_flights(
        &self,
        src: IpAddr,
        dst: SocketAddr,
    ) -> Vec<(SocketAddr, SocketAddr)> {
        let edge = (src, dst.ip());
        self.pending
            .values()
            .chain(
                self.paths
                    .get(&edge)
                    .into_iter()
                    .flat_map(|link| link.held.values()),
            )
            .filter_map(|flight| {
                let packet = &flight.packet;
                if (packet.src, packet.dst) == edge
                    && self.generations(edge) == Some(flight.generations)
                    && let Transport::Udp(udp) = &packet.payload
                    && udp.dst_port == dst.port()
                {
                    Some((SocketAddr::new(src, udp.src_port), dst))
                } else {
                    None
                }
            })
            .collect()
    }
}
