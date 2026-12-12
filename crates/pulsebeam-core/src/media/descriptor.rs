//! Dependency descriptors on logical RTP packets, not carrier fragments.

pub use crate::dd::{
    DdFields, DdReadError, DdWriteError, DecodeTargetIndication, DependencyDescriptor,
    DependencyDescriptorReader as Reader, FrameDependencyTemplate, RenderResolution,
    TemplateDependencyStructure, WEBRTC_URI,
};

use super::Packet;
use crate::dd::{DependencyDescriptorWriter, MAX_DD_LEN};

#[derive(Debug, PartialEq, Eq)]
pub enum WriteError {
    /// The first packet needs frame facts; continuations need an open frame
    /// with the same timestamp and the next source sequence.
    FramePosition,
    MissingReference,
    Encode(DdWriteError),
}

pub struct Encoded {
    bytes: [u8; MAX_DD_LEN],
    len: usize,
}

impl Encoded {
    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or_default()
    }
}

/// One ordered frame-number space for the lifetime of an encoded publication.
/// Encoder facts describe the packetized spatial frame, not the whole picture.
pub struct Publisher {
    codec: DependencyDescriptorWriter,
    frame: Option<DependencyDescriptor>,
    next_frame: u16,
    next_packet: Option<u32>,
    completed_frames: u16,
    picture: Option<u32>,
}

impl Publisher {
    pub fn new(first_frame: u16) -> Self {
        Self {
            codec: DependencyDescriptorWriter::new(),
            frame: None,
            next_frame: first_frame,
            next_packet: None,
            completed_frames: 0,
            picture: None,
        }
    }

    pub fn next_frame(&self) -> u16 {
        self.next_frame
    }

    /// Commit immediately. Retain the encoded bytes if the transport cannot
    /// accept them yet. Start a new publisher when abandoning a source.
    pub fn write<P>(
        &mut self,
        packet: &Packet<P>,
        facts: Option<&DependencyDescriptor>,
    ) -> Result<Encoded, WriteError> {
        self.offer(packet, facts, |_| true)?
            .ok_or(WriteError::FramePosition)
    }

    /// Offer a packet and its descriptor as one operation. Facts are required
    /// on the first packet only. Frame differences refer to already completed
    /// frames in this publication; frames may share an RTP timestamp.
    pub fn write_if<P>(
        &mut self,
        packet: &Packet<P>,
        facts: Option<&DependencyDescriptor>,
        accept: impl FnOnce(&[u8]) -> bool,
    ) -> Result<bool, WriteError> {
        Ok(self.offer(packet, facts, accept)?.is_some())
    }

    fn offer<P>(
        &mut self,
        packet: &Packet<P>,
        facts: Option<&DependencyDescriptor>,
        accept: impl FnOnce(&[u8]) -> bool,
    ) -> Result<Option<Encoded>, WriteError> {
        if self.next_packet.is_some_and(|next| next != packet.sequence)
            || self
                .picture
                .is_some_and(|timestamp| timestamp != packet.timestamp)
            || (packet.marker && !packet.last)
            || facts.is_some_and(|facts| facts.frame_number != self.next_frame)
        {
            return Err(WriteError::FramePosition);
        }
        if facts.is_some_and(|facts| {
            facts
                .frame_dependencies
                .frame_diffs
                .iter()
                .any(|&diff| diff == 0 || diff > self.completed_frames)
        }) {
            return Err(WriteError::MissingReference);
        }
        let mut descriptor = match (packet.first, facts, &self.frame) {
            (true, Some(facts), None) => facts,
            (false, None, Some(open)) => open,
            _ => return Err(WriteError::FramePosition),
        }
        .clone();
        descriptor.start_of_frame = packet.first;
        descriptor.end_of_frame = packet.last;
        let mut bytes = [0; MAX_DD_LEN];
        let Some(len) = self
            .codec
            .write_if(&descriptor, &mut bytes, accept)
            .map_err(WriteError::Encode)?
        else {
            return Ok(None);
        };
        // Template and target updates occur on the first packet only.
        descriptor.attached_structure = None;
        descriptor.active_decode_targets = None;
        self.frame = (!packet.last).then_some(descriptor);
        self.picture = (!packet.marker).then_some(packet.timestamp);
        self.next_packet = Some(packet.sequence.wrapping_add(1));
        if packet.last {
            self.next_frame = self.next_frame.wrapping_add(1);
            self.completed_frames = self.completed_frames.saturating_add(1);
        }
        Ok(Some(Encoded { bytes, len }))
    }
}

#[cfg(test)]
mod tests;
