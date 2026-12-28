//! Node-local authority. The control runtime samples the host and publishes
//! complete values; services project them using their existing monotonic time.

use std::path::PathBuf;

use pulsebeam_clock::{
    ntp::{LeapTransition, UtcRules, UtcSecond},
    time::{ClockRate, GlobalDuration, GlobalInstant},
};
use pulsebeam_runtime::{
    sync::CancellationToken,
    time::{Duration, HostClockRead, Instant, MissedTickBehavior, interval, read_host_clocks},
};

mod projection;

pub(crate) use projection::Discipline;
use projection::{Anchor, MAX_AGE_NS, SLEW_DIVISOR};

const NS_PER_SEC: i64 = 1_000_000_000;
const NTP_UNIX_OFFSET: i64 = 2_208_988_800;
const UTC_1972: UtcSecond = UtcSecond(63_072_000);
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const MAX_BRACKET: Duration = Duration::from_millis(2);
const MAX_KERNEL_ERROR: Duration = Duration::from_millis(100);
const MAX_TABLE_BYTES: usize = 16_384;

#[derive(Debug, PartialEq, Eq)]
struct Policy {
    start: UtcSecond,
    initial_offset: i16,
    end: UtcSecond,
    expires: GlobalInstant,
    transitions: Vec<LeapTransition>,
}

impl Policy {
    fn new(
        start: UtcSecond,
        end: UtcSecond,
        initial_offset: i16,
        transitions: Vec<LeapTransition>,
    ) -> anyhow::Result<Self> {
        UtcRules::new(start, end, initial_offset, &transitions)
            .map_err(|err| anyhow::anyhow!("invalid UTC transition table: {err:?}"))?;
        let offset = transitions
            .last()
            .map_or(initial_offset, |item| item.tai_minus_utc);
        let expires = end
            .0
            .checked_add(i64::from(offset))
            .and_then(|value| value.checked_mul(NS_PER_SEC))
            .and_then(|value| GlobalInstant::from_tai_1970_nanos(value).ok())
            .ok_or_else(|| anyhow::anyhow!("UTC table expiry is not convertible"))?;
        Ok(Self {
            start,
            initial_offset,
            end,
            expires,
            transitions,
        })
    }

    fn rules(&self) -> Option<UtcRules<'_>> {
        UtcRules::new(self.start, self.end, self.initial_offset, &self.transitions).ok()
    }

    fn parse(table: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(table.len() <= MAX_TABLE_BYTES, "oversized UTC table");
        let mut end = None;
        let mut start = false;
        let mut transitions = Vec::new();
        let unix = |value: &str| -> anyhow::Result<UtcSecond> {
            Ok(UtcSecond(
                value
                    .parse::<i64>()?
                    .checked_sub(NTP_UNIX_OFFSET)
                    .ok_or_else(|| anyhow::anyhow!("UTC table label overflow"))?,
            ))
        };
        for line in table.lines().map(str::trim) {
            if let Some(expiry) = line.strip_prefix("#@") {
                anyhow::ensure!(end.is_none(), "duplicate UTC table expiry");
                end = Some(unix(expiry.trim())?);
                continue;
            }
            let Some(row) = line.split('#').next() else {
                continue;
            };
            let mut fields = row.split_whitespace();
            let Some(second) = fields.next() else {
                continue;
            };
            let utc_after = unix(second)?;
            let offset = fields
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing UTC offset"))?
                .parse::<i16>()?;
            anyhow::ensure!(fields.next().is_none(), "unexpected UTC table column");
            if !start {
                anyhow::ensure!(
                    utc_after == UTC_1972 && offset == 10,
                    "missing 1972 UTC origin"
                );
                start = true;
            } else {
                transitions.push(LeapTransition {
                    utc_after,
                    tai_minus_utc: offset,
                });
            }
        }
        anyhow::ensure!(start, "missing UTC table origin");
        Self::new(
            UTC_1972,
            end.ok_or_else(|| anyhow::anyhow!("missing UTC table expiry"))?,
            10,
            transitions,
        )
    }
}

#[derive(Clone, Copy, Debug)]
struct Sample {
    at: Instant,
    global: GlobalInstant,
    error_ns: Option<u64>,
}

