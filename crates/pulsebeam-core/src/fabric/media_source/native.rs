use std::time::Instant;

use super::{Extension, ExtensionKind, Header, OwnedPacket, Profile, Rejected, WireError};
use crate::fabric::canonical::{Budget, Dependencies, Position, Repair, Sizes};

/// One normalized producer, not an RTP adapter. Existing RTP positions belong
/// to `MediaIdentity` and must never be compacted by this allocator.
pub struct NativeSource {
    profile: Profile,
    next: Option<Position>,
    targets: Option<u8>,
    budget: Budget,
    repair: Repair,
    clock: Option<DatagramClock>,
}

struct DatagramClock {
    epoch: Instant,
    last: Instant,
    offset: u32,
}

impl NativeSource {
    pub fn media(
        profile: Profile,
        first: Position,
        budget: Budget,
        repair: Repair,
    ) -> Result<Self, WireError> {
        profile.payload_types()?;
        if profile == Profile::Opaque {
            return Err(WireError::PayloadType);
        }
        Ok(Self {
            profile,
            next: Some(first),
            targets: None,
            budget,
            repair,
            clock: None,
        })
    }

    /// Supply a fresh random RTP offset for each publication.
    pub fn datagrams(
        first: Position,
        budget: Budget,
        repair: Repair,
        epoch: Instant,
        offset: u32,
    ) -> Self {
        Self {
            profile: Profile::Opaque,
            next: Some(first),
            targets: None,
            budget,
            repair,
            clock: Some(DatagramClock {
                epoch,
                last: epoch,
                offset,
            }),
        }
    }

    pub fn admit_media(
        &mut self,
        timestamp: u32,
        marker: bool,
        dd: Dependencies<'_>,
        payload: bytes::Bytes,
    ) -> Result<(OwnedPacket, Sizes), Rejected> {
        if self.clock.is_some() {
            return Err(Rejected::Wire(WireError::PayloadType));
        }
        self.admit(timestamp, marker, dd, payload)
    }

    pub fn admit_datagram(
        &mut self,
        now: Instant,
        dd: Dependencies<'_>,
        payload: bytes::Bytes,
    ) -> Result<(OwnedPacket, Sizes), Rejected> {
        let clock = self
            .clock
            .as_ref()
            .ok_or(Rejected::Wire(WireError::PayloadType))?;
        if now < clock.last {
            return Err(Rejected::Stale);
        }
        if dd.bytes().first().is_some_and(|flags| flags & 0xc0 != 0xc0) {
            return Err(Rejected::Wire(WireError::ExtensionValue));
        }
        let elapsed = now.duration_since(clock.epoch);
        let ticks = elapsed.as_nanos().strict_mul(9) / 100_000;
        let [.., a, b, c, d] = ticks.to_be_bytes();
        let timestamp = clock.offset.wrapping_add(u32::from_be_bytes([a, b, c, d]));
        let admitted = self.admit(timestamp, true, dd, payload)?;
        if let Some(clock) = &mut self.clock {
            clock.last = now;
        }
        Ok(admitted)
    }

    fn admit(
        &mut self,
        timestamp: u32,
        marker: bool,
        dd: Dependencies<'_>,
        payload: bytes::Bytes,
    ) -> Result<(OwnedPacket, Sizes), Rejected> {
        let position = self.next.ok_or(Rejected::Fenced)?;
        if dd.count() != 0 && self.targets.is_some_and(|count| count != dd.count()) {
            return Err(Rejected::Conflict);
        }
        let sizes = self
            .budget
            .admit(dd, payload.len(), self.repair)
            .map_err(Rejected::Wire)?;
        let descriptor = (dd.count() != 0).then_some(Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value: dd.bytes(),
        });
        let packet = OwnedPacket::new(
            Header {
                profile: self.profile,
                position,
                marker,
                timestamp,
            },
            descriptor.as_slice(),
            payload,
        )
        .and_then(|packet| packet.with_target_count(dd.count()))
        .map_err(Rejected::Wire)?;
        if descriptor.is_some() {
            self.targets = Some(dd.count());
        }
        self.next = Position::new(position.get().strict_add(1));
        Ok((packet, sizes))
    }
}
