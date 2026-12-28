//! Clock evidence scoped to authenticated publisher admission. An SR describes
//! the publisher's NTP coordinate, not the receiver's global reference.

use std::collections::{HashMap, VecDeque};

use pulsebeam_clock::{
    Error,
    domain::{
        ClockDomain, Config, LocalOrigin, Projection, ReferenceState, RtpSample, SenderReport,
    },
    time::{Binding, ClockRate, GlobalInstant, MonotonicTime, RtpBinding, SourceTime},
};
use pulsebeam_runtime::time::Instant;

const NS_PER_SECOND: i128 = 1_000_000_000;
const NTP_ERA_SECONDS: i128 = 4_294_967_296;
const NTP_TO_UNIX_SECONDS: i128 = 2_208_988_800;
const EVIDENCE_AGE_NS: u64 = 10_000_000_000;
const REORDER_NS: u64 = 2_000_000_000;
const ASSIGNED_SAMPLES: usize = 256;
// A report clock can be offset from UTC, but a far-off epoch doesn't qualify
// an initial era. Forward using arrival cadence if it cannot be unfolded.
const ERA_BOOTSTRAP_WINDOW_SECONDS: u128 = 86_400 * 365;

const CONFIG: Config = Config {
    track_capacity: 1,
    nominal_delay_ns: 0,
    max_past_ns: 30_000_000_000,
    max_future_ns: REORDER_NS,
    observation_max_age_ns: EVIDENCE_AGE_NS,
    max_drift_ppm: 2_000,
    reorder_ns: REORDER_NS,
    history_capacity: 8,
    slew_ppm: 1_000,
    max_phase_error_ns: REORDER_NS,
};

#[derive(Clone, Copy)]
struct TimedTick {
    tick: i128,
    at: MonotonicTime,
}

/// Opaque datagrams have admission time, not a publisher sample clock.
pub(crate) struct DatagramClock {
    origin: Instant,
    offset: u32,
}

impl DatagramClock {
    pub(crate) fn applies(facts: pulsebeam_proto::state::DataTrack) -> bool {
        // SDK records and layered pictures have client-defined fragment
        // boundaries and a shared sample time. Neither is a Fabric datagram.
        facts.clock_rate == pulsebeam_core::fabric::Profile::Opaque.clock_rate()
            && facts.topic_delivery.is_none()
            && !facts.require_descriptor
    }

    pub(crate) fn new(source: &crate::fabric::Source) -> Self {
        // The low 32 bits of the server-minted UUIDv7 are random per publication.
        let [.., a, b, c, d] = *source.publication().as_bytes();
        Self {
            origin: Instant::now(),
            offset: u32::from_be_bytes([a, b, c, d]),
        }
    }

    pub(crate) fn timestamp(&self, now: Instant) -> u32 {
        let elapsed = now.saturating_duration_since(self.origin);
        let ticks = elapsed.as_nanos().strict_mul(90_000) / 1_000_000_000;
        let [a, b, c, d, ..] = ticks.to_le_bytes();
        self.offset.wrapping_add(u32::from_le_bytes([a, b, c, d]))
    }
}

pub(crate) struct PublisherClock {
    origin: Instant,
    global_origin: GlobalInstant,
    domain: ClockDomain,
    encodings: Box<[EncodingClock]>,
    reference: Option<(u64, ReferenceState)>,
}

#[derive(Clone, Copy)]
pub(crate) struct AssignedSample {
    pub timestamp: u32,
    #[cfg(test)]
    projection: Option<(Instant, Projection)>,
    #[cfg(test)]
    evidence: Option<(usize, MonotonicTime)>,
}

