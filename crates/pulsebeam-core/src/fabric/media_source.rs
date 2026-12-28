//! Identity ledger for one authorized media source incarnation ([RFC #275 §4.1][rfc]).
//!
//! The endpoint adapter must resolve primary vs RTX, validate the endpoint
//! binding and framing, strip padding and OSN, and select qualified extensions.
//! This ledger neither grants authority nor handles branch admissions or repair.
//!
//! [rfc]: https://github.com/PulseBeamDev/pulsebeam/issues/275

use std::{
    collections::BTreeMap,
    num::NonZeroU16,
    time::{Duration, Instant},
};

use arrayvec::ArrayVec;

use crate::rtp_serial::{ExtensionError, extend_u16, extend_u32};

use self::window::{MAX_POSITIONS, PositionError, Window};
use super::{
    Extension, ExtensionKind, ExtensionWidth, FabricPacket, Header, OwnedPacket, Profile, WireError,
};

mod native;
mod window;

pub use native::NativeSource;

#[derive(Clone, Copy)]
pub struct Limits {
    /// Owner-reserved positions, at most 4096. Copy evidence retains at most
    /// one value per additional registered extension kind at each position.
    pub positions: NonZeroU16,
    /// Maximum age from authenticated ingress to this ledger, and from first
    /// admission to a competing copy. Neither limit uses RTP or NTP time.
    pub max_age: Duration,
    /// Require an advancing authenticated primary after a gap longer than this.
    pub max_idle: Duration,
}

#[derive(Default)]
pub struct Anchors {
    pub sequence: Option<u64>,
    pub timestamp: Option<u64>,
}

pub struct MediaCopy<'a> {
    /// Verified by the publisher from a structure or a fixed source mapping.
    pub target_count: Option<u8>,
    pub is_repair: bool,
    pub marker: bool,
    pub timestamp: u32,
    pub payload: &'a [u8],
    pub extensions: &'a [Extension<'a>],
    pub extension_width: Option<ExtensionWidth>,
}

pub enum Input<'a> {
    PrimaryPadding,
    Media(MediaCopy<'a>),
}

