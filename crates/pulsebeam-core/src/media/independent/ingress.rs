//! Appendix D ingress after authentication, negotiated RTX decapsulation and padding validation.
use super::{Anchor, Budget, Bytes, Codec, Committed, Configuration, Publisher, Rejection, Unit};
use crate::{
    fabric::{
        OwnedPacket,
        media_source::{
            self, Admission, Anchors, Limits, MediaCopy, MediaIdentity, Position, Rejected,
        },
    },
    media::PacketBudget,
    rtp_window::{Pending, Usage},
};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

/// RTX carries the original sequence, never the repair stream's SRTP index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Transmission {
    Padding(u64),
    Primary(u64),
    Repair(u16),
}

pub struct Received<'a> {
    pub transmission: Transmission,
    pub timestamp: u32,
    pub marker: bool,
    pub payload: &'a [u8],
    pub arrival: Instant,
    pub expires: Instant,
}

enum Content {
    Padding,
    Media {
        sample: i64,
        marker: bool,
        payload: Bytes,
    },
}

struct Input {
    sequence: u64,
    content: Content,
    arrival: Instant,
    expires: Instant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refused {
    Stale,
    Expired,
    Capacity,
    InvalidPicture,
    Source(Rejected),
    Publication(Rejection),
}

/// A verified input SR on the shared source clock. Expiry is absolute, not
/// relative to when a pair is formed or a paused encoding resumes.
#[derive(Clone, Copy, Debug)]
pub struct Report {
    pub anchor: Anchor,
    pub expires: Instant,
}

impl Report {
    fn checked(self, prior: Option<Self>, now: Instant) -> Result<Self, Rejection> {
        let mut report = self;
        if let Some(old) = prior {
            if old.anchor == self.anchor {
                report.expires = old.expires.min(self.expires);
            } else if self.anchor.nanos <= old.anchor.nanos || self.anchor.rtp <= old.anchor.rtp {
                return Err(Rejection::InvalidTime);
            }
        }
        if report.expires <= now {
            return Err(Rejection::AwaitAlignment);
        }
        Ok(report)
    }
}

struct Partial {
    sample: i64,
    expires: Instant,
    payloads: Vec<Bytes>,
    bytes: usize,
}

impl Partial {
    fn packets(&self) -> impl Iterator<Item = (&[u8], bool)> {
        self.payloads
            .iter()
            .enumerate()
            .map(|(i, p)| (p.as_ref(), i.strict_add(1) == self.payloads.len()))
    }
}

#[derive(Clone, Copy)]
struct Alignment {
    // Slots whose sender reports support this mapping, including this slot.
    reports: u8,
    until: Instant,
}

struct EntryScan {
    first: u64,
    sample: Option<i64>,
    // None after rejection or the first contiguous marker.
    next: Option<u64>,
}

impl EntryScan {
    fn new(first: u64) -> Self {
        Self {
            first,
            sample: None,
            next: Some(first),
        }
    }

    fn complete<'a>(
        &mut self,
        first: u64,
        mut get: impl FnMut(u64) -> Option<&'a Input>,
        starts: impl Fn(i64, &[u8]) -> bool,
    ) -> Option<(i64, u64, Instant)> {
        if first != self.first {
            if first.checked_add(1) != Some(self.first)
                || !matches!(get(first)?.content, Content::Padding)
            {
                self.next = Some(first);
                self.sample = None;
            }
            self.first = first;
        }
        loop {
            let position = self.next?;
            let packet = get(position)?;
            if let Content::Media {
                marker,
                sample,
                payload,
            } = &packet.content
            {
                // Marker-first reordering must not rescan a growing suffix
                // for every continuation that arrives ahead of the start.
                self.next = None;
                if let Some(start) = self.sample {
                    if start != *sample {
                        return None;
                    }
                } else {
                    if !starts(*sample, payload) {
                        return None;
                    }
                    self.sample = Some(*sample);
                }
                if *marker {
                    return Some((*sample, position, packet.expires));
                }
            }
            self.next = position.checked_add(1);
        }
    }
}

// A marker starts at most one scan. Contiguous scans stop at the next
// marker, so their ranges cannot overlap. Wake only on the missing position.
#[derive(Default)]
struct Boundaries {
    waiting: BTreeMap<u64, EntryScan>,
    ready: BTreeMap<u64, (i64, u64, Instant)>,
}