#[cfg(test)]
impl AssignedSample {
    pub(crate) fn timing_at(self, clock: &PublisherClock, now: Instant) -> Option<Projection> {
        let (assigned_at, mut projection) = self.projection?;
        if projection.binding != clock.domain.binding() {
            return None;
        }
        if now.checked_duration_since(assigned_at)? >= crate::fabric::MAX_REPAIR_LIFETIME {
            return None;
        }
        // Cadence survives holdover, but neither a cache hit nor a later
        // report renews the association used to assign this sample.
        if projection.provenance == pulsebeam_clock::domain::Provenance::SenderReport
            && !self.evidence.is_some_and(|(slot, at)| {
                clock.encodings.get(slot).is_some_and(|track| {
                    track.invalidated_at.is_none_or(|cut| at > cut)
                        && clock
                            .at(now)
                            .and_then(|now| now.elapsed_since(at))
                            .is_ok_and(|age| age <= EVIDENCE_AGE_NS)
                })
            })
        {
            projection.source = None;
            projection.quality = pulsebeam_clock::domain::Quality::Holdover;
        }
        Some(projection)
    }
}

/// Keep the highest NTP label even when a report is evicted or expires.
/// The other report is either an earlier drift probe or a simultaneous
/// or later contradiction. A contradictory pair cannot bootstrap a clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DeferredReport {
    other: Option<pulsebeam_rtc::SenderReport>,
    highest: pulsebeam_rtc::SenderReport,
}

impl DeferredReport {
    pub(crate) fn new(highest: pulsebeam_rtc::SenderReport) -> Self {
        Self {
            other: None,
            highest,
        }
    }

    fn ambiguous(self) -> bool {
        self.other
            .is_some_and(|other| other.arrival >= self.highest.arrival)
    }

    fn arrival(self) -> std::time::Instant {
        self.other.map_or(self.highest.arrival, |other| {
            other.arrival.max(self.highest.arrival)
        })
    }

    fn bootstrap_origin(self, now: Instant) -> Option<Instant> {
        if self.ambiguous() {
            return None;
        }
        let recent = |report: pulsebeam_rtc::SenderReport| {
            let at = report.arrival.into();
            let age = now.checked_duration_since(at)?.as_nanos();
            (age <= u128::from(EVIDENCE_AGE_NS)).then_some(at)
        };
        let latest = recent(self.highest)?;
        Some(self.other.and_then(recent).unwrap_or(latest))
    }

    fn repeats(self, report: pulsebeam_rtc::SenderReport) -> bool {
        self.other.into_iter().chain([self.highest]).any(|old| {
            old == pulsebeam_rtc::SenderReport {
                arrival: old.arrival,
                ..report
            }
        })
    }

    fn check_next(&mut self, report: pulsebeam_rtc::SenderReport) -> Result<(), Error> {
        let arrival = self.arrival();
        if report.arrival < arrival || self.repeats(report) {
            return Err(Error::Stale);
        }
        // Qualifying bootstrap labels span less than half an NTP era.
        let order = match report.ntp_seconds.wrapping_sub(self.highest.ntp_seconds) {
            0 => report.ntp_fraction.cmp(&self.highest.ntp_fraction),
            delta if delta < 1 << 31 => std::cmp::Ordering::Greater,
            _ => std::cmp::Ordering::Less,
        };
        if report.arrival > arrival {
            if order.is_gt() {
                return Ok(());
            }
            // A delayed report can precede both coordinates. Advancing
            // RTP with a frozen or regressing NTP label is not a replay.
            let back = self
                .highest
                .rtp_timestamp
                .wrapping_sub(report.rtp_timestamp);
            if self.ambiguous() || (order.is_lt() && (1..1 << 31).contains(&back)) {
                return Err(Error::Stale);
            }
        }
        self.other = Some(if order.is_gt() {
            std::mem::replace(&mut self.highest, report)
        } else {
            report
        });
        Err(Error::Ambiguous)
    }

    pub(crate) fn record(
        pending: &mut Option<Self>,
        report: pulsebeam_rtc::SenderReport,
    ) -> Result<(), Error> {
        let Some(old) = pending else {
            *pending = Some(Self::new(report));
            return Ok(());
        };
        old.check_next(report)?;
        old.other = (!old.ambiguous()).then_some(old.highest);
        old.highest = report;
        Ok(())
    }
}

