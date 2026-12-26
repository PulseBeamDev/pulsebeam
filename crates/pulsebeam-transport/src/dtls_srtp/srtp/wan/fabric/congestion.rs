//! Never queue ciphertext at the protection boundary. All media on an
//! association spends one IP byte budget. Only exact, final observations
//! affect the originating SSRC's rate and feedback circuit breaker.
use super::{Association, Datagram, Error, Original, Reporting};
use std::{
    cell::Cell,
    collections::{BTreeMap, VecDeque},
    num::NonZeroU64,
    rc::Rc,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Pressure {
    Reporter,
    Pacing,
    Backoff,
    Stopped,
}

mod charge;

fn cost(bps: u64, size: usize) -> Duration {
    let ns = charge::reserve(bps, size as u64, 0, u128::MAX).unwrap_or(u128::MAX);
    Duration::from_nanos(u64::try_from(ns).unwrap_or(u64::MAX))
}

fn reserve_media(
    now: Instant,
    next: Option<Instant>,
    bps: u64,
    bytes: usize,
    burst: Duration,
) -> Option<Instant> {
    let start = next.unwrap_or(now).max(now);
    let debt = start.saturating_duration_since(now).as_nanos();
    let debit = charge::reserve(bps, bytes as u64, debt, burst.as_nanos())?;
    start.checked_add(Duration::from_nanos(u64::try_from(debit).ok()?))
}

/// One physical egress on the member's routing service. Keep debt through
/// handshake replacement, including attempts rejected by the socket.
#[derive(Clone)]
pub struct Egress {
    next: Rc<Cell<Option<Instant>>>,
    bps: NonZeroU64,
    burst: Duration,
}
impl Egress {
    pub fn new(bps: NonZeroU64, ceiling: pulsebeam_core::fabric::canonical::Budget) -> Self {
        Self {
            next: Rc::default(),
            bps,
            burst: cost(bps.get(), ceiling.bytes().saturating_add(48)).saturating_mul(2),
        }
    }
    // Permit one scheduled compound beyond the media burst. While that
    // debt drains neither media nor another report can take its place.
    pub(super) fn ready(&self, now: Instant) -> Instant {
        self.next
            .get()
            .and_then(|next| next.checked_sub(self.burst))
            .unwrap_or(now)
            .max(now)
    }
    fn finish(&self, now: Instant, bytes: usize) -> Option<Instant> {
        self.next
            .get()
            .unwrap_or(now)
            .max(now)
            .checked_add(cost(self.bps.get(), bytes))
    }
    pub(super) fn report(&self, now: Instant, bytes: usize) -> Result<(), Error> {
        self.next
            .set(Some(self.finish(now, bytes).ok_or(Error::Exhausted)?));
        Ok(())
    }
    fn media(&self, now: Instant, bytes: usize) -> Result<(), Pressure> {
        let next = reserve_media(now, self.next.get(), self.bps.get(), bytes, self.burst)
            .ok_or(Pressure::Pacing)?;
        self.next.set(Some(next));
        Ok(())
    }
}

// Time debt permits two full datagrams back to back, not an idle-time burst.
#[derive(Default)]
struct Pacer {
    next: Option<Instant>,
}
impl Pacer {
    fn reserve(&self, now: Instant, bps: u64, bytes: usize, mtu: usize) -> Option<Instant> {
        reserve_media(now, self.next, bps, bytes, cost(bps, mtu).saturating_mul(2))
    }
}

#[test]
fn zero_rate_cannot_borrow_a_burst_and_fractional_debt_rounds_up() {
    let start = Instant::now();
    let pacer = Pacer::default();
    assert!(pacer.reserve(start, 0, 1, 1).is_none());
    let first = pacer.reserve(start, 3_000_000_000, 1, 1).unwrap();
    assert_eq!(first.duration_since(start), Duration::from_nanos(3));
    let second = Pacer { next: Some(first) }
        .reserve(start, 3_000_000_000, 1, 1)
        .unwrap();
    assert_eq!(second.duration_since(start), Duration::from_nanos(6));
    let full = Pacer { next: Some(second) };
    assert!(
        full.reserve(start + Duration::from_nanos(2), 3_000_000_000, 1, 1)
            .is_none()
    );
    assert!(full.reserve(first, 3_000_000_000, 1, 1).is_some());
}

struct Sample {
    first: Instant,
    attempts: u32,
    covered: u32,
    lost: u32,
    marked: bool,
}

#[derive(Default)]
struct Flow {
    recent: VecDeque<Instant>,
    pacer: Pacer,
    sample: Option<Sample>,
    reductions: u32,
    consecutive: u32,
    since: Option<Instant>,
    pressure: Option<Pressure>,
}

const STOP: u32 = 3;
impl Flow {
    fn advance(&mut self, at: Instant, interval: Duration) {
        let Some(s) = &self.sample else { return };
        if at.saturating_duration_since(s.first) < interval {
            return;
        }
        // At least 80% must be covered. Unreported positions never count
        // as loss or delivery. Only full, clean coverage earns recovery.
        if s.covered.saturating_mul(5) < s.attempts.saturating_mul(4)
            || s.lost.saturating_mul(10) >= s.covered
            || s.marked
        {
            self.reductions = self.reductions.saturating_add(1).min(STOP);
            self.since.get_or_insert(s.first);
            self.consecutive = self.consecutive.saturating_add(1);
        } else if self.consecutive < STOP {
            self.since = None;
            self.consecutive = 0;
            if s.covered == s.attempts && s.lost == 0 {
                self.reductions = self.reductions.saturating_sub(1);
            }
        }
        self.sample = None;
    }
    fn observe(&mut self, interval: Duration, sent: Instant, received: Option<bool>, marked: bool) {
        self.advance(sent, interval);
        let s = self.sample.get_or_insert(Sample {
            first: sent,
            attempts: 0,
            covered: 0,
            lost: 0,
            marked: false,
        });
        s.attempts = s.attempts.saturating_add(1);
        s.covered = s.covered.saturating_add(u32::from(received.is_some()));
        s.lost = s.lost.saturating_add(u32::from(received == Some(false)));
        s.marked |= marked;
    }
}

pub(super) struct Governor {
    flows: BTreeMap<u32, Flow>,
    path: Pacer,
    pub(super) egress: Egress,
    policy: Reporting,
    pub(super) headers: usize,
    mtu: usize,
}
impl Governor {
    pub(super) fn new(
        policy: Reporting,
        ceiling: pulsebeam_core::fabric::canonical::Budget,
        ipv6: bool,
    ) -> Self {
        let headers = if ipv6 { 48 } else { 28 };
        Self {
            policy,
            headers,
            mtu: ceiling.bytes().saturating_add(headers),
            flows: BTreeMap::new(),
            path: Pacer::default(),
            egress: Egress::new(policy.session_bps, ceiling),
        }
    }
    pub(super) fn retire(&mut self, id: u32) {
        self.flows.remove(&id);
    }
    pub(super) fn observe(&mut self, id: u32, sent: Instant, received: Option<bool>, marked: bool) {
        if let Some(flow) = self.flows.get_mut(&id) {
            flow.observe(self.policy.interval, sent, received, marked);
        }
    }
    pub(super) fn reserve(
        &mut self,
        now: Instant,
        id: u32,
        protected: usize,
        positions: usize,
    ) -> Result<(), Pressure> {
        let flow = self.flows.entry(id).or_default();
        if positions == 0 {
            return Err(Pressure::Reporter);
        }
        while flow
            .recent
            .front()
            .is_some_and(|&t| now.saturating_duration_since(t) >= self.policy.interval)
        {
            flow.recent.pop_front();
        }
        let divisor = 1usize.checked_shl(flow.reductions).unwrap_or(usize::MAX);
        if flow.recent.len() >= positions.div_ceil(divisor) {
            return Err(if flow.reductions == 0 {
                Pressure::Reporter
            } else {
                Pressure::Backoff
            });
        }
        let bytes = protected.saturating_add(self.headers);
        let rate = self.policy.session_bps.get();
        let media = rate.saturating_sub(rate.div_ceil(20));
        let path = self
            .path
            .reserve(now, media, bytes, self.mtu)
            .ok_or(Pressure::Pacing)?;
        let source = flow
            .pacer
            .reserve(
                now,
                media.checked_shr(flow.reductions).unwrap_or(0),
                bytes,
                self.mtu,
            )
            .ok_or(Pressure::Backoff)?;
        self.egress.media(now, bytes)?;
        flow.recent.push_back(now);
        flow.pacer.next = Some(source);
        self.path.next = Some(path);
        Ok(())
    }
}

impl Association {
    pub fn with_egress(mut self, egress: Egress) -> Self {
        self.history.governor.egress = egress;
        self
    }

    pub(super) fn reserve_media(
        &mut self,
        now: Instant,
        id: u32,
        bytes: usize,
    ) -> Result<(), Pressure> {
        self.history.expire(now);
        let positions = self.feedback_capacity();
        let halted = self.stopped(now, id);
        let governor = &mut self.history.governor;
        let result = if halted {
            Err(Pressure::Stopped)
        } else {
            governor.reserve(now, id, bytes, positions)
        };
        if let Some(flow) = governor.flows.get_mut(&id) {
            flow.pressure = result.err();
        }
        result
    }
    /// Last scheduling refusal for a live local source, cleared on admission.
    pub fn pressure(&self, id: u32) -> Option<Pressure> {
        self.history.governor.flows.get(&id)?.pressure
    }
    /// Only transient path debt permits deferring an uncommitted primary.
    /// Recheck admission on wake: reports and sibling sessions also spend it.
    pub fn pacing_resume(&self, id: u32) -> Option<Instant> {
        let governor = &self.history.governor;
        if self.pressure(id) != Some(Pressure::Pacing) {
            return None;
        }
        governor.path.next.max(governor.egress.next.get())
    }

    pub(super) fn stopped(&mut self, now: Instant, id: u32) -> bool {
        if self.halted(now, id) {
            return true;
        }
        let governor = &mut self.history.governor;
        let Some(flow) = governor.flows.get_mut(&id) else {
            return false;
        };
        if let Some(mature) = now.checked_sub(governor.policy.max_age) {
            flow.advance(mature, governor.policy.interval);
        }
        if flow.consecutive >= STOP {
            if let Some(sender) = self.senders.get_mut(&id) {
                sender.breaker.trip = Some(super::Trip::Feedback);
                let hold = now
                    .saturating_duration_since(flow.since.unwrap_or(now))
                    .max(governor.policy.interval.saturating_mul(STOP));
                self.stops.insert(id, (super::Trip::Feedback, hold));
            }
            return true;
        }
        false
    }
    pub fn submit_primary(
        &mut self,
        now: Instant,
        primary: u32,
        packet: Original<'_>,
    ) -> Result<Option<Datagram>, Error> {
        let bytes = self
            .limits
            .packet_budget
            .packet_len(packet, false)
            .map_err(|_| Error::Binding)?;
        if self.role.owns(primary)
            || self
                .bindings
                .get(&primary)
                .is_none_or(|binding| binding.profile != packet.profile)
        {
            return Err(Error::Binding);
        }
        if self.reserve_media(now, primary, bytes).is_err() {
            return Ok(None);
        }
        self.seal_primary(now, primary, packet).map(Some)
    }
}
