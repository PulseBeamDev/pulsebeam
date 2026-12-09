//! Byte-record RTP payloads. RTP ordering and loss settlement precede assembly.

pub const MAX_BYTES: usize = 65_536;
pub(crate) const HEADER_BYTES: usize = 10;

pub struct Fragments<'a> {
    sequence: u64,
    bytes: &'a [u8],
    offset: usize,
    fragment_bytes: usize,
    done: bool,
}

impl<'a> Fragments<'a> {
    /// The caller deducts RTP headers, extensions, repair and carrier overhead
    /// from its datagram budget before choosing `max_payload`.
    pub fn new(sequence: u64, bytes: &'a [u8], max_payload: usize) -> Option<Self> {
        let fragment_bytes = max_payload.checked_sub(HEADER_BYTES)?;
        (bytes.len() <= MAX_BYTES && (fragment_bytes != 0 || bytes.is_empty())).then_some(Self {
            sequence,
            bytes,
            offset: 0,
            fragment_bytes,
            done: false,
        })
    }

    pub(crate) fn at(mut self, offset: usize) -> Option<Fragment<'a>> {
        if offset != 0 && offset >= self.bytes.len() {
            return None;
        }
        self.offset = offset;
        self.next()
    }
}

impl<'a> Iterator for Fragments<'a> {
    type Item = Fragment<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let end = self
            .offset
            .saturating_add(self.fragment_bytes)
            .min(self.bytes.len());
        let fragment = Fragment {
            sequence: self.sequence,
            offset: self.offset.try_into().ok()?,
            bytes: self.bytes.get(self.offset..end)?,
            marker: end == self.bytes.len(),
        };
        self.done = fragment.marker;
        self.offset = end;
        Some(fragment)
    }
}

pub struct Fragment<'a> {
    sequence: u64,
    offset: u16,
    bytes: &'a [u8],
    marker: bool,
}

impl<'a> Fragment<'a> {
    pub const fn marker(&self) -> bool {
        self.marker
    }

    pub fn write(&self, out: &mut [u8]) -> Option<usize> {
        let len = HEADER_BYTES.checked_add(self.bytes.len())?;
        let (header, bytes) = out.get_mut(..len)?.split_at_mut_checked(HEADER_BYTES)?;
        let (sequence, offset) = header.split_at_mut_checked(size_of::<u64>())?;
        sequence.copy_from_slice(&self.sequence.to_be_bytes());
        offset.copy_from_slice(&self.offset.to_be_bytes());
        bytes.copy_from_slice(self.bytes);
        Some(len)
    }

    pub(crate) fn end(&self) -> usize {
        usize::from(self.offset).saturating_add(self.bytes.len())
    }

    pub(crate) fn read(marker: bool, payload: &'a [u8]) -> Option<Self> {
        let (sequence, rest) = payload.split_first_chunk::<8>()?;
        let (offset, bytes) = rest.split_first_chunk::<2>()?;
        let offset = u16::from_be_bytes(*offset);
        let end = usize::from(offset).checked_add(bytes.len())?;
        if end > MAX_BYTES || (bytes.is_empty() && !(marker && offset == 0)) {
            return None;
        }
        Some(Self {
            sequence: u64::from_be_bytes(*sequence),
            offset,
            bytes,
            marker,
        })
    }

    pub(crate) fn starts_record(&self) -> bool {
        self.offset == 0
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Record {
    pub sequence: u64,
    pub timestamp: u32,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Assembly {
    /// A started record could not be completed, or a payload was malformed.
    pub discontinuity: bool,
    pub record: Option<Record>,
}

/// One bounded assembly per exact source lifetime. A cold receiver does not
/// establish a record from a nonzero offset. Sampling time is not identity.
#[derive(Default)]
pub struct Assembler {
    last_started: Option<u64>,
    partial: Option<Record>,
}

impl Assembler {
    pub(crate) fn partial_sequence(&self) -> Option<u64> {
        self.partial.as_ref().map(|record| record.sequence)
    }

    pub(crate) fn discard_partial(&mut self) {
        self.partial = None;
    }

    pub fn push(&mut self, timestamp: u32, marker: bool, payload: &[u8]) -> Assembly {
        let Some(fragment) = Fragment::read(marker, payload) else {
            self.partial = None;
            return Assembly {
                discontinuity: true,
                record: None,
            };
        };
        let mut result = Assembly::default();
        if self
            .last_started
            .is_some_and(|last| fragment.sequence < last)
        {
            return result;
        }
        let previous = self.partial.take();
        let mut record = if fragment.offset == 0 {
            result.discontinuity = previous.is_some();
            if self.last_started == Some(fragment.sequence) {
                return result;
            }
            self.last_started = Some(fragment.sequence);
            Record {
                sequence: fragment.sequence,
                timestamp,
                bytes: Vec::new(),
            }
        } else {
            let Some(previous) = previous else {
                return result;
            };
            if previous.sequence != fragment.sequence
                || previous.timestamp != timestamp
                || previous.bytes.len() != usize::from(fragment.offset)
            {
                result.discontinuity = true;
                return result;
            }
            previous
        };
        record.bytes.extend_from_slice(fragment.bytes);
        if marker {
            result.record = Some(record);
        } else if record.bytes.len() < MAX_BYTES {
            self.partial = Some(record);
        } else {
            result.discontinuity = true;
        }
        result
    }
}

#[cfg(test)]
mod tests;