struct EncodingClock {
    track: RtpBinding,
    primary_ssrc: u32,
    frontier: Option<TimedTick>,
    pending_report: Option<DeferredReport>,
    last_report: Option<(MonotonicTime, SourceTime)>,
    invalidated_at: Option<MonotonicTime>,
    assigned: HashMap<u32, AssignedSample>,
    assigned_order: VecDeque<(Instant, u32)>,
    latest_assignment: Option<(Instant, u32, u32)>,
}

impl PublisherClock {
    pub(crate) fn admit(
        binding: Binding,
        primary_ssrc: u32,
        rate: ClockRate,
        now: Instant,
        reference: &crate::clock::reference::Estimate,
        deferred: Option<DeferredReport>,
    ) -> Result<Self, Error> {
        use pulsebeam_clock::time::GlobalDuration;
        let deferred = deferred.filter(|pending| {
            pending.highest.ssrc == primary_ssrc && pending.arrival() <= now.into_std()
        });
        let earlier = deferred.and_then(|pending| {
            let at = pending.bootstrap_origin(now)?;
            let age = i64::try_from(now.checked_duration_since(at)?.as_nanos()).ok()?;
            let global = reference
                .global
                .checked_add(GlobalDuration::from_nanos(age.saturating_neg()))
                .ok()?;
            Some((at, global))
        });
        // The first packet can already be in the receive queue when discovery
        // completes. Reserve only the admission/repair window, not an old era.
        let slack = pulsebeam_runtime::time::Duration::from_millis(120);
        let (origin, global) = earlier.unwrap_or((now, reference.global));
        let origin = origin.checked_sub(slack).ok_or(Error::Overflow)?;
        let global = global.checked_add(GlobalDuration::from_nanos(-120_000_000))?;
        let mut clock =
            Self::with_verified_members(binding, &[(primary_ssrc, rate)], origin, global)?;
        clock.sync_host_reference(now, Some(reference));
        let track = clock.encodings.first_mut().ok_or(Error::WrongBinding)?;
        // Expiry loses timing evidence, not the encoding's replay fence.
        track.pending_report = deferred;
        Ok(clock)
    }

    /// Membership is a caller-verified assertion about one source reference.
    /// Neither a common transport nor an RTP/RTCP identifier proves it.
    fn with_verified_members(
        binding: Binding,
        members: &[(u32, ClockRate)],
        admitted_at: Instant,
        global_origin: GlobalInstant,
    ) -> Result<Self, Error> {
        let track_capacity = u32::try_from(members.len()).map_err(|_| Error::OutOfWindow)?;
        let mut domain = ClockDomain::new(
            Config {
                track_capacity,
                ..CONFIG
            },
            binding,
            LocalOrigin {
                at: MonotonicTime::from_nanos(0),
                global: global_origin,
            },
        )?;
        let mut encodings = Vec::with_capacity(members.len());
        for (slot, &(primary_ssrc, rate)) in members.iter().enumerate() {
            if encodings
                .iter()
                .any(|encoding: &EncodingClock| encoding.primary_ssrc == primary_ssrc)
            {
                return Err(Error::Invalid);
            }
            encodings.push(EncodingClock {
                track: domain
                    .bind_track(u32::try_from(slot).map_err(|_| Error::OutOfWindow)?, rate)?,
                primary_ssrc,
                frontier: None,
                pending_report: None,
                last_report: None,
                invalidated_at: None,
                assigned: HashMap::with_capacity(ASSIGNED_SAMPLES),
                assigned_order: VecDeque::with_capacity(ASSIGNED_SAMPLES),
                latest_assignment: None,
            });
        }
        Ok(Self {
            origin: admitted_at,
            global_origin,
            domain,
            encodings: encodings.into_boxed_slice(),
            reference: None,
        })
    }

    fn at(&self, instant: Instant) -> Result<MonotonicTime, Error> {
        let age = instant
            .checked_duration_since(self.origin)
            .ok_or(Error::Stale)?;
        Ok(MonotonicTime::from_nanos(
            u64::try_from(age.as_nanos()).map_err(|_| Error::Overflow)?,
        ))
    }

