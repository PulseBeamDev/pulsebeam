//! Caller-owned source domains and track projections. Binding and packet-lifetime
//! validation are external; NTP layout, a shared transport or a matching name
//! never establish domain membership.

use crate::{
    Error,
    time::{
        Binding, ClockRate, GlobalInstant, MonotonicTime, NS_PER_SECOND, RtpBinding, RtpTimestamp,
        SourceTime, narrow,
    },
};

mod affine;
use affine::{DriftInterval, Line, PPM, Point};
mod timeline;
use timeline::Timeline;

const MAX_TRACKS: u32 = 64;
const MAX_WINDOW_NS: u64 = 3_600_000_000_000;

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub track_capacity: u32,
    pub nominal_delay_ns: u64,
    pub max_past_ns: u64,
    pub max_future_ns: u64,
    pub observation_max_age_ns: u64,
    /// Physical frequency bound between RTP ticks and the source clock.
    pub max_drift_ppm: u32,
    /// Guaranteed look-back in nominal RTP time.
    pub reorder_ns: u64,
    pub history_capacity: usize,
    /// Maximum correction rate relative to the estimated affine slope.
    pub slew_ppm: u32,
    /// Phase limit for corrections to the RTP/source fit.
    pub max_phase_error_ns: u64,
}

impl Config {
    fn validate(self) -> Result<(), Error> {
        if !(1..=MAX_TRACKS).contains(&self.track_capacity)
            || !(1..=MAX_WINDOW_NS).contains(&self.max_past_ns)
            || !(1..=self.max_past_ns).contains(&self.max_future_ns)
            || !(1..=self.max_past_ns).contains(&self.observation_max_age_ns)
            || self.nominal_delay_ns >= self.max_past_ns
            || !(1..=200_000).contains(&self.max_drift_ppm)
            || !(1..=self.max_past_ns).contains(&self.reorder_ns)
            || !(2..=32).contains(&self.history_capacity)
            || !(1..=100_000).contains(&self.slew_ppm)
            || !(1..=self.max_past_ns).contains(&self.max_phase_error_ns)
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

/// Initial estimate for a local monotonic origin, not a claim of UTC authority.
#[derive(Clone, Copy, Debug)]
pub struct LocalOrigin {
    pub at: MonotonicTime,
    pub global: GlobalInstant,
}

/// An extended tick with a caller-validated packet incarnation and lifetime.
/// Use the rate-qualified unwrap helper when starting from a residue.
#[derive(Clone, Copy, Debug)]
pub struct RtpSample {
    pub binding: RtpBinding,
    pub tick: i128,
}

#[derive(Clone, Copy, Debug)]
pub struct SenderReport {
    pub sample: RtpSample,
    pub source: SourceTime,
    /// Source error at the exact RTP tick boundary, including the sender
    /// report's own quantization unless it samples an exact tick.
    pub uncertainty_ns: u64,
    pub received_at: MonotonicTime,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Provenance {
    ArrivalEstimate,
    SenderReport,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Quality {
    Acquiring,
    Synchronized,
    Degraded,
    Holdover,
    Recovering,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Projection {
    pub global: GlobalInstant,
    pub rtp: RtpTimestamp,
    pub binding: Binding,
    pub provenance: Provenance,
    /// Present only when the track/sample has a qualified source association.
    pub source: Option<SourceTime>,
    pub quality: Quality,
}

#[derive(Clone, Copy)]
struct ReportFit {
    line: Line,
    received_at: MonotonicTime,
    feasible: DriftInterval,
}

impl ReportFit {
    fn observe(
        previous: Option<Self>,
        report: SenderReport,
        rate: ClockRate,
        config: Config,
    ) -> Result<Self, Error> {
        if report.uncertainty_ns > config.max_past_ns {
            return Err(Error::Invalid);
        }
        let mut line = nominal_rtp(report.sample.tick, report.source.as_nanos(), rate);
        let scale = line.per.checked_mul(PPM).ok_or(Error::Overflow)?;
        let mut feasible = DriftInterval::measured(line.origin.y, report.uncertainty_ns, scale)?;
        if let Some(previous) = previous {
            if report.received_at < previous.received_at
                || (line.origin.x < previous.line.origin.x
                    && line.origin.y < previous.line.origin.y)
            {
                return Err(Error::Stale);
            }
            let dx = line
                .origin
                .x
                .checked_sub(previous.line.origin.x)
                .ok_or(Error::Overflow)?;
            let dy = i128::from(line.origin.y)
                .checked_sub(i128::from(previous.line.origin.y))
                .ok_or(Error::Overflow)?;
            let nominal = dx
                .checked_abs()
                .and_then(|ticks| ticks.checked_mul(line.units))
                .ok_or(Error::Overflow)?;
            let displacement = DriftInterval::displacement(nominal, config.max_drift_ppm)?;
            if dx <= 0 {
                // Nonadvancing RTP can only be a replay if its source-time
                // interval still reaches the accepted fit at the previous tick.
                feasible
                    .advance(displacement)?
                    .intersect(previous.feasible)?;
                return Err(Error::Stale);
            }
            feasible = previous
                .feasible
                .advance(displacement)?
                .intersect(feasible)?;

            // Reports in one receive batch can share an arrival time. A tie
            // cannot refresh the fit, but it can contradict it.
            if report.received_at == previous.received_at {
                return Err(Error::Stale);
            }
            let observed = dy.checked_mul(scale).ok_or(Error::Overflow)?;
            let clamped = displacement.clamp(observed);
            (line.units, line.per) = if clamped == observed {
                (dy, dx)
            } else {
                // The displacement edge is an exact multiple of dx.
                (clamped.div_euclid(dx), scale)
            };
        }
        Ok(Self {
            line,
            received_at: report.received_at,
            feasible,
        })
    }
}

// The first sender report fixes a translation, not an estimate of UTC or
// a second adjustable timeline. A wide offset covers either signed extreme.
#[derive(Clone, Copy)]
struct Anchor {
    offset: i128,
    received_at: MonotonicTime,
}

impl Anchor {
    fn global(self, source: i64) -> Result<GlobalInstant, Error> {
        let at = i128::from(source)
            .checked_add(self.offset)
            .ok_or(Error::Overflow)?;
        Ok(GlobalInstant::from_nanos(narrow(at)?))
    }

    fn source(self, global: i64) -> Result<i64, Error> {
        narrow(
            i128::from(global)
                .checked_sub(self.offset)
                .ok_or(Error::Overflow)?,
        )
        .map_err(|_| Error::Unresolved)
    }
}

struct Track {
    rate: ClockRate,
    arrival: Option<Line>,
    report: Option<ReportFit>,
    source: Timeline,
    bridge: Option<i128>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReferenceState {
    Usable,
    Lost,
    Stepped,
}

#[derive(Clone, Copy)]
struct ReferenceLifecycle {
    state: ReferenceState,
    changed: MonotonicTime,
    last_event: Option<MonotonicTime>,
    invalidated_at: Option<MonotonicTime>,
}

pub struct ClockDomain {
    config: Config,
    binding: Binding,
    local: LocalOrigin,
    tracks: Box<[Option<Track>]>,
    anchor: Option<Anchor>,
    reference: ReferenceLifecycle,
    generation_started_at: MonotonicTime,
}

impl ClockDomain {
    pub fn new(config: Config, binding: Binding, local: LocalOrigin) -> Result<Self, Error> {
        config.validate()?;
        let capacity = usize::try_from(config.track_capacity).map_err(|_| Error::Overflow)?;
        Ok(Self {
            config,
            binding,
            local,
            tracks: std::iter::repeat_with(|| None).take(capacity).collect(),
            anchor: None,
            generation_started_at: local.at,
            reference: ReferenceLifecycle {
                state: ReferenceState::Usable,
                changed: local.at,
                last_event: None,
                invalidated_at: None,
            },
        })
    }

    /// Start a caller-validated new clock incarnation, never a route change.
    pub fn reset_generation(&mut self, binding: Binding, now: MonotonicTime) -> Result<(), Error> {
        if binding.domain != self.binding.domain || binding.generation <= self.binding.generation {
            return Err(Error::WrongBinding);
        }
        self.check_transition_time(now)?;
        self.binding = binding;
        self.generation_started_at = now;
        self.anchor = None;
        self.tracks.fill_with(|| None);
        Ok(())
    }

    /// Publish the receiver's reference state in notification order, using
    /// the current local monotonic time for `at`, not a backdated estimate
    /// of when a discontinuity first occurred. A step invalidates earlier
    /// reference evidence, not the relative timing of a publisher.
    pub fn set_reference_state(
        &mut self,
        binding: Binding,
        at: MonotonicTime,
        state: ReferenceState,
    ) -> Result<(), Error> {
        self.check_binding(binding)?;
        self.check_transition_time(at)?;
        if self.reference.last_event == Some(at) {
            return if self.reference.state == state {
                Ok(())
            } else {
                Err(Error::Stale)
            };
        }
        self.reference.last_event = Some(at);
        if self.reference.state != state || state == ReferenceState::Stepped {
            self.reference.state = state;
            self.reference.changed = at;
        }
        if state == ReferenceState::Stepped {
            self.reference.invalidated_at = Some(at);
        }
        Ok(())
    }

    fn check_transition_time(&self, at: MonotonicTime) -> Result<(), Error> {
        at.elapsed_since(self.generation_started_at)?;
        if let Some(last) = self.reference.last_event {
            at.elapsed_since(last)?;
        }
        if let Some(anchor) = self.anchor {
            at.elapsed_since(anchor.received_at)?;
        }
        Ok(())
    }

    pub const fn binding(&self) -> Binding {
        self.binding
    }

    /// A slot cannot be reused within this generation.
    pub fn bind_track(&mut self, slot: u32, rate: ClockRate) -> Result<RtpBinding, Error> {
        let index = usize::try_from(slot).map_err(|_| Error::OutOfWindow)?;
        let entry = self.tracks.get_mut(index).ok_or(Error::OutOfWindow)?;
        if entry.is_some() {
            return Err(Error::Invalid);
        }
        *entry = Some(Track {
            rate,
            arrival: None,
            report: None,
            source: Timeline::new(self.config.history_capacity),
            bridge: None,
        });
        Ok(RtpBinding {
            source: self.binding,
            track: slot,
            rate,
        })
    }

    pub fn bootstrap_track(
        &mut self,
        sample: RtpSample,
        received_at: MonotonicTime,
        now: MonotonicTime,
    ) -> Result<(), Error> {
        self.check_observation_age(received_at, now)?;
        let arrival = self.arrival_estimate(received_at)?;
        self.check_envelope(arrival, now)?;
        let track = self.track_mut(sample.binding)?;
        if track.arrival.is_some() || track.report.is_some() {
            return Err(Error::Invalid);
        }
        track.arrival = Some(nominal_rtp(sample.tick, arrival.as_nanos(), track.rate));
        Ok(())
    }

    /// `frontier` is at or beyond every previously assigned tick on this track.
    /// The value at it is preserved exactly; earlier ticks use retained segments.
    pub fn observe_sender_report(
        &mut self,
        report: SenderReport,
        frontier: i128,
        now: MonotonicTime,
    ) -> Result<(), Error> {
        self.check_observation_age(report.received_at, now)?;
        let track = self.track(report.sample.binding)?;
        let next = ReportFit::observe(track.report, report, track.rate, self.config)?;
        let line = next.line;
        let anchor = match self.anchor {
            Some(anchor) => anchor,
            None => Anchor {
                offset: i128::from(self.arrival_estimate(report.received_at)?.as_nanos())
                    .checked_sub(i128::from(report.source.as_nanos()))
                    .ok_or(Error::Overflow)?,
                received_at: report.received_at,
            },
        };
        self.check_envelope(anchor.global(report.source.as_nanos())?, report.received_at)?;
        let rewind = i128::from(self.config.reorder_ns)
            .checked_mul(i128::from(track.rate.hz()))
            .ok_or(Error::Overflow)?
            .div_euclid(NS_PER_SECOND);
        let ppm = self.config.slew_ppm;
        let phase_limit = self.config.max_phase_error_ns;
        let previous = if !track.source.is_empty() {
            Some((track.source.at(frontier)?, track.bridge))
        } else if let Some(arrival) = track.arrival {
            let global = arrival.at(frontier)?;
            self.check_envelope(GlobalInstant::from_nanos(global), now)?;
            Some((anchor.source(global)?, Some(frontier)))
        } else {
            None
        };
        let basis = previous.map_or_else(|| line.at(frontier), |(at, _)| Ok(at))?;
        self.check_envelope(anchor.global(basis)?, now)?;

        let track = self.track_mut(report.sample.binding)?;
        if let Some((previous, bridge)) = previous {
            if previous.abs_diff(line.at(frontier)?) > phase_limit {
                return Err(Error::OutOfWindow);
            }
            track.source.update(line, frontier, previous, rewind, ppm)?;
            track.bridge = bridge;
        } else {
            track.source.start(line);
        }
        track.report = Some(next);
        self.anchor = Some(anchor);
        Ok(())
    }

    /// Read-only; identical extended ticks use the same line. The caller
    /// retains the first-assigned output for retry/repair identity.
    pub fn project_rtp(&self, sample: RtpSample, now: MonotonicTime) -> Result<Projection, Error> {
        let track = self.track(sample.binding)?;
        if !track.source.includes(sample.tick) {
            return Err(Error::Unresolved);
        }
        now.elapsed_since(self.generation_started_at)?;
        let (global, provenance, source, quality) =
            if track.report.is_some() && track.bridge.is_none_or(|start| sample.tick >= start) {
                let anchor = self.anchor.ok_or(Error::Unresolved)?;
                now.elapsed_since(anchor.received_at)?;
                now.elapsed_since(self.reference.changed)?;
                let source = track.source.at(sample.tick)?;
                let quality = if self.reference.state != ReferenceState::Usable {
                    Quality::Degraded
                } else if self
                    .reference
                    .invalidated_at
                    .is_some_and(|at| anchor.received_at <= at)
                {
                    Quality::Recovering
                } else {
                    Quality::Acquiring
                };
                (
                    anchor.global(source)?,
                    Provenance::SenderReport,
                    Some(SourceTime::from_nanos(source)),
                    quality,
                )
            } else {
                let line = track.arrival.ok_or(Error::Unresolved)?;
                (
                    GlobalInstant::from_nanos(line.at(sample.tick)?),
                    Provenance::ArrivalEstimate,
                    None,
                    Quality::Degraded,
                )
            };
        self.check_envelope(global, now)?;
        Ok(Projection {
            global,
            rtp: track.rate.timestamp(global)?,
            binding: self.binding,
            provenance,
            source,
            quality,
        })
    }

    /// Sender-clock correlation from an accepted report fit, without the
    /// continuity bridge used by `project_rtp`. Not a receiver wall clock.
    pub fn sender_report_time(
        &self,
        sample: RtpSample,
        now: MonotonicTime,
    ) -> Result<SourceTime, Error> {
        let track = self.track(sample.binding)?;
        if !track.source.includes(sample.tick)
            || track.bridge.is_some_and(|start| sample.tick < start)
        {
            return Err(Error::Unresolved);
        }
        let report = track.report.ok_or(Error::Unresolved)?;
        self.check_observation_age(report.received_at, now)?;
        report.line.at(sample.tick).map(SourceTime::from_nanos)
    }

    fn track(&self, binding: RtpBinding) -> Result<&Track, Error> {
        let index = self.track_index(binding)?;
        self.tracks
            .get(index)
            .and_then(Option::as_ref)
            .ok_or(Error::WrongBinding)
    }

    fn track_mut(&mut self, binding: RtpBinding) -> Result<&mut Track, Error> {
        let index = self.track_index(binding)?;
        self.tracks
            .get_mut(index)
            .and_then(Option::as_mut)
            .ok_or(Error::WrongBinding)
    }

    fn track_index(&self, binding: RtpBinding) -> Result<usize, Error> {
        self.check_binding(binding.source)?;
        let index = usize::try_from(binding.track).map_err(|_| Error::WrongBinding)?;
        if self
            .tracks
            .get(index)
            .and_then(Option::as_ref)
            .is_none_or(|track| track.rate != binding.rate)
        {
            return Err(Error::WrongBinding);
        }
        Ok(index)
    }

    fn check_binding(&self, binding: Binding) -> Result<(), Error> {
        if self.binding != binding {
            return Err(Error::WrongBinding);
        }
        Ok(())
    }

    fn check_observation_age(
        &self,
        measured_at: MonotonicTime,
        now: MonotonicTime,
    ) -> Result<(), Error> {
        measured_at.elapsed_since(self.generation_started_at)?;
        if now.elapsed_since(measured_at)? > self.config.observation_max_age_ns {
            return Err(Error::Stale);
        }
        Ok(())
    }

    fn local_time(&self, at: MonotonicTime) -> Result<i128, Error> {
        i128::from(self.local.global.as_nanos())
            .checked_add(i128::from(at.elapsed_since(self.local.at)?))
            .ok_or(Error::Overflow)
    }

    fn arrival_estimate(&self, at: MonotonicTime) -> Result<GlobalInstant, Error> {
        let estimate = self
            .local_time(at)?
            .checked_sub(i128::from(self.config.nominal_delay_ns))
            .ok_or(Error::Overflow)?;
        Ok(GlobalInstant::from_nanos(narrow(estimate)?))
    }

    fn check_envelope(&self, capture: GlobalInstant, now: MonotonicTime) -> Result<(), Error> {
        let age = self
            .local_time(now)?
            .checked_sub(i128::from(capture.as_nanos()))
            .ok_or(Error::Overflow)?;
        if age > i128::from(self.config.max_past_ns)
            || age.checked_neg().ok_or(Error::Overflow)? > i128::from(self.config.max_future_ns)
        {
            return Err(Error::OutOfWindow);
        }
        Ok(())
    }
}

fn nominal_rtp(tick: i128, at: i64, rate: ClockRate) -> Line {
    Line {
        origin: Point { x: tick, y: at },
        units: NS_PER_SECOND,
        per: i128::from(rate.hz()),
    }
}
