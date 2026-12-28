//! Optional assembly after ordered release. One source, one picture in flight.

use std::time::Duration;

use pulsebeam_core::{
    dd::{DependencyDescriptor, DependencyDescriptorReader, MAX_SPATIAL_IDS},
    rtp_serial::extend_u16,
};

use crate::jitter::{ArrivalTime, Input, Usage};

#[derive(Debug)]
pub struct Frame<P> {
    /// Encoder facts on the first packet, including any context update.
    pub start: DependencyDescriptor,
    pub fragments: Vec<P>,
}

#[derive(Debug)]
pub struct Picture<P> {
    pub timestamp: u32,
    pub first: u64,
    pub last: u64,
    pub frames: Vec<Frame<P>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Discontinuity {
    Retired,
    Clock,
    Gap,
    Conflict,
    Capacity,
    Expired,
}

struct Partial<P, T> {
    picture: Picture<P>,
    remaining: Usage,
    deadline: T,
    ended: bool,
}

/// Feed ordered payloads (for example shared byte slices) and the corresponding
/// wire DD. A marker can close a picture only at a proved spatial frame end.
/// Replacing the installation requires a fresh assembler.
pub struct Assembler<S, P, T = Duration> {
    source: S,
    capacity: Usage,
    lifetime: Duration,
    reader: DependencyDescriptorReader,
    clock: Option<T>,
    position: Option<u64>,
    frame: Option<u64>,
    partial: Option<Partial<P, T>>,
}

impl<S: Eq, P: AsRef<[u8]>, T: ArrivalTime> Assembler<S, P, T> {
    pub fn new(source: S, capacity: Usage, lifetime: Duration) -> Self {
        Self {
            source,
            capacity,
            lifetime,
            reader: DependencyDescriptorReader::new(),
            clock: None,
            position: None,
            frame: None,
            partial: None,
        }
    }

    pub fn deadline(&self) -> Option<T> {
        self.partial.as_ref().map(|p| p.deadline)
    }

    /// Invalidate context even when an entire template update may be missing.
    pub fn gap(&mut self, missing: std::ops::Range<u64>) -> Discontinuity {
        if !missing.is_empty() && self.position.is_none_or(|p| p < missing.end) {
            self.position = missing.end.checked_sub(1);
            self.discard();
        }
        Discontinuity::Gap
    }

    /// The ordered owner has settled the previous unit, including any
    /// skipped suffix. A fresh start must supply its own DD structure.
    pub(crate) fn restart(&mut self) {
        self.position = None;
        self.discard();
    }

    fn discard(&mut self) {
        self.partial = None;
        self.reader.reset();
        self.frame = None;
    }

    pub fn poll(&mut self, now: T) -> Result<(), Discontinuity> {
        if self.clock.is_some_and(|previous| previous > now) {
            return Err(Discontinuity::Clock);
        }
        self.clock = Some(now);
        if self.deadline().is_some_and(|due| due <= now) {
            self.discard();
            return Err(Discontinuity::Expired);
        }
        Ok(())
    }

    pub fn push(
        &mut self,
        now: T,
        input: Input<S, P, T>,
        marker: bool,
        descriptor: &[u8],
    ) -> Result<Option<Picture<P>>, Discontinuity> {
        if input.source != self.source {
            return Err(Discontinuity::Retired);
        }
        if input.arrived_at > now {
            return Err(Discontinuity::Clock);
        }
        let deadline = self.poll(now);
        if deadline == Err(Discontinuity::Clock) {
            return Err(Discontinuity::Clock);
        }
        if self.position.is_some_and(|last| input.sequence <= last) {
            self.discard();
            return Err(Discontinuity::Gap);
        }
        let previous = self.position.replace(input.sequence);
        deadline?;
        if previous.is_some_and(|last| last.checked_add(1) != Some(input.sequence)) {
            self.discard();
            return Err(Discontinuity::Gap);
        }
        let result = self.append(now, input, marker, descriptor);
        if result.is_err() {
            self.discard();
        }
        result
    }

    fn append(
        &mut self,
        now: T,
        input: Input<S, P, T>,
        marker: bool,
        raw: &[u8],
    ) -> Result<Option<Picture<P>>, Discontinuity> {
        use Discontinuity::{Capacity, Conflict, Expired};
        let due = input
            .arrived_at
            .deadline_after(self.lifetime)
            .ok_or(Discontinuity::Clock)?;
        if due <= now {
            return Err(Expired);
        }
        let dd = self.reader.read(raw).map_err(|_| Conflict)?;
        let partial = self.partial.get_or_insert_with(|| Partial {
            picture: Picture {
                timestamp: input.timestamp,
                first: input.sequence,
                last: input.sequence,
                frames: Vec::new(),
            },
            deadline: due,
            remaining: self.capacity,
            ended: true,
        });
        let picture = &mut partial.picture;
        if picture.timestamp != input.timestamp
            || partial.ended != dd.start_of_frame
            || (marker && !dd.end_of_frame)
            || input.packet.as_ref().is_empty()
        {
            return Err(Conflict);
        }
        let remaining = &mut partial.remaining;
        remaining.packets = remaining.packets.checked_sub(1).ok_or(Capacity)?;
        remaining.bytes = remaining
            .bytes
            .checked_sub(input.retained_bytes.get().max(input.packet.as_ref().len()))
            .ok_or(Capacity)?;
        partial.deadline = partial.deadline.min(due);
        partial.ended = dd.end_of_frame;
        if dd.start_of_frame {
            let number = match self.frame {
                None => u64::from(dd.frame_number),
                Some(last) => extend_u16(dd.frame_number, last)
                    .ok()
                    .filter(|&n| n > last)
                    .ok_or(Conflict)?,
            };
            if picture.frames.len() == MAX_SPATIAL_IDS
                || picture
                    .frames
                    .last()
                    .is_some_and(|prev| prev.start.spatial_id() >= dd.spatial_id())
            {
                return Err(Conflict);
            }
            self.frame = Some(number);
            picture.frames.push(Frame {
                start: dd,
                fragments: Vec::new(),
            });
        } else {
            let start = &picture.frames.last().ok_or(Conflict)?.start;
            if dd.frame_number != start.frame_number
                || dd.template_id != start.template_id
                || dd.frame_dependencies != start.frame_dependencies
                || dd.attached_structure.is_some()
                || dd.active_decode_targets.is_some()
            {
                return Err(Conflict);
            }
        }
        picture
            .frames
            .last_mut()
            .ok_or(Conflict)?
            .fragments
            .push(input.packet);
        picture.last = input.sequence;
        Ok(if marker {
            self.partial.take().map(|p| p.picture)
        } else {
            None
        })
    }
}

#[cfg(test)]
mod tests;