impl Sample {
    fn host(read: HostClockRead, policy: &Policy, unsmeared: bool) -> Option<Self> {
        let bracket = read.after.checked_duration_since(read.before)?;
        let at = read.before.checked_add(bracket.checked_div(2)?)?;
        let global = policy.rules()?.decode_unix_nanos(read.unix_nanos).ok()?;
        let error_ns = read
            .kernel_max_error
            .filter(|error| unsmeared && bracket <= MAX_BRACKET && *error <= MAX_KERNEL_ERROR)
            .and_then(|error| {
                let tai = GlobalInstant::from_tai_1970_nanos(read.tai_nanos?).ok()?;
                let skew = tai.as_nanos().abs_diff(global.as_nanos());
                let width = u64::try_from(bracket.as_nanos()).ok()?;
                // The calls need not be simultaneous, but a discrepancy wider
                // than the whole read bracket is not evidence for this UTC policy.
                (skew <= width).then_some(())?;
                u64::try_from(error.as_nanos()).ok()?.checked_add(width)
            });
        Some(Self {
            at,
            global,
            error_ns,
        })
    }

    fn consistent_with(self, previous: Self) -> Option<bool> {
        let delta = elapsed(self.at, previous.at)?;
        let expected = previous
            .global
            .checked_add(GlobalDuration::from_nanos(delta))
            .ok()?;
        let allowance = self
            .error_ns?
            .checked_add(previous.error_ns?)?
            .checked_add(u64::try_from(delta.checked_div(SLEW_DIVISOR)?).ok()?)?;
        Some(self.global.as_nanos().abs_diff(expected.as_nanos()) <= allowance)
    }
}

fn elapsed(now: Instant, earlier: Instant) -> Option<i64> {
    i64::try_from(now.checked_duration_since(earlier)?.as_nanos()).ok()
}

#[derive(Clone)]
pub(crate) struct Snapshot {
    // Shared immutable policy. Each consumer caches the latest observed snapshot.
    #[allow(
        clippy::disallowed_types,
        reason = "immutable UTC policy, not shared packet state"
    )]
    policy: std::sync::Arc<Policy>,
    anchor: Sample,
    correction: i64,
    discipline: Discipline,
    evidence_generation: u64,
    policy_generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Estimate {
    pub(crate) global: GlobalInstant,
    pub(crate) uncertainty_ns: Option<u64>,
    pub(crate) discipline: Discipline,
    pub(crate) evidence_generation: u64,
    pub(crate) policy_generation: u64,
}

impl Snapshot {
    pub(crate) fn at(&self, now: Instant) -> Option<Estimate> {
        let projection = projection::project(
            Anchor {
                wall_ns: self.anchor.global.as_nanos(),
                expires_ns: self.policy.expires.as_nanos(),
                correction_ns: self.correction,
                error_ns: self.anchor.error_ns,
                discipline: self.discipline,
                evidence_generation: self.evidence_generation,
            },
            elapsed(now, self.anchor.at)?,
        )?;
        Some(Estimate {
            global: GlobalInstant::from_nanos(projection.wall_ns),
            uncertainty_ns: projection.uncertainty_ns,
            discipline: projection.discipline,
            evidence_generation: projection.evidence_generation,
            policy_generation: self.policy_generation,
        })
    }
}

pub(crate) type ClockFeed = pulsebeam_runtime::sync::watch::Receiver<Snapshot>;

/// A new snapshot may project slightly behind the last one. Keep the
/// monotonic floor with the endpoint, including across worker transfers.
pub(crate) struct MediaClock {
    feed: ClockFeed,
    snapshot: Snapshot,
    last: Option<(Instant, GlobalInstant)>,
}

impl MediaClock {
    #[cfg(test)]
    pub(crate) fn fixture(at: Instant, global: GlobalInstant) -> Self {
        let policy = Policy::new(
            UtcSecond(1_483_228_800),
            UtcSecond(4_102_444_800),
            37,
            Vec::new(),
        )
        .unwrap();
        let sample = Sample {
            at,
            global,
            error_ns: None,
        };
        Self::new(
            pulsebeam_runtime::sync::watch::channel(Authority::start(policy, sample).snapshot).1,
        )
    }

    pub(crate) fn new(mut feed: ClockFeed) -> Self {
        let snapshot = feed.borrow_and_update().clone();
        Self {
            feed,
            snapshot,
            last: None,
        }
    }

    pub(crate) fn refresh(&mut self) {
        if self.feed.has_changed().unwrap_or(false) {
            self.snapshot = self.feed.borrow_and_update().clone();
        }
    }

    fn correspondence(&mut self, at: Instant) -> Option<GlobalInstant> {
        // A held coordinate maintains the floor, not a fresh correlation.
        let (estimate, clamped) = self.observe(at)?;
        (!clamped).then_some(estimate.global)
    }

