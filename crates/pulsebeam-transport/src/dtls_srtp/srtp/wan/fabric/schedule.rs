//! Point-to-point SAVPF (RFC 4585 §3.5, RFC 8108 §5.4). All local SSRCs
//! share one CNAME. Only the permanent reporter originates feedback.
use super::{Association, Batch, Direction, Error, Reporting};
use std::{
    collections::BTreeMap,
    num::NonZeroU64,
    time::{Duration, Instant},
};

#[cfg(test)]
mod tests;

const TRR: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
struct Share {
    members: u64,
    senders: u64,
    bandwidth: NonZeroU64,
}

impl Share {
    // RFC 3550 §6.3.1: default 5%, sender fraction 1/4. Keep the
    // fractional share until the final conversion to nanoseconds.
    fn interval(self, sender: bool, octets: u64) -> Duration {
        let (count, parts, total) =
            if self.senders > 0 && self.senders.saturating_mul(4) <= self.members {
                if sender {
                    (self.senders, 1, 4)
                } else {
                    (self.members.saturating_sub(self.senders), 3, 4)
                }
            } else {
                (self.members, 1, 1)
            };
        let nanos = u128::from(octets)
            .saturating_mul(160_000_000_000)
            .saturating_mul(u128::from(count))
            .saturating_mul(total)
            .div_ceil(u128::from(self.bandwidth.get()).saturating_mul(parts));
        Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX).max(1))
    }
}

impl Reporting {
    /// Worst case for either reporter: sources can become active independently,
    /// so do not depend on synchronized collection or on combining their RRs.
    /// Reserve 20% of the reporter share for regular and non-CCFB feedback.
    fn positions(self, members: u64, sources: usize, headers: u64, ceiling: usize) -> usize {
        if sources == 0 || members < 3 {
            return 0;
        }
        let window = self
            .interval
            .min(self.max_age.saturating_sub(self.interval));
        let share = Share {
            members,
            senders: 1,
            bandwidth: self.session_bps,
        };
        let per_octet = share.interval(false, 1).as_nanos();
        let available = window
            .as_nanos()
            .saturating_mul(4)
            .checked_div(per_octet.saturating_mul(5).saturating_mul(sources as u128))
            .unwrap_or(0);
        let payload = usize::try_from(available.saturating_sub(u128::from(headers)))
            .unwrap_or(usize::MAX)
            .min(ceiling);
        let metrics = (payload.saturating_sub(100) / 4).saturating_mul(2);
        // A batch at either edge of the retention window must still be
        // correlatable. No credit for traffic evicted before the age bound.
        let intervals = self
            .max_age
            .as_nanos()
            .div_ceil(self.interval.as_nanos())
            .saturating_add(1);
        let retained = (super::history::CAPACITY as u128)
            .checked_div(intervals.saturating_mul(sources as u128))
            .unwrap_or(0);
        metrics.min(usize::try_from(retained).unwrap_or(0))
    }

    /// Either side can replace all of its bindings before the first retired
    /// member ages out. Retirements spend reporter share, but no longer need
    /// fresh metrics or transmission history.
    pub fn supports_duplex(self, active: usize, epoch: usize, ceiling: usize) -> bool {
        let members = (epoch as u64).saturating_mul(2).saturating_add(2);
        active <= epoch && self.positions(members, active, 48, ceiling) > 0
    }
}

impl Association {
    pub fn feedback_capacity(&self) -> usize {
        let members = (self.schedule.members.len() as u64)
            .saturating_add(1)
            .saturating_add(self.schedule.retired_count);
        self.collection.policy.positions(
            members,
            self.send.active,
            self.schedule.headers,
            self.limits.packet_budget.bytes(),
        )
    }
}

#[derive(Clone, Copy)]
struct Grant {
    id: u32,
    sender: bool,
    regular: bool,
}

