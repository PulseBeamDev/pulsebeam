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

// Replay consumes one word per jitter sample. The high 52 bits form the
// fraction of a value in [1, 2), independent of the RNG's float sampler.
fn jitter_sample(rng: &mut fastrand::Rng) -> f64 {
    f64::from_bits(1.0_f64.to_bits() | (rng.u64(..) >> 12)) - 1.0
}

#[test]
fn seeded_jitter_stream() {
    let mut rng = fastrand::Rng::with_seed(5033);
    assert_eq!(
        jitter_sample(&mut rng).to_bits(),
        0.00010499030173538593_f64.to_bits()
    );
    assert_eq!(
        jitter_sample(&mut rng).to_bits(),
        0.4724312482026609_f64.to_bits()
    );
}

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
    tcp_tail: Duration,
}

struct Lifetime {
    generation: u64,
    live: bool,
}

pub(super) struct Links {
    hosts: BTreeMap<IpAddr, Lifetime>,
    paths: BTreeMap<Edge, Link>,
    latency: RangeInclusive<Duration>,
    tick: Duration,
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
            tick: config.tick,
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
                link.tcp_tail = Duration::ZERO;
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
        // Independent path jitter with a bounded exponential tail (rate 5).
        let span = range.end().saturating_sub(*range.start());
        let delay = if span.is_zero() {
            *range.start()
        } else {
            let fraction = (-(-jitter_sample(&mut self.rng)).ln_1p() / 5.0).min(1.0);
            // Sample jitter in scheduler quanta. Sub-tick noise must not
            // randomly permute a burst delivered in the same network turn.
            let jitter = span.mul_f64(fraction).min(span);
            let residual = jitter
                .as_nanos()
                .checked_rem(self.tick.as_nanos())
                .ok_or(io::ErrorKind::InvalidInput)?;
            let residual = Duration::from_nanos(
                u64::try_from(residual).map_err(|_| io::ErrorKind::InvalidInput)?,
            );
            range
                .start()
                .saturating_add(jitter.saturating_sub(residual))
        };
        let mut due = now.checked_add(delay).ok_or(io::ErrorKind::InvalidInput)?;
        // Model a FIFO stream path. The kernel discards out-of-order segments,
        // so independent jitter inside one TCP burst would synthesize loss.
        if matches!(packet.payload, Transport::Tcp(_)) {
            due = due.max(link.tcp_tail);
            link.tcp_tail = due;
        }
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