    pub(crate) fn sync_host_reference(
        &mut self,
        now: Instant,
        reference: Option<&crate::clock::reference::Estimate>,
    ) {
        let generation = reference.map_or_else(
            || self.reference.map_or(0, |(generation, _)| generation),
            |reference| reference.evidence_generation,
        );
        let locked = reference.is_some_and(|reference| reference.uncertainty_ns.is_some());
        let _ = self.host_reference(now, generation, locked);
    }

    fn host_reference(&mut self, now: Instant, generation: u64, locked: bool) -> Result<(), Error> {
        let state = match self.reference {
            Some((prior, _)) if prior != generation => ReferenceState::Stepped,
            _ if locked => ReferenceState::Usable,
            _ => ReferenceState::Lost,
        };
        if self.reference == Some((generation, state)) {
            return Ok(());
        }
        let at = self.at(now)?;
        self.domain
            .set_reference_state(self.domain.binding(), at, state)?;
        self.reference = Some((generation, state));
        Ok(())
    }

    /// Assign once per source sample. The bounded sample cache is independent
    /// of sequence identity: several packets and repairs can name one sample.
    pub(crate) fn assign_sample(
        &mut self,
        slot: usize,
        raw: u32,
        arrival: Instant,
        now: Instant,
    ) -> AssignedSample {
        let fallback = AssignedSample {
            timestamp: 0,
            #[cfg(test)]
            projection: None,
            #[cfg(test)]
            evidence: None,
        };
        let Some(track) = self.encodings.get_mut(slot) else {
            return fallback;
        };
        let retention = pulsebeam_runtime::time::Duration::from_nanos(REORDER_NS);
        while let Some(&(assigned_at, oldest)) = track.assigned_order.front() {
            if now.saturating_duration_since(assigned_at) <= retention {
                break;
            }
            track.assigned_order.pop_front();
            track.assigned.remove(&oldest);
        }
        if let Some(sample) = track.assigned.get(&raw) {
            return *sample;
        }
        let projection =
            self.media(slot, raw, arrival, now)
                .ok()
                .map(|(mut projection, sender_time)| {
                    // Keep the slewed cadence for RTP. Its arrival bridge is not the
                    // source coordinate of a related track on a different route.
                    projection.source = sender_time;
                    projection
                });
        let Some(track) = self.encodings.get_mut(slot) else {
            return fallback;
        };
        let timestamp = projection.map(|time| time.rtp.0).unwrap_or_else(|| {
            if let Some((previous_at, previous_raw, previous_timestamp)) = track.latest_assignment {
                // An ambiguous or physically implausible source jump cannot
                // move the admitted cadence by half an RTP wrap.
                let delta = raw.wrapping_sub(previous_raw);
                let age = arrival.saturating_duration_since(previous_at).as_nanos();
                let expected = age
                    .saturating_mul(u128::from(track.track.rate.hz()))
                    .div_euclid(1_000_000_000);
                let tolerance = u128::from(REORDER_NS)
                    .saturating_mul(u128::from(track.track.rate.hz()))
                    .div_euclid(1_000_000_000);
                if u128::from(delta).abs_diff(expected) <= tolerance {
                    previous_timestamp.wrapping_add(delta)
                } else {
                    let cadence =
                        u32::try_from(expected.rem_euclid(1u128 << 32)).unwrap_or_default();
                    previous_timestamp.wrapping_add(cadence)
                }
            } else {
                use pulsebeam_clock::time::GlobalDuration;
                let signed_age = if let Some(age) = arrival.checked_duration_since(self.origin) {
                    i64::try_from(age.as_nanos()).unwrap_or(i64::MAX)
                } else {
                    i64::try_from(self.origin.saturating_duration_since(arrival).as_nanos())
                        .unwrap_or(i64::MAX)
                        .saturating_neg()
                };
                let arrival_time = self
                    .global_origin
                    .checked_add(GlobalDuration::from_nanos(signed_age))
                    .unwrap_or(self.global_origin);
                track
                    .track
                    .rate
                    .timestamp(arrival_time)
                    .map_or(0, |timestamp| timestamp.0)
            }
        });
        if track.assigned_order.len() == ASSIGNED_SAMPLES
            && let Some((_, oldest)) = track.assigned_order.pop_front()
        {
            track.assigned.remove(&oldest);
        }
        let sample = AssignedSample {
            timestamp,
            #[cfg(test)]
            projection: projection.map(|projection| (now, projection)),
            #[cfg(test)]
            evidence: track.last_report.map(|(at, _)| (slot, at)),
        };
        track.assigned_order.push_back((now, raw));
        track.assigned.insert(raw, sample);
        if track
            .latest_assignment
            .is_none_or(|(previous, _, _)| arrival >= previous)
        {
            track.latest_assignment = Some((arrival, raw, timestamp));
        }
        sample
    }