#[derive(Clone, Copy)]
struct Timer {
    previous: Instant,
    next: Instant,
    regular: Option<Instant>,
    early: bool,
    cursor: u32,
}

impl Timer {
    fn new(now: Instant, interval: Duration) -> Result<Self, Error> {
        Ok(Self {
            previous: now,
            next: now.checked_add(interval).ok_or(Error::Exhausted)?,
            regular: None,
            early: true,
            cursor: 0,
        })
    }
    fn deadline(&self, pending: bool, now: Instant) -> Instant {
        if pending && self.early {
            return now.min(self.next);
        }
        // An empty opportunity before the minimum dither can only be suppressed.
        if !pending
            && let Some(last) = self.regular
            && let Some(min) = last.checked_add(Duration::from_millis(500))
        {
            return self.next.max(min);
        }
        self.next
    }
    fn take_early(&mut self) -> Result<(), Error> {
        let interval = self.next.saturating_duration_since(self.previous);
        self.previous = self.next;
        self.next = self.next.checked_add(interval).ok_or(Error::Exhausted)?;
        self.early = false;
        Ok(())
    }
}

struct Member {
    local: Option<Timer>,
    last_rtp: Option<Instant>,
}

pub(super) struct Schedule {
    session_bps: NonZeroU64,
    reporter: u32,
    members: BTreeMap<u32, Member>,
    // Retired identifiers have no media authority, even during timeout.
    retiring: BTreeMap<Instant, u64>,
    retired_count: u64,
    average_q8: u64,
    headers: u64,
    random: u64,
    feedback_after: Instant,
}

impl Schedule {
    pub(super) fn new(
        now: Instant,
        session_bps: NonZeroU64,
        reporter: u32,
        ipv6: bool,
    ) -> Result<Self, Error> {
        let headers = if ipv6 { 48 } else { 28 };
        let mut schedule = Self {
            session_bps,
            reporter,
            members: BTreeMap::new(),
            retiring: BTreeMap::new(),
            retired_count: 0,
            average_q8: 56_u64.saturating_add(headers) << 8,
            headers,
            random: getrandom::u64().map_err(|_| Error::Exhausted)?.max(1),
            feedback_after: now,
        };
        schedule.add(now, reporter, Direction::Send)?;
        Ok(schedule)
    }
    fn mean(&self) -> u64 {
        self.average_q8.div_ceil(256)
    }
    pub(super) fn observe(&mut self, payload: usize) {
        let sample = (payload as u64)
            .saturating_add(self.headers)
            .saturating_mul(256);
        self.average_q8 = self.average_q8.saturating_mul(15).saturating_add(sample) / 16;
    }
    fn share(&self) -> Share {
        Share {
            members: (self.members.len() as u64)
                .saturating_add(1)
                .saturating_add(self.retired_count),
            senders: self
                .members
                .values()
                .filter(|m| m.last_rtp.is_some())
                .count() as u64,
            bandwidth: self.session_bps,
        }
    }
    pub(super) fn breaker_intervals(&self, remote_sender: bool) -> super::breaker::Intervals {
        let share = self.share();
        let receiver = share.interval(remote_sender, self.mean());
        super::breaker::Intervals {
            td: share.interval(true, self.mean()),
            receiver,
            regular: receiver.max(TRR),
        }
    }