impl Boundaries {
    fn inserted(&mut self, pending: &Pending<Instant, Input>, n: u64, marked: bool) {
        let resumed = self.waiting.remove(&n);
        let new = n.checked_add(1).filter(|_| marked).map(EntryScan::new);
        for mut scan in resumed.into_iter().chain(new) {
            let first = scan.first;
            let Some(Input {
                content: Content::Media { sample: last, .. },
                ..
            }) = first.checked_sub(1).and_then(|p| pending.get(p))
            else {
                continue;
            };
            if let Some(range) = scan.complete(
                first,
                |p| pending.get(p),
                |sample, _| sample > *last && sample.abs_diff(*last) < 1 << 31,
            ) {
                self.ready.insert(first, range);
            } else if let Some(next) = scan.next {
                self.waiting.insert(next, scan);
            }
        }
    }

    fn retire(&mut self, through: u64) {
        while self
            .waiting
            .first_key_value()
            .is_some_and(|(_, s)| s.first <= through.saturating_add(1))
        {
            self.waiting.pop_first();
        }
        while self
            .ready
            .first_key_value()
            .is_some_and(|(&first, _)| first <= through.saturating_add(1))
        {
            self.ready.pop_first();
        }
    }
}

struct Source {
    identity: MediaIdentity<OwnedPacket>,
    initial: Option<u64>,
    marked: Option<i64>,
    // A second start indication cannot salvage the tail of a discarded AU.
    abandoned: Option<i64>,
    pending: Pending<Instant, Input>,
    entry_scan: Option<EntryScan>,
    boundaries: Boundaries,
    partial: Option<Partial>,
    config: Configuration,
    report: Option<(Report, Anchor)>,
    alignment: Option<Alignment>,
}

impl Source {
    fn local_report(&self, report: Report, now: Instant) -> Result<(Report, Anchor), Rejection> {
        // A sibling update can retry a cached pair after a conflicting copy
        // permanently retired one of its source identities.
        if self.identity.is_fenced() {
            return Err(Rejection::InvalidTime);
        }
        let report = report.checked(self.report.map(|(previous, _)| previous), now)?;
        // Only the first pair chooses a cycle. Re-extending later reports
        // against paused media could conceal drift by a whole cycle.
        let rtp = match self.report {
            None => self.identity.local_timestamp(report.anchor.rtp),
            Some((previous, local)) => report
                .anchor
                .rtp
                .checked_sub(previous.anchor.rtp)
                .and_then(|delta| local.rtp.checked_add(delta)),
        }
        .ok_or(Rejection::InvalidTime)?;
        Ok((
            report,
            Anchor {
                rtp,
                ..report.anchor
            },
        ))
    }

    fn usage(&self) -> Usage {
        let mut used = self.pending.usage();
        if let Some(part) = &self.partial {
            used.packets = used.packets.strict_add(part.payloads.len());
            used.bytes = used.bytes.strict_add(part.bytes);
        }
        used
    }

    fn seek_start(&mut self, codec: Codec) {
        if self.initial.is_some()
            || self.marked.is_some()
            || self.partial.is_some()
            || self.pending.usage().bytes == 0
        {
            return;
        }
        // Padding may precede an entry or sit inside a reordered picture.
        // Cross a hole only for a proven start or a tail we already know
        // to reject. Consume that tail normally so its marker can establish
        // the next contiguous boundary, even without a codec start flag.
        let start = self
            .pending
            .stored()
            .find_map(|packet| match &packet.content {
                Content::Padding => None,
                Content::Media {
                    sample, payload, ..
                } => Some((
                    packet.sequence,
                    self.abandoned == Some(*sample) || codec.starts(payload),
                )),
            });
        if let Some((sequence, true)) = start {
            self.pending.advance_to(sequence);
        }
    }

    // Only a known next position can retire padding. A cold or sparse
    // run still needs its original deadline until the gap is resolved.
    fn skip_padding(&mut self) {
        while let Some(n) = self.pending.floor()
            && matches!(
                self.pending.get(n).map(|p| &p.content),
                Some(Content::Padding)
            )
        {
            self.pending.release();
            self.boundaries.retire(n);
        }
        if self.initial.is_some() {
            self.initial = self.pending.floor();
        }
    }

