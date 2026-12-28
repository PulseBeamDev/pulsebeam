//! AV1 RTP OBU elements (AOMedia RTP Payload Format for AV1, version 1.0).

use std::ops::Range;

pub(super) mod sequence;
pub use sequence::Configuration;

use crate::h264::MAX_ACCESS_UNIT_SIZE;

use super::{Packet, PacketBudget, PacketizeError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Framing,
    Limit,
}

/// Z/Y delimit OBU fragments, not RTP frames. W controls element lengths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aggregation<'a> {
    elements: &'a [u8],
    pub continuation: bool,
    pub continues: bool,
    pub new_sequence: bool,
    count: u8,
}

impl<'a> Aggregation<'a> {
    pub fn parse(payload: &'a [u8]) -> Result<Self, Error> {
        let (&byte, elements) = payload.split_first().ok_or(Error::Framing)?;
        let header = Self {
            elements,
            continuation: byte & 0x80 != 0,
            continues: byte & 0x40 != 0,
            new_sequence: byte & 8 != 0,
            count: (byte >> 4) & 3,
        };
        if elements.is_empty() || (header.continuation && header.new_sequence) {
            return Err(Error::Framing);
        }
        Ok(header)
    }

    fn next_element(&self, remaining: &mut &'a [u8], index: usize) -> Result<&'a [u8], Error> {
        let count = usize::from(self.count);
        let size = if count != 0 && index == count.saturating_sub(1) {
            remaining.len()
        } else {
            if count != 0 && index >= count {
                return Err(Error::Framing);
            }
            read_leb(remaining)?
        };
        let (element, rest) = remaining.split_at_checked(size).ok_or(Error::Framing)?;
        if element.is_empty() {
            return Err(Error::Framing);
        }
        *remaining = rest;
        Ok(element)
    }
}

/// Split a validated native AV1 payload for a smaller receiver leg. Keep
/// complete OBU elements intact until a single element itself needs splitting.
pub fn split_payload(payload: &[u8]) -> Option<[Vec<u8>; 2]> {
    let header = Aggregation::parse(payload).ok()?;
    let mut rest = header.elements;
    let first = header.next_element(&mut rest, 0).ok()?;
    let tail = rest;
    let mut count = 1_usize;
    let mut boundary = header.elements.len().saturating_sub(rest.len());
    while !rest.is_empty() {
        header.next_element(&mut rest, count).ok()?;
        count = count.checked_add(1)?;
        if !rest.is_empty() && rest.len() >= header.elements.len() / 2 {
            boundary = header.elements.len().saturating_sub(rest.len());
        }
    }
    if header.count != 0 && count != usize::from(header.count) {
        return None;
    }
    let start = (u8::from(header.continuation) << 7) | (u8::from(header.new_sequence) << 3);
    let end = u8::from(header.continues) << 6;
    let packet = |flags, body: &[u8]| [&[flags], body].concat();
    if count == 1 {
        if first.len() < 2 {
            return None;
        }
        let (left, right) = first.split_at(first.len() / 2);
        return Some([packet(start | 0x50, left), packet(end | 0x90, right)]);
    }
    if header.count == 0 {
        // W=0 carries a length on every element, including the last.
        let (left, right) = header.elements.split_at_checked(boundary)?;
        Some([packet(start, left), packet(end, right)])
    } else {
        // The first element now ends a W=1 packet and loses its length.
        let remaining = header.count.checked_sub(1)?;
        Some([
            packet(start | 0x10, first),
            packet(end | (remaining << 4), tail),
        ])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layer {
    pub temporal_id: u8,
    pub spatial_id: u8,
}

#[derive(Clone, Copy)]
struct Header {
    byte: u8,
    extension: Option<u8>,
}

impl Header {
    fn parse(bytes: &mut &[u8]) -> Result<Self, Error> {
        let (&byte, rest) = bytes.split_first().ok_or(Error::Framing)?;
        if byte & 0x81 != 0 {
            return Err(Error::Framing);
        }
        *bytes = rest;
        let extension = if byte & 4 != 0 {
            let (&extension, rest) = bytes.split_first().ok_or(Error::Framing)?;
            if extension & 7 != 0 {
                return Err(Error::Framing);
            }
            *bytes = rest;
            Some(extension)
        } else {
            None
        };
        Ok(Self { byte, extension })
    }

    fn len(self) -> usize {
        if self.extension.is_some() { 2 } else { 1 }
    }

    fn kind(self) -> u8 {
        (self.byte >> 3) & 15
    }

    fn carried_in_rtp(self) -> bool {
        !matches!(self.kind(), 2 | 8 | 15)
    }

    fn layer(self) -> Option<Layer> {
        self.extension.map(|value| Layer {
            temporal_id: value >> 5,
            spatial_id: (value >> 3) & 3,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Reconstructed {
    /// Low-overhead OBU stream with a size field on every OBU.
    pub data: Vec<u8>,
    /// Sequence-header OBU including its header and size field, when present.
    pub sequence_header: Option<Range<usize>>,
    pub layer: Option<Layer>,
}

impl Reconstructed {
    /// Check every in-band configuration, including repetitions on inter frames.
    /// At sequence entry the first coded frame must be a shown key frame.
    pub fn compatible(&self, limits: Configuration, entry: bool) -> bool {
        if self.sequence_header.is_none() {
            return !entry;
        }
        let mut input = self.data.as_slice();
        let mut reduced = None;
        let mut frame = false;
        while !input.is_empty() {
            let Ok(Some(obu)) = next_obu(&mut input) else {
                return false;
            };
            match obu.header.kind() {
                1 => {
                    let Some(sequence) = sequence::Sequence::read(obu.body) else {
                        return false;
                    };
                    let required = sequence.required;
                    if frame
                        || obu.header.extension.is_some()
                        || required.profile > limits.profile
                        || required.level_idx > limits.level_idx
                        || required.tier > limits.tier
                    {
                        return false;
                    }
                    reduced = Some(sequence.reduced);
                }
                3 | 6 => {
                    // Reduced still pictures imply a shown key frame. Otherwise
                    // require show_existing_frame=0, KEY_FRAME and show_frame=1.
                    if entry
                        && !frame
                        && !obu.body.first().is_some_and(|flags| {
                            reduced.is_some_and(|still| still || flags & 0xf0 == 0x10)
                        })
                    {
                        return false;
                    }
                    frame = true;
                }
                _ => {}
            }
        }
        frame
    }
}

#[derive(Default)]
struct FrameInfo {
    layer: Option<Layer>,
    has_frame: bool,
    has_sequence: bool,
}

impl FrameInfo {
    fn observe(&mut self, header: Header) -> Result<(), Error> {
        let layer = header.layer();
        if self.layer.zip(layer).is_some_and(|(a, b)| a != b) {
            return Err(Error::Framing);
        }
        self.layer = self.layer.or(layer);
        self.has_sequence |= header.kind() == 1;
        self.has_frame |= matches!(header.kind(), 3 | 6);
        Ok(())
    }
}

pub struct Reconstruction {
    limit: usize,
    data: Vec<u8>,
    sequence_header: Option<Range<usize>>,
    fragment: Vec<u8>,
    info: FrameInfo,
}

impl Reconstruction {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            data: Vec::new(),
            sequence_header: None,
            fragment: Vec::new(),
            info: FrameInfo::default(),
        }
    }

    pub fn append_packet(&mut self, header: Aggregation<'_>) -> Result<(), Error> {
        self.append_checked(header, |_, _, _| Ok(()))
    }

    pub(super) fn append_checked(
        &mut self,
        header: Aggregation<'_>,
        mut check: impl FnMut(u8, Option<Layer>, &[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut bytes = header.elements;
        if header.continuation == self.fragment.is_empty() {
            return Err(Error::Framing);
        }
        let mut index = 0_usize;
        while !bytes.is_empty() {
            let element = header.next_element(&mut bytes, index)?;
            let continuation = index == 0 && header.continuation;
            let continues = bytes.is_empty() && header.continues;
            if continuation || continues {
                let space = self
                    .limit
                    .saturating_sub(self.data.len())
                    .saturating_sub(self.fragment.len());
                if element.len() > space {
                    return Err(Error::Limit);
                }
                self.fragment.extend_from_slice(element);
                if !continues {
                    let complete = std::mem::take(&mut self.fragment);
                    self.append(&complete, &mut check)?;
                }
            } else {
                self.append(element, &mut check)?;
            }
            index = index.saturating_add(1);
        }
        if header.count != 0 && index != usize::from(header.count) {
            return Err(Error::Framing);
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Reconstructed, Error> {
        if !self.fragment.is_empty() || !self.info.has_frame {
            return Err(Error::Framing);
        }
        Ok(Reconstructed {
            data: self.data,
            sequence_header: self.sequence_header,
            layer: self.info.layer,
        })
    }

    fn append(
        &mut self,
        mut bytes: &[u8],
        check: &mut impl FnMut(u8, Option<Layer>, &[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let header = Header::parse(&mut bytes)?;
        if header.byte & 2 != 0 && read_leb(&mut bytes)? != bytes.len() {
            return Err(Error::Framing);
        }
        check(header.byte, header.layer(), bytes)?;
        if !header.carried_in_rtp() {
            // Delimiter, tile list and padding are not part of the RTP unit.
            return Ok(());
        }
        self.info.observe(header)?;
        let size = header.len().saturating_add(leb_len(bytes.len()));
        if size.saturating_add(bytes.len()) > self.limit.saturating_sub(self.data.len()) {
            return Err(Error::Limit);
        }
        let start = self.data.len();
        self.data.push(header.byte | 2);
        self.data.extend(header.extension);
        write_leb(bytes.len(), &mut self.data);
        self.data.extend_from_slice(bytes);
        if header.kind() == 1 {
            self.sequence_header = Some(start..self.data.len());
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Obu<'a> {
    header: Header,
    body: &'a [u8],
}

impl Obu<'_> {
    fn wire_len(self) -> usize {
        self.header.len().saturating_add(self.body.len())
    }

    fn write(self, range: Range<usize>, output: &mut Vec<u8>) -> Option<()> {
        let prefix = [self.header.byte & !2, self.header.extension.unwrap_or(0)];
        let header_len = self.header.len();
        if range.start < header_len {
            output.extend_from_slice(prefix.get(range.start..range.end.min(header_len))?);
        }
        if range.end > header_len {
            output.extend_from_slice(self.body.get(
                range.start.saturating_sub(header_len)..range.end.saturating_sub(header_len),
            )?);
        }
        Some(())
    }
}

fn next_obu<'a>(input: &mut &'a [u8]) -> Result<Option<Obu<'a>>, Error> {
    while !input.is_empty() {
        let header = Header::parse(input)?;
        if header.byte & 2 == 0 {
            return Err(Error::Framing);
        }
        let len = read_leb(input)?;
        let (body, rest) = input.split_at_checked(len).ok_or(Error::Framing)?;
        *input = rest;
        if header.carried_in_rtp() {
            return Ok(Some(Obu { header, body }));
        }
    }
    Ok(None)
}

/// Packetize one spatial frame in AV1 low-overhead OBU format. The RTP
/// marker belongs to the last transmitted frame in a picture, not every frame.
pub fn packetize(
    budget: PacketBudget,
    sequence: u32,
    timestamp: u32,
    new_sequence: bool,
    end_of_picture: bool,
    mut frame: &[u8],
) -> Result<Packets<'_>, PacketizeError> {
    let capacity = budget.payload_bytes().saturating_sub(1);
    if capacity == 0 || frame.len() > MAX_ACCESS_UNIT_SIZE {
        return Err(PacketizeError::TooLarge);
    }
    let first = next_obu(&mut frame)
        .map_err(|_| PacketizeError::InvalidFraming)?
        .ok_or(PacketizeError::Empty)?;
    let mut rest = frame;
    let mut current = Some(first);
    let mut info = FrameInfo::default();
    while let Some(obu) = current {
        info.observe(obu.header)
            .map_err(|_| PacketizeError::InvalidFraming)?;
        current = next_obu(&mut rest).map_err(|_| PacketizeError::InvalidFraming)?;
    }
    if !info.has_frame || (new_sequence && !info.has_sequence) {
        return Err(PacketizeError::InvalidFraming);
    }
    Ok(Packets {
        capacity,
        sequence,
        timestamp,
        new_sequence,
        end_of_picture,
        first: true,
        aggregate: true,
        obu: Some(first),
        rest: frame,
        offset: 0,
    })
}

pub struct Packets<'a> {
    capacity: usize,
    sequence: u32,
    timestamp: u32,
    new_sequence: bool,
    end_of_picture: bool,
    first: bool,
    aggregate: bool,
    obu: Option<Obu<'a>>,
    rest: &'a [u8],
    offset: usize,
}

impl Packets<'_> {
    pub(super) fn single_elements(mut self) -> Self {
        self.aggregate = false;
        self
    }
}

impl Iterator for Packets<'_> {
    type Item = Packet<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        let obu = self.obu?;
        let first = std::mem::take(&mut self.first);
        let new_sequence = u8::from(first && self.new_sequence) << 3;
        let complete = self.offset == 0 && obu.wire_len() <= self.capacity;
        let payload = if complete && self.aggregate {
            let mut elements = [obu; 3];
            let mut total = obu.wire_len();
            let mut previous = obu;
            let mut count = 1_u8;
            self.obu = next_obu(&mut self.rest).ok()?;
            for slot in elements.iter_mut().skip(1) {
                let Some(next) = self.obu else { break };
                let combined = total
                    .checked_add(leb_len(previous.wire_len()))?
                    .checked_add(next.wire_len())?;
                if combined > self.capacity {
                    break;
                }
                *slot = next;
                previous = next;
                count = count.saturating_add(1);
                total = combined;
                self.obu = next_obu(&mut self.rest).ok()?;
            }
            let mut payload = Vec::with_capacity(total.checked_add(1)?);
            payload.push(count << 4 | new_sequence);
            let mut elements = elements.into_iter().take(usize::from(count)).peekable();
            while let Some(element) = elements.next() {
                if elements.peek().is_some() {
                    write_leb(element.wire_len(), &mut payload);
                }
                element.write(0..element.wire_len(), &mut payload)?;
            }
            payload
        } else {
            let size = self.capacity.min(obu.wire_len().checked_sub(self.offset)?);
            let end = self.offset.checked_add(size)?;
            let continues = end < obu.wire_len();
            let mut payload = Vec::with_capacity(size.checked_add(1)?);
            payload.push(
                0x10 | u8::from(self.offset != 0) << 7 | u8::from(continues) << 6 | new_sequence,
            );
            obu.write(self.offset..end, &mut payload)?;
            if continues {
                self.offset = end;
            } else {
                self.offset = 0;
                self.obu = next_obu(&mut self.rest).ok()?;
            }
            payload
        };
        let last = self.obu.is_none();
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        Some(Packet {
            sequence,
            timestamp: self.timestamp,
            marker: last && self.end_of_picture,
            first,
            last,
            payload,
        })
    }
}

fn read_leb(bytes: &mut &[u8]) -> Result<usize, Error> {
    let mut value = 0_u64;
    for shift in (0..56).step_by(7) {
        let (&byte, rest) = bytes.split_first().ok_or(Error::Framing)?;
        *bytes = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return u32::try_from(value)
                .map_err(|_| Error::Framing)
                .map(|value| value as usize);
        }
    }
    Err(Error::Framing)
}

fn leb_len(mut value: usize) -> usize {
    let mut bytes = 1_usize;
    while value >= 128 {
        value >>= 7;
        bytes = bytes.saturating_add(1);
    }
    bytes
}

fn write_leb(mut length: usize, out: &mut Vec<u8>) {
    while length >= 128 {
        out.push(length.to_le_bytes()[0] | 0x80);
        length >>= 7;
    }
    out.push(length.to_le_bytes()[0]);
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Reconstruction {
        fn push(&mut self, payload: &[u8]) -> Result<(), Error> {
            self.append_packet(Aggregation::parse(payload)?)
        }
    }

    #[test]
    fn native_sequence_limits_include_all_operating_points_and_decoder_delays() {
        // 640x360 Main profile. The first operating point (S1T1) requires
        // level index 8, the nested S0T0 point only 5. The high-tier header
        // also contains timing, decoder model and initial display delays.
        let main = &[0, 19, 3, 64, 64, 75, 49, 63, 217, 192, 24, 0, 128];
        let high = &[
            4, 0, 0, 0, 4, 0, 0, 0, 123, 132, 0, 0, 0, 4, 0, 132, 192, 209, 130, 34, 2, 88, 35, 49,
            63, 217, 192, 24, 0, 128,
        ];
        let crossed = &[0, 19, 3, 42, 0, 150, 98, 127, 179, 128, 48, 1];
        let accepts = |sequence: &[u8], level_idx, tier| {
            let mut frame = Reconstruction::new(96);
            frame.push(&[&[0x18, 8][..], sequence].concat()).unwrap();
            frame.push(&[0x10, 0x30, 0x10]).unwrap();
            frame.finish().unwrap().compatible(
                Configuration {
                    profile: 0,
                    level_idx,
                    tier,
                },
                true,
            )
        };
        assert!(accepts(main, 8, 0));
        assert!(!accepts(main, 7, 1));
        assert!(accepts(high, 8, 1));
        assert!(!accepts(high, 8, 0));
        assert!(!accepts(high, 5, 1));
        assert!(!accepts(crossed, 8, 1));
        for end in 1..high.len() {
            assert!(!accepts(&high[..end], 8, 1), "truncated at {end}");
        }
    }

    #[test]
    fn reconstructs_aggregation_and_fragmented_extended_obu() {
        let mut result = Reconstruction::new(32);
        result.push(&[0x68, 2, 0x08, 0xab, 0x34]).unwrap();
        result.push(&[0x90, 0x28, 0x49, 0x83]).unwrap();
        assert_eq!(
            result.finish().unwrap(),
            Reconstructed {
                data: vec![0x0a, 1, 0xab, 0x36, 0x28, 2, 0x49, 0x83],
                sequence_header: Some(0..3),
                layer: Some(Layer {
                    temporal_id: 1,
                    spatial_id: 1
                }),
            }
        );
    }

    #[test]
    fn split_native_entry_preserves_obus_and_existing_fragment_edges() {
        let mut first = vec![
            0x68, 11, 8, 0, 0, 0, 44, 196, 255, 103, 0, 96, 2, 0x30, 0x10,
        ];
        first.resize(1174, 7);
        let last = vec![0x90; 1166];
        let reconstruct = |packets: &[&[u8]]| {
            let mut result = Reconstruction::new(4096);
            for packet in packets {
                result.push(packet).unwrap();
            }
            result.finish().unwrap()
        };
        let expected = reconstruct(&[&first, &last]);
        let [sequence, frame] = split_payload(&first).unwrap();
        assert_eq!(sequence[0], 0x18);
        assert_eq!(frame[0], 0x50);
        let [a, b] = split_payload(&frame).unwrap();
        let [c, d] = split_payload(&last).unwrap();
        assert_eq!([a[0], b[0], c[0], d[0]], [0x50, 0xd0, 0xd0, 0x90]);
        assert_eq!(reconstruct(&[&sequence, &a, &b, &c, &d]), expected);
    }

    #[test]
    fn split_checks_explicit_and_implicit_element_lengths() {
        assert_eq!(
            split_payload(&[0x08, 2, 8, 1, 2, 0x30, 2]),
            Some([vec![0x08, 2, 8, 1], vec![0, 2, 0x30, 2]])
        );
        assert_eq!(
            split_payload(&[0xf0, 1, 2, 2, 0x30, 3, 0x30, 4]),
            Some([vec![0x90, 2], vec![0x60, 2, 0x30, 3, 0x30, 4]])
        );
        assert_eq!(
            split_payload(&[0x00, 4, 0x30, 1, 2, 3]),
            Some([vec![0x50, 0x30, 1], vec![0x90, 2, 3]])
        );
        for invalid in [
            &[0x10, 1][..],
            &[0, 0x80],
            &[0, 0],
            &[0x20, 1, 1],
            &[0x98, 1, 2],
        ] {
            assert!(split_payload(invalid).is_none());
        }
    }

    #[test]
    fn packetizes_sized_obus_with_exact_payload_budget() {
        let stream = [
            0x12, 0, 0x0a, 1, 0xab, 0x36, 0x28, 4, 0x49, 0x83, 0xfe, 0xdc,
        ];
        let packets: Vec<_> = packetize(
            PacketBudget::new(5).unwrap(),
            u32::MAX,
            9,
            true,
            false,
            &stream,
        )
        .unwrap()
        .collect();
        assert_eq!(packets.len(), 3);
        assert_eq!(packets[0].payload, [0x18, 0x08, 0xab]);
        assert_eq!(packets[1].payload, [0x50, 0x34, 0x28, 0x49, 0x83]);
        assert_eq!(packets[2].payload, [0x90, 0xfe, 0xdc]);
        assert_eq!(packets[1].sequence, 0);
        assert!(packets[0].first && packets[2].last && !packets[2].marker);
        let combined = packetize(PacketBudget::new(10).unwrap(), 1, 9, true, true, &stream)
            .unwrap()
            .next()
            .unwrap();
        assert_eq!(
            combined.payload,
            [0x28, 2, 0x08, 0xab, 0x34, 0x28, 0x49, 0x83, 0xfe, 0xdc]
        );
        assert!(combined.first && combined.last && combined.marker);
        let mut reader = Reconstruction::new(stream.len());
        for packet in packets {
            reader.push(&packet.payload).unwrap();
        }
        assert_eq!(reader.finish().unwrap().data, stream[2..]);
        assert!(matches!(
            packetize(
                PacketBudget::new(8).unwrap(),
                0,
                0,
                true,
                true,
                &stream[..stream.len() - 1]
            ),
            Err(PacketizeError::InvalidFraming)
        ));
    }

    #[test]
    fn rejects_truncation_missing_fragments_and_excess_size() {
        assert_eq!(
            Reconstruction::new(8).push(&[0x00, 0x81]),
            Err(Error::Framing)
        );
        assert_eq!(
            Reconstruction::new(8).push(&[0x20, 1, 0x30]),
            Err(Error::Framing)
        );
        assert_eq!(
            Reconstruction::new(8).push(&[0x90, 0x53]),
            Err(Error::Framing)
        );
        assert_eq!(
            Reconstruction::new(2).push(&[0x10, 0x30, 0x53]),
            Err(Error::Limit)
        );
        let mut incomplete = Reconstruction::new(8);
        incomplete.push(&[0x50, 0x30, 0x53]).unwrap();
        assert_eq!(incomplete.finish(), Err(Error::Framing));
    }
}