    fn expire(&mut self, now: Instant) {
        while let Some((&at, &count)) = self.retiring.first_key_value()
            && at <= now
        {
            self.retiring.pop_first();
            self.retired_count = self.retired_count.saturating_sub(count);
        }
        let cutoff = self
            .share()
            .interval(true, self.mean())
            .max(TRR)
            .saturating_mul(2);
        for member in self.members.values_mut() {
            if member
                .last_rtp
                .is_some_and(|at| now.saturating_duration_since(at) >= cutoff)
            {
                member.last_rtp = None;
            }
        }
    }
    pub(super) fn add(&mut self, now: Instant, id: u32, direction: Direction) -> Result<(), Error> {
        self.members.insert(
            id,
            Member {
                local: None,
                last_rtp: None,
            },
        );
        if direction == Direction::Send {
            let interval = self.interval(self.share(), false);
            let timer = Timer::new(now, interval)?;
            self.members.get_mut(&id).ok_or(Error::Binding)?.local = Some(timer);
        }
        Ok(())
    }
    pub(super) fn retire(&mut self, now: Instant, id: u32) {
        let timeout = self
            .share()
            .interval(false, self.mean())
            .max(Duration::from_secs(5))
            .saturating_mul(5);
        self.members.remove(&id);
        if let Some(at) = now.checked_add(timeout) {
            let count = self.retiring.entry(at).or_default();
            *count = count.saturating_add(1);
        }
        self.retired_count = self.retired_count.saturating_add(1);
    }
    pub(super) fn rtp(&mut self, now: Instant, id: u32) {
        if let Some(member) = self.members.get_mut(&id) {
            member.last_rtp = Some(now);
        }
    }
    fn randomize(&mut self, base: Duration, compensate: bool) -> Duration {
        // xorshift64 is used only for timer dither, never for protocol identifiers.
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        let factor = 500_000u128.saturating_add(u128::from(self.random % 1_000_000));
        let divisor = if compensate { 1_218_280 } else { 1_000_000 };
        let nanos = base.as_nanos().saturating_mul(factor).strict_div(divisor);
        Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX).max(1))
    }
    fn interval(&mut self, share: Share, sender: bool) -> Duration {
        self.randomize(share.interval(sender, self.mean()), true)
    }
    fn next(&self, now: Instant, pending: bool) -> Option<(Instant, u32)> {
        self.members
            .iter()
            .filter_map(|(&id, m)| {
                let timer = m.local.as_ref()?;
                let feedback = pending && id == self.reporter;
                let mut deadline = timer.deadline(feedback, now);
                if feedback {
                    deadline = deadline.max(self.feedback_after);
                }
                Some((deadline, id))
            })
            .min()
    }
    fn take(&mut self, now: Instant, pending: bool) -> Result<Option<Grant>, Error> {
        self.expire(now);
        let Some((when, id)) = self.next(now, pending) else {
            return Ok(None);
        };
        if now < when {
            return Ok(None);
        }
        let feedback = pending && id == self.reporter;
        let share = self.share();
        let member = self.members.get(&id).ok_or(Error::Binding)?;
        let sender = member.last_rtp.is_some();
        let timer = member.local.as_ref().ok_or(Error::Binding)?;
        let previous = timer.previous;
        let due = timer.next <= now;
        let reconsidered = if due {
            Some(
                previous
                    .checked_add(self.interval(share, sender))
                    .ok_or(Error::Exhausted)?,
            )
        } else {
            None
        };
        let dither = self.randomize(TRR, false);
        let interval = self.interval(share, sender);
        let timer = self
            .members
            .get_mut(&id)
            .and_then(|m| m.local.as_mut())
            .ok_or(Error::Binding)?;
        if let Some(at) = reconsidered {
            timer.next = at;
        }
        if timer.next > now {
            if feedback && timer.early {
                timer.take_early()?;
                return Ok(Some(Grant {
                    id,
                    sender: false,
                    regular: false,
                }));
            }
            return Ok(None);
        }
        timer.previous = now;
        timer.next = now.checked_add(interval).ok_or(Error::Exhausted)?;
        timer.early = true;
        let regular = timer
            .regular
            .is_none_or(|last| now.saturating_duration_since(last) >= dither);
        if regular {
            timer.regular = Some(now);
        } else if !feedback {
            return Ok(None);
        }
        Ok(Some(Grant {
            id,
            sender,
            regular,
        }))
    }
}