    fn media(
        &mut self,
        slot: usize,
        residue: u32,
        received_at: Instant,
        now: Instant,
    ) -> Result<(Projection, Option<SourceTime>), Error> {
        let at = self.at(received_at)?;
        let measured = self.at(now)?;
        if measured.elapsed_since(at)? > EVIDENCE_AGE_NS {
            return Err(Error::Stale);
        }
        let track = self.encodings.get_mut(slot).ok_or(Error::WrongBinding)?;
        let tick = match track.frontier {
            Some(frontier) => unwrap_rtp(residue, at, frontier, track.track.rate)?,
            None => i128::from(residue),
        };
        let sample = RtpSample {
            binding: track.track,
            tick,
        };
        if track.frontier.is_none() {
            self.domain.bootstrap_track(sample, at, measured)?;
            track.frontier = Some(TimedTick { tick, at });
            // Unwrap a deferred SR against the first authenticated tick before
            // freezing the sample. The bridge preserves the bootstrap cadence.
            if let Some(pending) = track
                .pending_report
                .take_if(|reports| reports.bootstrap_origin(now).is_some())
            {
                if let Some(previous) = pending.other {
                    let _ = self.report(previous, now);
                }
                let _ = self.report(pending.highest, now);
            }
        }
        let projection = self.domain.project_rtp(sample, measured)?;
        let sender_time = self.domain.sender_report_time(sample, measured).ok();
        let track = self.encodings.get_mut(slot).ok_or(Error::WrongBinding)?;
        if track.frontier.is_none_or(|prior| tick > prior.tick) {
            track.frontier = Some(TimedTick { tick, at });
        }
        Ok((projection, sender_time))
    }

    pub(crate) fn report(
        &mut self,
        report: pulsebeam_rtc::SenderReport,
        now: Instant,
    ) -> Result<(), Error> {
        let at = self.at(report.arrival.into())?;
        let now = self.at(now)?;
        if now.elapsed_since(at)? > EVIDENCE_AGE_NS {
            return Err(Error::Stale);
        }
        let track = self
            .encodings
            .iter_mut()
            .find(|encoding| encoding.primary_ssrc == report.ssrc)
            .ok_or(Error::WrongBinding)?;
        if track.invalidated_at.is_some_and(|cut| at <= cut) {
            return Err(Error::Stale);
        }
        let result =
            Self::accept_report(&mut self.domain, self.global_origin, track, report, at, now);
        // Retain the last accepted fit for continuity and drift checks, but
        // withdraw its source association even from already cached samples.
        if matches!(result, Err(Error::OutOfWindow | Error::Ambiguous))
            && track.last_report.is_some_and(|(prior, _)| at >= prior)
        {
            track.invalidated_at = Some(at);
        }
        result
    }

    fn accept_report(
        domain: &mut ClockDomain,
        global_origin: GlobalInstant,
        track: &mut EncodingClock,
        report: pulsebeam_rtc::SenderReport,
        at: MonotonicTime,
        now: MonotonicTime,
    ) -> Result<(), Error> {
        let Some(frontier) = track.frontier else {
            return DeferredReport::record(&mut track.pending_report, report);
        };
        // More of the same receive batch can follow the first primary.
        if let Some(pending) = &mut track.pending_report {
            pending.check_next(report)?;
        }
        let source = Self::unfold_report(
            global_origin,
            track.last_report,
            at,
            report.ntp_seconds,
            report.ntp_fraction,
        )?;
        let tick = unwrap_rtp(report.rtp_timestamp, at, frontier, track.track.rate)?;
        // The exact sampling phase within the RTP tick is not observable.
        let uncertainty_ns = 1_000_000_000u64
            .div_ceil(u64::from(track.track.rate.hz()))
            .saturating_add(1);
        domain.observe_sender_report(
            SenderReport {
                sample: RtpSample {
                    binding: track.track,
                    tick,
                },
                source,
                uncertainty_ns,
                received_at: at,
            },
            frontier.tick,
            now,
        )?;
        track.pending_report = None;
        track.last_report = Some((at, source));
        Ok(())
    }