    fn release_head(&mut self) -> Option<Input> {
        // Without a signaled start, seek_start must first establish a floor.
        let first = self.initial.or_else(|| self.pending.floor())?;
        if self.pending.next_position()? != first {
            return None;
        }
        let packet = self.pending.release()?;
        self.boundaries.retire(packet.sequence);
        Some(packet)
    }

    // A marked tail can locate a later entry, but cannot displace a
    // repairable prefix until the complete successor validates.
    fn entry_after_gap(
        &mut self,
        publisher: &Publisher,
        slot: u8,
        limit: usize,
        budget: PacketBudget,
    ) -> Option<(Unit, Configuration, Instant)> {
        let state = publisher.slots.get(usize::from(slot))?;
        let offset = state.publication_offset(publisher.ordinal).ok()?;
        let first = self.pending.first()?;
        let mut direct = if self.initial.is_some() || self.pending.floor().is_none() {
            // Before the first start, only a marked boundary distinguishes
            // a later picture from another fragment of the first one.
            None
        } else {
            if self.partial.is_none() && self.marked.is_none() {
                return None;
            }
            let scan = self.entry_scan.get_or_insert_with(|| EntryScan::new(first));
            scan.complete(
                first,
                |position| self.pending.get(position),
                |sample, payload| self.abandoned != Some(sample) && publisher.codec.starts(payload),
            )
            .map(|range| (first, range))
        };
        let (unit, proposed, expires, end) = loop {
            let (first, range) = direct
                .take()
                .or_else(|| self.boundaries.ready.pop_first())?;
            if self.abandoned != Some(range.0)
                && state.project(range.0, offset).is_ok()
                && let Some(entry) =
                    self.inspect_entry((publisher.codec, slot), first, range, limit, budget)
            {
                break entry;
            }
        };
        self.boundaries.retire(end);
        self.pending.discard_through(end, drop);
        self.interrupt();
        self.marked = Some(unit.sample);
        Some((unit, proposed, expires))
    }

    fn inspect_entry(
        &self,
        (codec, slot): (Codec, u8),
        first: u64,
        (sample, end, mut expires): (i64, u64, Instant),
        limit: usize,
        budget: PacketBudget,
    ) -> Option<(Unit, Configuration, Instant, u64)> {
        // A gap can hide the tail of a partial AU. A marked AU refused
        // before commit also consumes its sample, but not a prediction slot.
        if self
            .partial
            .as_ref()
            .map(|part| part.sample)
            .or(self.marked)
            .is_some_and(|last| sample <= last || sample.abs_diff(last) >= 1 << 31)
        {
            return None;
        }
        let mut proposed = Configuration::default();
        let mut fragments = Vec::new();
        for position in first..=end {
            let packet = self.pending.get(position)?;
            if let Content::Media {
                payload, marker, ..
            } = &packet.content
            {
                expires = expires.min(packet.expires);
                fragments.push((payload.as_ref(), *marker));
                if *marker {
                    break;
                }
            }
        }
        let (true, payloads) = codec.adapt(&mut proposed, fragments, None, limit, budget)? else {
            return None;
        };
        Some((
            Unit {
                slot,
                sample,
                entry: true,
                payloads,
            },
            proposed,
            expires,
            end,
        ))
    }

    fn interrupt(&mut self) {
        self.initial = None;
        if let Some(part) = self.partial.take() {
            self.abandoned = Some(part.sample);
        }
        self.marked = None;
        self.config = Configuration::default();
    }

    fn discard(&mut self, through: u64) {
        // A marker proves a boundary through contiguous verified padding,
        // never through a missing position or an unfinished media fragment.
        let mut boundary = self.marked.filter(|_| self.partial.is_none());
        let mut next = self.pending.floor();
        self.interrupt();
        self.boundaries.retire(through);
        self.pending.discard_through(through, |packet| {
            if next != Some(packet.sequence) {
                boundary = None;
            }
            if let Content::Media { sample, marker, .. } = packet.content {
                self.abandoned = Some(sample);
                boundary = marker.then_some(sample);
            }
            if packet.sequence == through {
                self.marked = boundary;
            }
            next = packet.sequence.checked_add(1);
        });
    }