    pub(crate) fn video_rtp(&mut self, at: Instant) -> Option<u32> {
        let global = self.correspondence(at)?;
        Some(ClockRate::VIDEO.timestamp(global).ok()?.0)
    }

    pub(crate) fn sender_report_time(
        &mut self,
        at: Instant,
    ) -> Option<pulsebeam_rtc::SenderReportTime> {
        let global = self.correspondence(at)?;
        use pulsebeam_clock::ntp::OutgoingRtp;
        let opus = OutgoingRtp {
            rate: ClockRate::OPUS,
            modular_offset: 0,
        }
        .sender_report_pair(global, self.snapshot.policy.rules()?)
        .ok()?;
        let video = ClockRate::VIDEO.timestamp(global).ok()?;
        Some(pulsebeam_rtc::SenderReportTime {
            opus_rtp: opus.rtp.0,
            video_rtp: video.0,
            ntp_seconds: opus.ntp.timestamp.seconds,
            ntp_fraction: opus.ntp.timestamp.fraction,
        })
    }

    pub(crate) fn now(&mut self, now: Instant) -> Option<Estimate> {
        self.observe(now).map(|(estimate, _)| estimate)
    }

    fn observe(&mut self, now: Instant) -> Option<(Estimate, bool)> {
        let mut estimate = self.snapshot.at(now)?;
        let mut clamped = false;
        if let Some((previous, floor)) = self.last {
            if now < previous {
                return None;
            }
            if estimate.global < floor {
                clamped = true;
                estimate.global = floor;
                estimate.uncertainty_ns = None;
                if estimate.discipline == Discipline::Locked {
                    estimate.discipline = Discipline::Slewing;
                }
            }
        }
        self.last = Some((now, estimate.global));
        Some((estimate, clamped))
    }
}

struct Authority {
    snapshot: Snapshot,
    last_qualified: Option<Sample>,
}

impl Authority {
    fn start(policy: Policy, sample: Sample) -> Self {
        let discipline = if sample.error_ns.is_some() {
            Discipline::Locked
        } else {
            Discipline::Unqualified
        };
        Self {
            snapshot: Snapshot {
                #[allow(
                    clippy::disallowed_types,
                    reason = "one immutable UTC policy handed to services"
                )]
                policy: std::sync::Arc::new(policy),
                anchor: sample,
                correction: 0,
                discipline,
                evidence_generation: 0,
                policy_generation: 0,
            },
            last_qualified: sample.error_ns.map(|_| sample),
        }
    }

    fn refresh(&mut self, now: Instant, replacement: Option<Policy>, sample: Option<Sample>) {
        let policy_changed = replacement
            .as_ref()
            .is_some_and(|policy| policy != &*self.snapshot.policy);
        let sample = sample.filter(|sample| sample.error_ns.is_some());
        let at = sample.map_or(now, |sample| sample.at);
        let Some(prior) = self.snapshot.at(at) else {
            return;
        };
        let stable = !policy_changed
            && sample
                .zip(self.last_qualified)
                .is_some_and(|(latest, previous)| {
                    elapsed(latest.at, previous.at).is_some_and(|age| age < MAX_AGE_NS)
                        && latest.consistent_with(previous) == Some(true)
                });
        self.last_qualified = sample;
        let mut anchor = Sample {
            at,
            global: prior.global,
            error_ns: None,
        };
        let mut discipline = if prior.discipline == Discipline::Unqualified && !policy_changed {
            Discipline::Unqualified
        } else {
            Discipline::Holdover
        };
        let mut correction = 0;
        if stable && let Some(sample) = sample {
            correction = sample
                .global
                .as_nanos()
                .saturating_sub(prior.global.as_nanos());
            anchor.error_ns = sample
                .error_ns
                .and_then(|error| error.checked_add(correction.unsigned_abs()));
            discipline = if anchor.error_ns.is_some()
                && sample
                    .error_ns
                    .is_some_and(|error| correction.unsigned_abs() <= error)
            {
                Discipline::Locked
            } else {
                Discipline::Slewing
            };
        }
        let was_tracking = matches!(
            self.snapshot.discipline,
            Discipline::Locked | Discipline::Slewing
        );
        let expired = prior.discipline == Discipline::Holdover;
        if policy_changed || (was_tracking && (!stable || expired)) {
            self.snapshot.evidence_generation = self.snapshot.evidence_generation.saturating_add(1);
        }
        if policy_changed && let Some(policy) = replacement {
            #[allow(clippy::disallowed_types, reason = "immutable replacement UTC policy")]
            let policy = std::sync::Arc::new(policy);
            self.snapshot.policy = policy;
            self.snapshot.policy_generation = self.snapshot.policy_generation.saturating_add(1);
        }
        self.snapshot.anchor = anchor;
        self.snapshot.discipline = discipline;
        self.snapshot.correction = correction;
    }
}