    fn unfold_report(
        global_origin: GlobalInstant,
        last_report: Option<(MonotonicTime, SourceTime)>,
        at: MonotonicTime,
        seconds: u32,
        fraction: u32,
    ) -> Result<SourceTime, Error> {
        let (pivot, window) = if let Some((previous, source)) = last_report {
            let age = at.elapsed_since(previous)?;
            let pivot = i128::from(source.as_nanos())
                .saturating_add(i128::from(age))
                .saturating_add(NTP_TO_UNIX_SECONDS.saturating_mul(NS_PER_SECOND));
            (pivot, 30)
        } else {
            let pivot = i128::from(global_origin.as_nanos())
                .saturating_add(i128::from(at.as_nanos()))
                .saturating_add(NTP_TO_UNIX_SECONDS.saturating_mul(NS_PER_SECOND));
            (pivot, ERA_BOOTSTRAP_WINDOW_SECONDS)
        };
        let extended = nearest_residue(
            i128::from(seconds),
            pivot.div_euclid(NS_PER_SECOND),
            NTP_ERA_SECONDS,
        )?;
        if extended.abs_diff(pivot.div_euclid(NS_PER_SECOND)) > window {
            return Err(Error::OutOfWindow);
        }
        let ns = extended
            .saturating_sub(NTP_TO_UNIX_SECONDS)
            .saturating_mul(NS_PER_SECOND)
            .saturating_add(
                i128::from(fraction)
                    .saturating_mul(NS_PER_SECOND)
                    .div_euclid(NTP_ERA_SECONDS),
            );
        Ok(SourceTime::from_nanos(
            i64::try_from(ns).map_err(|_| Error::Overflow)?,
        ))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PictureReport {
    arrival: std::time::Instant,
    pub(crate) evidence: pulsebeam_core::media::independent::ingress::Report,
}

impl PictureReport {
    /// A matching RTP/NTP slope still permits both coordinates to jump
    /// together. Receive time can disprove a shared clock, never establish it.
    pub(crate) fn plausible_with(self, other: Self) -> bool {
        let (early, late) = if self.arrival <= other.arrival {
            (self, other)
        } else {
            (other, self)
        };
        let elapsed = late.arrival.duration_since(early.arrival).as_nanos();
        let tolerance = elapsed
            .strict_mul(u128::from(CONFIG.max_drift_ppm))
            .div_ceil(1_000_000)
            .strict_add(u128::from(CONFIG.max_phase_error_ns));
        let source = i128::from(late.evidence.anchor.nanos)
            .strict_sub(i128::from(early.evidence.anchor.nanos));
        i128::try_from(elapsed).is_ok_and(|observed| source.abs_diff(observed) <= tolerance)
    }
}

/// Paired input reports share one authenticated Native binding and CNAME.
/// Only their relative source times matter; a host or transport clock cannot
/// supply the timestamp offset of a different encoding.
pub(crate) fn picture_report(
    now: Instant,
    report: pulsebeam_rtc::SenderReport,
    previous: Option<PictureReport>,
    peer: Option<PictureReport>,
) -> Result<PictureReport, Error> {
    use pulsebeam_core::media::independent::{Anchor, ingress::Report};
    let arrival = report.arrival;
    let expires = arrival
        .checked_add(std::time::Duration::from_secs(5))
        .ok_or(Error::Overflow)?;
    if arrival > now.into_std()
        || expires <= now.into_std()
        || previous.is_some_and(|old| arrival < old.arrival)
    {
        return Err(Error::Stale);
    }
    let seconds = i128::from(report.ntp_seconds);
    let pivot = previous.or(peer).map_or(seconds, |other| {
        i128::from(other.evidence.anchor.nanos).div_euclid(NS_PER_SECOND)
    });
    let seconds = nearest_residue(seconds, pivot, NTP_ERA_SECONDS)?;
    let nanos = seconds.strict_mul(NS_PER_SECOND).strict_add(
        i128::from(report.ntp_fraction)
            .strict_mul(NS_PER_SECOND)
            .div_euclid(NTP_ERA_SECONDS),
    );
    let nanos = i64::try_from(nanos).map_err(|_| Error::Overflow)?;
    let raw = i128::from(report.rtp_timestamp);
    let rtp = if let Some(old) = previous.map(|p| p.evidence) {
        let elapsed = nanos.checked_sub(old.anchor.nanos).ok_or(Error::Overflow)?;
        let ticks = i128::from(elapsed).strict_mul(9).div_euclid(100_000);
        let expected = i128::from(old.anchor.rtp).strict_add(ticks);
        let extended = nearest_residue(raw, expected, 1_i128 << 32)?;
        // A replay must repeat both coordinates. A delayed report may
        // precede both, but cannot advance RTP against frozen source time.
        if (elapsed == 0 && extended == i128::from(old.anchor.rtp))
            || (elapsed < 0 && extended < i128::from(old.anchor.rtp))
        {
            return Err(Error::Stale);
        }
        let tolerance = ticks
            .unsigned_abs()
            .strict_mul(u128::from(CONFIG.max_drift_ppm))
            .div_ceil(1_000_000)
            .strict_add(1);
        if elapsed <= 0
            || tolerance >= 1 << 31
            || extended.abs_diff(expected) > tolerance
            || extended <= i128::from(old.anchor.rtp)
        {
            return Err(Error::OutOfWindow);
        }
        extended
    } else {
        raw
    };
    let next = PictureReport {
        arrival,
        evidence: Report {
            anchor: Anchor {
                rtp: rtp.try_into().map_err(|_| Error::Overflow)?,
                nanos,
            },
            expires,
        },
    };
    if previous.is_some_and(|old| !old.plausible_with(next)) {
        return Err(Error::OutOfWindow);
    }
    Ok(next)
}

fn nearest_residue(residue: i128, pivot: i128, modulus: i128) -> Result<i128, Error> {
    let half = modulus.div_euclid(2);
    let delta = residue
        .checked_sub(pivot)
        .ok_or(Error::Overflow)?
        .rem_euclid(modulus);
    if delta == half {
        return Err(Error::Ambiguous);
    }
    let delta = if delta > half {
        delta.saturating_sub(modulus)
    } else {
        delta
    };
    pivot.checked_add(delta).ok_or(Error::Overflow)
}

fn unwrap_rtp(
    raw: u32,
    at: MonotonicTime,
    frontier: TimedTick,
    rate: ClockRate,
) -> Result<i128, Error> {
    let elapsed = i128::from(at.as_nanos()).saturating_sub(i128::from(frontier.at.as_nanos()));
    let hz = i128::from(rate.hz());
    let predicted = elapsed.saturating_mul(hz).div_euclid(NS_PER_SECOND);
    let allowance_ns = elapsed
        .unsigned_abs()
        .saturating_mul(u128::from(CONFIG.max_drift_ppm))
        .div_euclid(1_000_000)
        .saturating_add(u128::from(REORDER_NS));
    let allowance = allowance_ns
        .saturating_mul(u128::from(rate.hz()))
        .div_euclid(1_000_000_000);
    if allowance >= 2_147_483_648 {
        return Err(Error::Ambiguous);
    }
    let pivot = frontier
        .tick
        .checked_add(predicted)
        .ok_or(Error::Overflow)?;
    let tick = nearest_residue(i128::from(raw), pivot, NTP_ERA_SECONDS)?;
    if tick.abs_diff(pivot) > allowance {
        return Err(Error::OutOfWindow);
    }
    Ok(tick)
}

#[cfg(test)]
mod tests;