impl Association {
    fn egress_ready(&self, now: Instant) -> Instant {
        self.history.governor.egress.ready(now)
    }
    pub fn control_deadline(&self, now: Instant) -> Option<Instant> {
        self.scheduled_deadline(now)
            .map(|at| at.max(self.egress_ready(now)))
    }
    fn scheduled_deadline(&self, now: Instant) -> Option<Instant> {
        let next = self
            .collection
            .next(now)
            .map(|(at, _)| at)
            .into_iter()
            .chain(self.pictures.next().map(|(at, _)| at))
            .min();
        if next.is_some_and(|at| at <= now) {
            return self.schedule.next(now, true).map(|(at, _)| at);
        }
        self.schedule
            .next(now, false)
            .map(|(at, _)| at)
            .into_iter()
            .chain(next)
            .min()
    }
    /// Recompute the deadline after each call and whenever feedback becomes pending.
    /// One call never grants permission to flush a second split.
    pub fn poll_control(&mut self, now: Instant, ntp: u64) -> Result<Batch, Error> {
        if self.egress_ready(now) > now {
            return Ok(Batch {
                packet: None,
                complete: 0,
                prefix: 0,
            });
        }
        let batch = self.scheduled_control(now, ntp)?;
        if let Some(packet) = &batch.packet {
            self.history.governor.egress.report(
                now,
                packet
                    .bytes
                    .len()
                    .saturating_add(self.history.governor.headers),
            )?;
        }
        Ok(batch)
    }
    fn scheduled_control(&mut self, now: Instant, ntp: u64) -> Result<Batch, Error> {
        self.history.expire(now);
        let mut batch = Batch {
            packet: None,
            complete: 0,
            prefix: 0,
        };
        let due = self.collection.next(now).filter(|(at, _)| *at <= now);
        let picture = self
            .pictures
            .next()
            .filter(|(time, _)| *time <= now && due.is_none_or(|(at, _)| *time < at));
        let feedback = picture.is_some() || due.is_some();
        let reporter = self.reporter();
        let previous = self
            .schedule
            .members
            .get(&reporter)
            .and_then(|member| member.local);
        let Some(Grant {
            id,
            sender,
            regular,
        }) = self.schedule.take(now, feedback)?
        else {
            return Ok(batch);
        };
        if id == self.reporter() && feedback {
            let result = if let Some((_, request)) = picture {
                self.seal_picture(now, request)
            } else {
                self.emit_feedback(now, ntp, due.and_then(|(_, nack)| nack))
            };
            if let Ok(Batch {
                packet: Some(packet),
                ..
            }) = &result
            {
                let bytes = (packet.bytes.len() as u64).saturating_add(self.schedule.headers);
                let gap = self.schedule.share().interval(false, bytes);
                self.schedule.feedback_after = now.checked_add(gap).ok_or(Error::Exhausted)?;
                return result;
            }
            // Discard expired feedback without losing a due regular report.
            if !regular || result.is_err() {
                self.schedule
                    .members
                    .get_mut(&reporter)
                    .ok_or(Error::Binding)?
                    .local = previous;
                return result;
            }
        }
        let overhead = if sender { 76 } else { 56 };
        let limit = (self.limits.packet_budget.bytes().saturating_sub(overhead) / 24).min(31);
        let timer = self
            .schedule
            .members
            .get_mut(&id)
            .and_then(|m| m.local.as_mut())
            .ok_or(Error::Binding)?;
        let cursor = timer.cursor;
        let mut sources = Vec::new();
        for (&source, stats) in self
            .receivers
            .range((
                std::ops::Bound::Excluded(cursor),
                std::ops::Bound::Unbounded,
            ))
            .chain(self.receivers.range(..=cursor))
        {
            if source != id && stats.changed(id) {
                sources.push(source);
                if sources.len() == limit {
                    break;
                }
            }
        }
        if let Some(&last) = sources.last() {
            timer.cursor = last;
        }
        batch.packet = Some(self.seal_regular(now, ntp, id, sender, &sources)?);
        Ok(batch)
    }
}