pub(crate) enum Source {
    Host {
        path: PathBuf,
        unsmeared: bool,
    },
    #[cfg(any(test, feature = "sim"))]
    Virtual {
        unix_nanos: fn() -> i64,
    },
    #[cfg(feature = "sim")]
    VirtualReference {
        sample: fn() -> Option<i64>,
    },
}

impl Source {
    pub(crate) fn host(path: PathBuf, unsmeared: bool) -> Self {
        Self::Host { path, unsmeared }
    }

    #[cfg(any(test, feature = "sim"))]
    fn virtual_policy() -> anyhow::Result<Policy> {
        Policy::new(
            UtcSecond(1_483_228_800),
            UtcSecond(4_102_444_800),
            37,
            Vec::new(),
        )
    }

    #[cfg(any(test, feature = "sim"))]
    fn virtual_sample(policy: &Policy, unix_nanos: i64) -> Option<Sample> {
        Some(Sample {
            at: Instant::now(),
            global: policy.rules()?.decode_unix_nanos(unix_nanos).ok()?,
            error_ns: Some(0),
        })
    }

    async fn load_policy(&self) -> anyhow::Result<Policy> {
        match self {
            Self::Host { path, .. } => {
                use std::io::Read;
                let path = path.clone();
                pulsebeam_runtime::task::spawn_blocking(move || {
                    use anyhow::Context;
                    let mut table = String::new();
                    std::fs::File::open(&path)
                        .with_context(|| format!("opening UTC policy {}", path.display()))?
                        .take(u64::try_from(MAX_TABLE_BYTES.saturating_add(1))?)
                        .read_to_string(&mut table)?;
                    Policy::parse(&table)
                })
                .await?
            }
            #[cfg(any(test, feature = "sim"))]
            Self::Virtual { .. } => Self::virtual_policy(),
            #[cfg(feature = "sim")]
            Self::VirtualReference { .. } => Self::virtual_policy(),
        }
    }

    fn sample(&self, policy: &Policy) -> Option<Sample> {
        match self {
            Self::Host { unsmeared, .. } => Sample::host(read_host_clocks()?, policy, *unsmeared),
            #[cfg(any(test, feature = "sim"))]
            Self::Virtual { unix_nanos } => Self::virtual_sample(policy, unix_nanos()),
            #[cfg(feature = "sim")]
            Self::VirtualReference { sample } => Self::virtual_sample(policy, sample()?),
        }
    }
}

pub(crate) struct ClockService {
    source: Source,
    authority: Authority,
}

impl ClockService {
    pub(crate) async fn start(source: Source) -> anyhow::Result<Self> {
        let policy = source.load_policy().await?;
        let sample = source
            .sample(&policy)
            .ok_or_else(|| anyhow::anyhow!("host UTC is outside convertible policy coverage"))?;
        Ok(Self {
            source,
            authority: Authority::start(policy, sample),
        })
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        self.authority.snapshot.clone()
    }

    pub(crate) async fn run(
        mut self,
        updates: pulsebeam_runtime::sync::watch::Sender<Snapshot>,
        shutdown: CancellationToken,
    ) {
        let mut timer = interval(SAMPLE_INTERVAL);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut next_policy = Instant::now();
        loop {
            pulsebeam_runtime::select! {
                _ = shutdown.cancelled() => break,
                now = timer.tick() => {
                    let update = if now >= next_policy {
                        next_policy = now.checked_add(Duration::from_secs(60)).unwrap_or(now);
                        self.source.load_policy().await.ok().and_then(|policy| {
                            if policy == *self.authority.snapshot.policy {
                                return None;
                            }
                            let sample = self.source.sample(&policy)?;
                            Some((policy, sample))
                        })
                    } else {
                        None
                    };
                    let (replacement, sample) = match update {
                        Some((policy, sample)) => (Some(policy), Some(sample)),
                        None => (None, self.source.sample(&self.authority.snapshot.policy)),
                    };
                    self.authority.refresh(Instant::now(), replacement, sample);
                    updates.send_replace(self.snapshot());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