#[derive(Clone, Copy)]
pub enum Position {
    LowSequence(u16),
    /// Sequence from the current replay-protected native binding. Extend
    /// against this incarnation's anchor and enforce its forward window.
    CanonicalSequence(u32),
    AuthenticatedPrimary(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejected {
    Wire(WireError),
    Ambiguous,
    PreOrigin,
    Stale,
    Epoch,
    Conflict,
    Fenced,
}

/// A primary and any competing repair share one immutable image. Keep its
/// handle beside the copy evidence so validation cannot consult a later route.
pub struct MediaIdentity<T> {
    profile: Profile,
    target_count: Option<u8>,
    next_described: Option<u64>,
    limits: Limits,
    window: Window,
    last_progress: Option<Instant>,
    clock: Clock,
    ledger: BTreeMap<u64, Entry<T>>,
    fenced: bool,
}

struct Entry<T> {
    admitted_at: Instant,
    media: Option<(CopyEvidence, T)>,
}

struct CopyEvidence {
    source_timestamp: u32,
    primary_presence: Option<u16>,
    additional_values: Vec<(ExtensionKind, Box<[u8]>)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Admission<T> {
    Padding {
        sequence: u64,
        arrival: Instant,
        first: bool,
    },
    Media {
        sequence: u64,
        arrival: Instant,
        first: bool,
        packet: T,
    },
}

#[derive(Clone, Copy)]
enum Clock {
    Unanchored,
    Tracking(u64),
    Ambiguous,
}

impl<T: Clone> MediaIdentity<T> {
    pub const fn profile(&self) -> Profile {
        self.profile
    }

    pub fn new(profile: Profile, anchors: Anchors, limits: Limits) -> Option<Self> {
        if limits.positions.get() > MAX_POSITIONS
            || anchors
                .sequence
                .is_some_and(|n| super::canonical::Position::new(n).is_none())
        {
            return None;
        }
        Some(Self {
            profile,
            target_count: None,
            next_described: None,
            window: Window {
                high: anchors.sequence,
                resume_floor: 0,
            },
            clock: anchors.timestamp.map_or(Clock::Unanchored, Clock::Tracking),
            limits,
            last_progress: None,
            ledger: BTreeMap::new(),
            fenced: false,
        })
    }

    /// Expand a raw timestamp against the current media anchor. Ambiguity never
    /// modifies the frozen wire timestamp or blocks whole-source admission.
    pub fn extended_timestamp(&self, raw: u32) -> Option<u64> {
        match self.clock {
            Clock::Tracking(anchor) => extend_u32(raw, anchor).ok(),
            Clock::Unanchored | Clock::Ambiguous => None,
        }
    }

    /// Epoch errors can also be transient. Only a fenced source must be retired.
    pub const fn is_fenced(&self) -> bool {
        self.fenced
    }

    /// Place a verified observation on the ledger's signed clock axis.
    /// Reports and reordered media just before rollover can precede local zero.
    pub(crate) fn local_timestamp(&self, timestamp: i64) -> Option<i64> {
        let [.., a, b, c, d] = timestamp.to_be_bytes();
        let raw = u32::from_be_bytes([a, b, c, d]);
        match self.clock {
            Clock::Tracking(high) => {
                crate::rtp_serial::extend_feedback::<32>(raw, Some(i64::try_from(high).ok()?))
            }
            // Leave room for a slower encoding's first sample before zero.
            Clock::Unanchored => Some((1_i64 << 32) | i64::from(raw)),
            Clock::Ambiguous => None,
        }
    }

    /// A verified source report may precede the first media sample across rollover.
    pub(crate) fn seed_timestamp(&mut self, anchor: u64) {
        if matches!(self.clock, Clock::Unanchored) {
            self.clock = Clock::Tracking(anchor);
        }
    }

    pub fn can_replay(&self, position: u64, now: Instant) -> bool {
        !self.fenced
            && self.ledger.get(&position).is_some_and(|entry| {
                entry.media.is_some()
                    && now.saturating_duration_since(entry.admitted_at) < self.limits.max_age
            })
    }

    pub fn oldest(&self) -> u64 {
        self.window.oldest(u64::from(self.limits.positions.get()))
    }

    /// Freeze once after validation. Only a first copy advances the source
    /// clock; a retry checks the original but cannot change its arrival.
    pub fn admit_with(
        &mut self,
        now: Instant,
        arrival: Instant,
        position: Position,
        input: Input<'_>,
        freeze: impl FnOnce(u64, OwnedPacket) -> T,
        image: impl FnOnce(&T) -> &OwnedPacket,
    ) -> Result<Admission<T>, Rejected> {
        if self.fenced {
            return Err(Rejected::Fenced);
        }
        if now
            .checked_duration_since(arrival)
            .is_none_or(|age| age > self.limits.max_age)
        {
            return Err(Rejected::Stale);
        }
        let idle = self
            .last_progress
            .is_some_and(|last| now.saturating_duration_since(last) > self.limits.max_idle);
        let sequence = match position {
            Position::AuthenticatedPrimary(sequence) if !matches!(&input, Input::Media(copy) if copy.is_repair) => {
                sequence
            }
            // An RTX OSN is not a replay-checked primary index. Without an
            // anchor it could name a different cycle of this same source.
            Position::LowSequence(_)
                if self.window.high.is_none()
                    && matches!(&input, Input::Media(copy) if copy.is_repair) =>
            {
                return Err(Rejected::PreOrigin);
            }
            Position::LowSequence(low) if !idle => self
                .window
                .high
                .map_or_else(|| Ok(u64::from(low)), |high| extend_u16(low, high))
                .map_err(serial_rejection)?,
            Position::CanonicalSequence(raw)
                if !idle || matches!(&input, Input::Media(copy) if !copy.is_repair) =>
            {
                self.window
                    .high
                    .map_or_else(|| Ok(u64::from(raw)), |high| extend_u32(raw, high))
                    .map_err(serial_rejection)?
            }
            Position::AuthenticatedPrimary(_)
            | Position::LowSequence(_)
            | Position::CanonicalSequence(_) => {
                return Err(Rejected::Epoch);
            }
        };
        let Some(position) = super::canonical::Position::new(sequence) else {
            self.fenced = true;
            return Err(Rejected::Epoch);
        };
        // Only an advancing, replay-checked primary carrying media may resume
        // an idle binding. RTX's independent SRTP index proves no primary position.
        let prepared = self
            .window
            .prepare(
                u64::from(self.limits.positions.get()),
                sequence,
                idle,
                matches!(&input, Input::Media(_)),
            )
            .map_err(|reason| match reason {
                PositionError::Stale => Rejected::Stale,
                PositionError::Epoch => Rejected::Epoch,
            })?;
        // A fresh RTX arrival cannot make expired evidence authoritative again.
        let retained = self.ledger.get_mut(&sequence);
        if retained.as_ref().is_some_and(|entry| {
            now.saturating_duration_since(entry.admitted_at) > self.limits.max_age
        }) {
            return Err(Rejected::Stale);
        }
        let (packet, primary) = match input {
            Input::PrimaryPadding => (None, true),
            Input::Media(copy) => {
                let packet = FabricPacket::pack(
                    Header {
                        profile: self.profile,
                        marker: copy.marker,
                        position,
                        timestamp: copy.timestamp,
                    },
                    copy.extensions,
                    copy.payload,
                    copy.extension_width,
                )
                .map_err(Rejected::Wire)?;
                let described = copy
                    .extensions
                    .iter()
                    .any(|ext| ext.kind == ExtensionKind::DependencyDescriptor);
                // A lost source packet can hide a replacement structure. Do not
                // lend the previous mapping to an unqualified suffix across a gap.
                let continuous = self
                    .target_count
                    .filter(|_| self.next_described == Some(sequence));
                let packet = match (described, copy.target_count.or(continuous)) {
                    (true, Some(count)) => {
                        let packet = packet.with_target_count(count).map_err(Rejected::Wire)?;
                        if self.target_count.is_some_and(|previous| previous != count) {
                            self.fenced = true;
                            return Err(Rejected::Conflict);
                        }
                        packet
                    }
                    (false, _) if copy.target_count.is_some() => {
                        return Err(Rejected::Wire(WireError::ExtensionValue));
                    }
                    // Unqualified client copies remain local; they have no peer image.
                    _ => packet,
                };
                (Some(packet), !copy.is_repair)
            }
        };
        if let Some(entry) = retained {
            let accepted = match (entry.media.as_mut(), packet.as_ref()) {
                (None, None) => Some(Admission::Padding {
                    sequence,
                    arrival: entry.admitted_at,
                    first: false,
                }),
                (Some((evidence, original)), Some(copy)) => evidence
                    .observe(image(original), copy, primary)
                    .then(|| Admission::Media {
                        sequence,
                        arrival: entry.admitted_at,
                        first: false,
                        packet: original.clone(),
                    }),
                _ => None,
            };
            return accepted.ok_or_else(|| {
                self.fenced = true;
                Rejected::Conflict
            });
        }

        // Commit only after canonical validation. A padding slot stays occupied
        // even though it has no Fabric representation.
        let newer = self.window.high != prepared.high;
        if newer {
            self.next_described = match &packet {
                Some(packet) if packet.target_count != 0 => sequence.checked_add(1),
                None if self.next_described == Some(sequence) => sequence.checked_add(1),
                _ => None,
            };
            self.window = prepared;
            self.last_progress = Some(self.last_progress.map_or(arrival, |last| last.max(arrival)));
            let oldest = self.oldest();
            while self
                .ledger
                .first_key_value()
                .is_some_and(|(&key, _)| key < oldest)
            {
                self.ledger.pop_first();
            }
        }
        if let Some(packet) = &packet {
            if packet.target_count != 0 {
                self.target_count = Some(packet.target_count);
            }
            let raw = packet.header().timestamp;
            self.clock = match self.clock {
                Clock::Unanchored => Clock::Tracking(u64::from(raw)),
                Clock::Tracking(anchor) if newer => self
                    .extended_timestamp(raw)
                    .map_or(Clock::Ambiguous, |extended| {
                        Clock::Tracking(anchor.max(extended))
                    }),
                clock => clock,
            };
        }
        self.last_progress.get_or_insert(arrival);
        let media = packet.map(|packet| {
            let evidence = CopyEvidence {
                source_timestamp: packet.header().timestamp,
                primary_presence: primary.then(|| presence(packet.extensions())),
                additional_values: Vec::new(),
            };
            (evidence, freeze(sequence, packet.copy_payload()))
        });
        let admission = match &media {
            Some((_, packet)) => Admission::Media {
                sequence,
                arrival,
                first: true,
                packet: packet.clone(),
            },
            None => Admission::Padding {
                sequence,
                arrival,
                first: true,
            },
        };
        self.ledger.insert(
            sequence,
            Entry {
                admitted_at: arrival,
                media,
            },
        );
        Ok(admission)
    }
}

impl CopyEvidence {
    fn observe(
        &mut self,
        retained: &OwnedPacket,
        copy: &FabricPacket<&[u8]>,
        primary: bool,
    ) -> bool {
        let original = retained.header();
        let header = copy.header();
        if original.profile != header.profile
            || self.source_timestamp != header.timestamp
            || original.marker != header.marker
            || retained.payload() != copy.payload()
        {
            return false;
        }
        let seen = presence(copy.extensions());
        if primary
            && self
                .primary_presence
                .is_some_and(|expected| expected != seen)
        {
            return false;
        }
        let mut novel = ArrayVec::<_, 8>::new();
        for ext in copy.extensions() {
            let known = retained
                .extensions()
                .find(|old| old.kind == ext.kind)
                .map(|old| old.value)
                .or_else(|| {
                    self.additional_values
                        .iter()
                        .find(|(kind, _)| *kind == ext.kind)
                        .map(|(_, value)| value.as_ref())
                });
            match known {
                Some(value) if value != ext.value => return false,
                Some(_) => {}
                None => novel.push(ext),
            }
        }
        self.additional_values.extend(
            novel
                .into_iter()
                .map(|ext| (ext.kind, Box::from(ext.value))),
        );
        if primary {
            self.primary_presence = Some(seen);
        }
        true
    }
}

fn presence<'a>(extensions: impl Iterator<Item = Extension<'a>>) -> u16 {
    extensions.fold(0, |mask, ext| mask | (1 << ext.kind as u8))
}

fn serial_rejection(error: ExtensionError) -> Rejected {
    match error {
        ExtensionError::Ambiguous => Rejected::Ambiguous,
        ExtensionError::BeforeOrigin => Rejected::PreOrigin,
        ExtensionError::Overflow => Rejected::Epoch,
    }
}

#[cfg(test)]
mod tests;