    fn lose_alignment(&mut self) {
        self.alignment = None;
        if let Some(last) = self.pending.last() {
            self.discard(last);
        } else if self.partial.is_some() {
            self.interrupt();
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.partial
            .iter()
            .map(|part| part.expires)
            .chain(self.pending.deadline())
            .min()
    }
}

/// Each signaled rank reserves its own bounded AU queue and copy ledger.
/// The queue shares payloads with the ledger until either owner releases them.
pub struct Ingress {
    sources: Vec<Source>,
    capacity: Usage,
    wait: Duration,
    publisher: Publisher,
    origin: Option<u8>,
}

impl Ingress {
    pub fn new(
        codec: Codec,
        budget: Budget,
        starts: &[Option<u64>],
        mut limits: Limits,
        capacity: Usage,
        wait: Duration,
    ) -> Option<Self> {
        if !(1..=3).contains(&starts.len())
            || capacity.packets == 0
            || capacity.packets > usize::from(u16::MAX)
            || capacity.bytes == 0
            || capacity.bytes > crate::h264::MAX_ACCESS_UNIT_SIZE
            || limits.max_age.is_zero()
            || wait.is_zero()
        {
            return None;
        }
        limits.max_age = limits.max_age.min(super::SERVICE_HORIZON);
        let sources = starts
            .iter()
            .map(|&initial| {
                Some(Source {
                    identity: MediaIdentity::new(
                        codec.profile(),
                        Anchors {
                            sequence: initial,
                            timestamp: None,
                        },
                        limits,
                    )?,
                    initial,
                    marked: None,
                    abandoned: None,
                    pending: Pending::new(capacity),
                    entry_scan: None,
                    boundaries: Boundaries::default(),
                    partial: None,
                    config: Configuration::default(),
                    report: None,
                    alignment: None,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            sources,
            capacity,
            wait: wait.min(limits.max_age),
            publisher: Publisher::new(codec, budget),
            origin: None,
        })
    }

    /// The first committed entry establishes the clock even if its slot later pauses.
    pub fn origin_slot(&self) -> Option<u8> {
        self.origin
    }

    /// Only for encodings signaled to share the first slot's extended RTP origin.
    pub fn common_origin(&mut self, slot: u8) -> Result<(), Rejection> {
        let origin = self.origin.ok_or(Rejection::AwaitAlignment)?;
        let source = self
            .sources
            .get_mut(usize::from(slot))
            .ok_or(Rejection::UnknownSlot)?;
        if source.report.is_some() {
            return Err(Rejection::InvalidTime);
        }
        let reference = self
            .publisher
            .slots
            .get(usize::from(origin))
            .and_then(|state| state.last_time)
            .ok_or(Rejection::AwaitAlignment)?;
        if slot == origin {
            return Err(Rejection::InvalidTime);
        }
        if self
            .publisher
            .slots
            .get(usize::from(slot))
            .is_some_and(|state| state.offset.is_some())
        {
            return Ok(());
        }
        let local = source
            .identity
            .local_timestamp(reference)
            .ok_or(Rejection::InvalidTime)?;
        let instant = |rtp| Anchor { rtp, nanos: 0 };
        self.publisher
            .align((origin, instant(reference)), (slot, instant(local)), 0)?;
        if let Ok(anchor) = u64::try_from(local) {
            source.identity.seed_timestamp(anchor);
        }
        Ok(())
    }

    pub fn align(
        &mut self,
        now: Instant,
        reference: (u8, Report),
        candidate: (u8, Report),
        tolerance: u64,
    ) -> Result<(), Rejection> {
        let (a, ra) = reference;
        let (b, rb) = candidate;
        if a == b || Some(b) == self.origin {
            return Err(Rejection::InvalidTime);
        }
        self.expire_alignment(a, now);
        self.expire_alignment(b, now);
        let [origin, target] = self
            .sources
            .get_disjoint_mut([usize::from(a), usize::from(b)])
            .map_err(|_| Rejection::UnknownSlot)?;
        let reports = origin.alignment.map_or(1 << a, |proof| proof.reports);
        if reports & (1 << b) != 0 {
            return Err(Rejection::InvalidTime);
        }
        let (ra, local_a) = origin.local_report(ra, now)?;
        let (rb, local_b) = target.local_report(rb, now)?;
        let result = self.publisher.align((a, local_a), (b, local_b), tolerance);
        if result == Err(Rejection::AwaitAlignment) {
            return result;
        }
        origin.report = Some((ra, local_a));
        target.report = Some((rb, local_b));
        if let Err(error) = result {
            target.lose_alignment();
            self.withdraw_alignment(b);
            return Err(error);
        }
        if let Ok(anchor) = u64::try_from(local_b.rtp) {
            target.identity.seed_timestamp(anchor);
        }
        let until = ra.expires.min(rb.expires);
        let until = origin
            .alignment
            .map_or(until, |proof| proof.until.min(until));
        target.alignment = Some(Alignment {
            reports: reports | (1 << b),
            until,
        });
        // A shorter proof constrains dependents. Renewal needs their own pair.
        for source in &mut self.sources {
            if let Some(proof) = &mut source.alignment
                && proof.reports & (1 << b) != 0
            {
                proof.until = proof.until.min(until);
            }
        }
        Ok(())
    }

    fn expire_alignment(&mut self, slot: u8, now: Instant) -> bool {
        let index = usize::from(slot);
        let Some(source) = self.sources.get_mut(index) else {
            return false;
        };
        if source.alignment.is_none_or(|proof| now < proof.until) {
            return false;
        }
        // Each dependent has its own deadline no later than this one.
        source.lose_alignment();
        if let Some(state) = self.publisher.slots.get_mut(index) {
            state.lose_alignment();
        }
        true
    }

    /// Invalidate every mapping that relies on this slot's sender reports.
    /// Retain fixed offsets for comparison with fresh evidence.
    pub fn withdraw_alignment(&mut self, slot: u8) {
        if usize::from(slot) >= self.sources.len() {
            return;
        }
        for (source, state) in self.sources.iter_mut().zip(&mut self.publisher.slots) {
            if source
                .alignment
                .is_some_and(|proof| proof.reports & (1 << slot) != 0)
            {
                source.lose_alignment();
                state.lose_alignment();
            }
        }
    }

    /// A single local indication, cancelled by re-entry or loss of the binding.
    pub fn take_picture_loss(&mut self, slot: u8) -> bool {
        self.publisher
            .slots
            .get_mut(usize::from(slot))
            .is_some_and(|state| std::mem::take(&mut state.picture_loss))
    }

    pub fn usage(&self, slot: u8) -> Option<Usage> {
        self.sources.get(usize::from(slot)).map(Source::usage)
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.sources
            .iter()
            .flat_map(|source| [source.deadline(), source.alignment.map(|proof| proof.until)])
            .flatten()
            .min()
    }

    /// A production pause abandons buffered pictures, not numbering or alignment.
    pub fn pause(&mut self, slot: u8) {
        if let Some(source) = self.sources.get_mut(usize::from(slot)) {
            if let Some(last) = source.pending.last() {
                source.discard(last);
            }
            source.interrupt();
            if let Some(state) = self.publisher.slots.get_mut(usize::from(slot)) {
                state.reset_prediction();
            }
        }
    }

    /// Suppression or conflicting copies abandon all affected input.
    pub fn interrupt(&mut self, slot: u8, through: u64) {
        if let Some(source) = self.sources.get_mut(usize::from(slot)) {
            source.discard(through);
            self.publisher.interrupt(slot);
        }
    }

    pub fn admit(&mut self, slot: u8, now: Instant, input: Received<'_>) -> Result<(), Refused> {
        let source = self
            .sources
            .get_mut(usize::from(slot))
            .ok_or(Refused::Publication(Rejection::UnknownSlot))?;
        let position = match input.transmission {
            Transmission::Repair(osn) => Position::LowSequence(osn),
            Transmission::Primary(index) | Transmission::Padding(index) => {
                Position::AuthenticatedPrimary(index)
            }
        };
        // Copy evidence outlives the AU queue. Bound each retained image separately.
        if input.payload.len() > usize::from(crate::fabric::MAX_UDP_PAYLOAD_BYTES) {
            return Err(Refused::Capacity);
        }
        let copy = match input.transmission {
            Transmission::Padding(_) if input.payload.is_empty() => {
                media_source::Input::PrimaryPadding
            }
            Transmission::Padding(_) => return Err(Refused::InvalidPicture),
            _ => media_source::Input::Media(MediaCopy {
                target_count: None,
                is_repair: matches!(input.transmission, Transmission::Repair(_)),
                marker: input.marker,
                timestamp: input.timestamp,
                payload: input.payload,
                extensions: &[],
                extension_width: None,
            }),
        };
        let result = source.identity.admit_with(
            now,
            input.arrival,
            position,
            copy,
            |_, packet| packet,
            |packet| packet,
        );
        let (sequence, content) = match result {
            Ok(Admission::Padding {
                sequence,
                first: true,
                ..
            }) => (sequence, Content::Padding),
            Ok(Admission::Media {
                sequence,
                packet,
                first: true,
                ..
            }) => {
                // Like a sender report, reordered media can precede local zero.
                let sample = source
                    .identity
                    .local_timestamp(i64::from(packet.header().timestamp))
                    .ok_or(Refused::Publication(Rejection::InvalidTime))?;
                (
                    sequence,
                    Content::Media {
                        sample,
                        marker: packet.header().marker,
                        payload: packet.shared_payload(),
                    },
                )
            }
            Ok(_) => return Err(Refused::Stale),
            Err(error) => {
                if source.identity.is_fenced() {
                    source.lose_alignment();
                    self.withdraw_alignment(slot);
                    if let Some(state) = self.publisher.slots.get_mut(usize::from(slot)) {
                        state.reset_prediction();
                    }
                }
                return Err(Refused::Source(error));
            }
        };
        self.push(
            slot,
            now,
            Input {
                sequence,
                content,
                arrival: input.arrival,
                expires: input.expires,
            },
        )
    }

    fn push(&mut self, slot: u8, now: Instant, mut packet: Input) -> Result<(), Refused> {
        self.expire_alignment(slot, now);
        let source = self
            .sources
            .get_mut(usize::from(slot))
            .ok_or(Refused::Publication(Rejection::UnknownSlot))?;
        let n = packet.sequence;
        if packet.arrival > now
            || source.pending.exhausted()
            || source
                .pending
                .floor()
                .or(source.initial)
                .is_some_and(|floor| n < floor)
            || source.pending.contains(n)
        {
            return Err(Refused::Stale);
        }
        let size = match &packet.content {
            Content::Media { payload, .. } => payload.len(),
            Content::Padding => 0,
        };
        packet.expires = packet.expires.min(
            packet
                .arrival
                .checked_add(self.wait)
                .ok_or(Refused::Expired)?,
        );
        let room = self.capacity.remaining(source.usage());
        let reason = if now >= packet.expires {
            Refused::Expired
        } else if let Content::Media {
            marker, payload, ..
        } = &packet.content
            && (payload.is_empty()
                || (matches!(self.publisher.codec, Codec::H264(_))
                    && *marker
                    && !crate::h264::valid_mode_one_packet(payload, true)))
        {
            Refused::InvalidPicture
        } else if matches!(packet.content, Content::Padding)
            && source.pending.floor().or(source.initial) == Some(n)
            && source.deadline().is_none_or(|due| now < due)
        {
            source.pending.discard_through(n, drop);
            source.boundaries.retire(n);
            source.skip_padding();
            return Ok(());
        } else if room.packets == 0 || size > room.bytes {
            Refused::Capacity
        } else {
            let marked = matches!(packet.content, Content::Media { marker: true, .. });
            source
                .pending
                .insert(n, packet.expires, size, packet, room)
                .map_err(|_| Refused::Capacity)?;
            source.boundaries.inserted(
                &source.pending,
                n,
                marked && source.pending.floor() != Some(n),
            );
            return Ok(());
        };
        self.interrupt(slot, n);
        if let Content::Media { sample, .. } = packet.content
            && let Some(source) = self.sources.get_mut(usize::from(slot))
        {
            source.abandoned = Some(sample);
        }
        Err(reason)
    }

    /// Drain after admission and on the earliest deadline. Never waits on another slot.
    pub fn poll(&mut self, slot: u8, now: Instant) -> Result<Option<Committed>, Refused> {
        Ok(self
            .poll_reserved(slot, now, |_, _| Some(()))?
            .map(|(unit, ())| unit))
    }

    /// Reserve the complete serialized range before issuing N or a frame number.
    /// A failed preflight drops the reservation. A refused queue breaks only
    /// this slot's prediction chain, like any other suppressed input AU.
    pub fn poll_reserved<R>(
        &mut self,
        slot: u8,
        now: Instant,
        reserve: impl FnOnce(usize, Instant) -> Option<R>,
    ) -> Result<Option<(Committed, R)>, Refused> {
        if self.expire_alignment(slot, now) {
            return Err(Refused::Publication(Rejection::AwaitAlignment));
        }
        let source = self
            .sources
            .get_mut(usize::from(slot))
            .ok_or(Refused::Publication(Rejection::UnknownSlot))?;
        if source.deadline().is_some_and(|deadline| now >= deadline) {
            self.publisher.interrupt(slot);
            if source
                .partial
                .as_ref()
                .is_some_and(|part| now >= part.expires)
            {
                source.interrupt();
            }
            while let Some((_, position)) = source
                .pending
                .first_expiry()
                .filter(|(time, _)| now >= *time)
            {
                source.discard(position);
            }
            return Err(Refused::Expired);
        }
        source.seek_start(self.publisher.codec);
        // An expired mapping retains its fixed offset for drift checks, not
        // release. Wait for initial or renewed proof on the same AU deadline.
        if self.origin.is_some()
            && self
                .publisher
                .slots
                .get(usize::from(slot))
                .is_some_and(|state| state.offset.is_none() || state.needs_alignment)
            && source.pending.head().is_some()
        {
            return Err(Refused::Publication(Rejection::AwaitAlignment));
        }
        let budget = PacketBudget::new(self.publisher.budget.bytes().strict_sub(50))
            .ok_or(Refused::Capacity)?;
        let (unit, proposed, expires) = loop {
            let Some(packet) = source.release_head() else {
                let Some(entry) =
                    source.entry_after_gap(&self.publisher, slot, self.capacity.bytes, budget)
                else {
                    return Ok(None);
                };
                self.publisher.interrupt(slot);
                break entry;
            };
            let Content::Media {
                sample,
                marker,
                payload,
            } = packet.content
            else {
                if source.initial.is_some() {
                    source.initial = source.pending.floor();
                }
                continue;
            };
            if source
                .partial
                .as_ref()
                .is_some_and(|part| part.sample != sample)
            {
                self.publisher.interrupt(slot);
                source.interrupt();
            }
            if source.partial.is_none() {
                let known = source.initial.take().is_some()
                    || source.marked.is_some_and(|last| last != sample);
                if source.marked == Some(sample)
                    || source.abandoned == Some(sample)
                    || (!known && !self.publisher.codec.starts(&payload))
                {
                    self.publisher.interrupt(slot);
                    source.interrupt();
                    source.abandoned = Some(sample);
                    source.marked = marker.then_some(sample);
                    return Err(Refused::InvalidPicture);
                }
            }
            let part = source.partial.get_or_insert_with(|| Partial {
                sample,
                expires: packet.expires,
                payloads: Vec::new(),
                bytes: 0,
            });
            part.expires = part.expires.min(packet.expires);
            part.bytes = part.bytes.strict_add(payload.len());
            part.payloads.push(payload);
            if !marker {
                continue;
            }
            let picture = source.partial.take().ok_or(Refused::InvalidPicture)?;
            source.marked = Some(sample);
            let mut proposed = source.config;
            let Some((entry, payloads)) = self.publisher.codec.adapt(
                &mut proposed,
                picture.packets(),
                None,
                self.capacity.bytes,
                budget,
            ) else {
                self.publisher.interrupt(slot);
                return Err(Refused::InvalidPicture);
            };
            break (
                Unit {
                    slot,
                    sample,
                    entry,
                    payloads,
                },
                proposed,
                picture.expires,
            );
        };
        source.skip_padding();
        let Some(reservation) = reserve(unit.payloads.len(), expires) else {
            self.publisher.interrupt(slot);
            return Err(Refused::Capacity);
        };
        let committed = self.publisher.commit(unit).map_err(Refused::Publication)?;
        self.origin.get_or_insert(slot);
        source.abandoned = None;
        source.config = proposed;
        Ok(Some((committed, reservation)))
    }
}

#[cfg(test)]
mod tests;
