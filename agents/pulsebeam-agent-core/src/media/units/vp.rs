//! VP8 partitions and VP9 spatial frames share ordered fragment admission.

use super::{
    Access, Cause, Dependency, Framing, OrderedPacket, Parts, checked_dependency, vp8, vp9,
};

pub(super) enum Descriptor {
    Vp8(vp8::Descriptor),
    Vp9(vp9::Descriptor),
}

struct Frame {
    timestamp: u32,
    dd: Option<u16>,
    partition: u8,
    parts: Parts,
}

pub(super) struct Assembly {
    frame: Option<Frame>,
    limit: usize,
}

impl Assembly {
    pub(super) fn new(limit: usize) -> Self {
        Self { frame: None, limit }
    }

    pub(super) fn unfinished(&self) -> Option<(u32, u64)> {
        self.frame
            .as_ref()
            .map(|f| (f.timestamp, f.parts.first_sequence))
    }

    pub(super) fn lose(&mut self) {
        self.frame = None;
    }

    pub(super) fn push(
        &mut self,
        packet: &OrderedPacket<'_>,
        dependency: Dependency,
        parsed: Option<(Descriptor, &[u8])>,
    ) -> Result<Option<Parts>, (Cause, u64)> {
        // A refused continuation must not leave any part of the unit live.
        let previous = self.frame.take();
        let first = previous
            .as_ref()
            .map_or(packet.sequence, |f| f.parts.first_sequence);
        let invalid = (Cause::MissingBoundary, first);
        let (descriptor, bytes) = parsed.ok_or((Cause::InvalidFraming, first))?;
        let (start, end, spatial, temporal) = match &descriptor {
            Descriptor::Vp8(d) => (
                d.starts_frame(),
                packet.marker,
                0,
                d.temporal.map(|layer| layer.id),
            ),
            Descriptor::Vp9(d) => (
                d.frame_start,
                d.frame_end,
                d.layer.map_or(0, |layer| layer.spatial_id),
                d.layer.map(|layer| layer.temporal_id),
            ),
        };
        if start != previous.is_none() || (packet.marker && !end) {
            return Err(invalid);
        }
        let dd = checked_dependency(&dependency, start, end, spatial, temporal)
            .map_err(|cause| (cause, first))?;
        let partition_start = matches!(&descriptor, Descriptor::Vp8(d) if d.partition_start);
        let mut frame = if let Some(mut frame) = previous {
            if frame.timestamp != packet.timestamp || frame.dd != dd {
                return Err(invalid);
            }
            match (&mut frame.parts.framing, descriptor) {
                (
                    Framing::Vp8 {
                        descriptor: initial,
                        ..
                    },
                    Descriptor::Vp8(d),
                ) => {
                    if initial
                        .picture_id
                        .zip(d.picture_id)
                        .is_some_and(|(a, b)| a != b)
                        || (d.partition_start && d.partition_id <= frame.partition)
                        || (!d.partition_start && d.partition_id != frame.partition)
                    {
                        return Err(invalid);
                    }
                    frame.partition = d.partition_id;
                }
                (
                    Framing::Vp9 {
                        descriptor: initial,
                        ..
                    },
                    Descriptor::Vp9(d),
                ) if initial.picture_id == d.picture_id
                    && initial.predicted == d.predicted
                    && initial.layer == d.layer
                    && initial.references == d.references => {}
                _ => return Err(invalid),
            }
            frame
        } else {
            let framing = match descriptor {
                Descriptor::Vp8(descriptor) => Framing::Vp8 {
                    descriptor,
                    partitions: Vec::new(),
                },
                Descriptor::Vp9(descriptor) => Framing::Vp9 {
                    descriptor,
                    end_of_picture: false,
                },
            };
            Frame {
                timestamp: packet.timestamp,
                dd,
                partition: 0,
                parts: Parts {
                    first_sequence: first,
                    arrived_at: packet.arrived_at,
                    dependency,
                    access: Access::DependentVideo,
                    framing,
                    data: Vec::new(),
                },
            }
        };
        let parts = &mut frame.parts;
        let begin = parts.data.len();
        if bytes.len() > self.limit.saturating_sub(begin) {
            return Err((Cause::UnitLimit, first));
        }
        parts.data.extend_from_slice(bytes);
        parts.arrived_at = parts.arrived_at.min(packet.arrived_at);
        if let Framing::Vp8 { partitions, .. } = &mut parts.framing {
            if partition_start {
                partitions.push(begin..parts.data.len());
            } else {
                partitions.last_mut().ok_or(invalid)?.end = parts.data.len();
            }
        }
        if !end {
            self.frame = Some(frame);
            return Ok(None);
        }
        match &mut parts.framing {
            Framing::Vp8 { .. } => match parts.data.as_slice() {
                [tag, _, _, ..] if tag & 1 != 0 => {}
                [_, _, _, 0x9d, 0x01, 0x2a, _, _, _, _, ..] => {
                    parts.access = Access::IndependentVideo;
                }
                _ => return Err((Cause::InvalidFraming, first)),
            },
            Framing::Vp9 {
                descriptor,
                end_of_picture,
            } => {
                if !descriptor.predicted
                    && !descriptor.layer.is_some_and(|l| l.depends_on_lower_spatial)
                {
                    parts.access = Access::IndependentVideo;
                }
                descriptor.frame_end = true;
                *end_of_picture = packet.marker;
            }
            _ => return Err(invalid),
        }
        Ok(Some(frame.parts))
    }
}
