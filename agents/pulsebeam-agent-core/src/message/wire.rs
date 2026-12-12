//! Byte-record RTP payloads. RTP ordering and loss settlement precede assembly.

pub const MAX_BYTES: usize = 65_536;
pub(super) const HEADER_BYTES: usize = 10;

pub(super) struct Fragment<'a> {
    sequence: u64,
    offset: u16,
    bytes: &'a [u8],
    marker: bool,
}

impl<'a> Fragment<'a> {
    pub(super) fn at(sequence: u64, data: &'a [u8], offset: usize, budget: usize) -> Option<Self> {
        let available = budget.checked_sub(HEADER_BYTES)?;
        if data.len() > MAX_BYTES || (offset != 0 && offset >= data.len()) {
            return None;
        }
        let remaining = data.get(offset..)?;
        let bytes = remaining.get(..available.min(remaining.len()))?;
        let marker = bytes.len() == remaining.len();
        if !marker && bytes.is_empty() {
            return None;
        }
        Some(Self {
            sequence,
            offset: offset.try_into().ok()?,
            bytes,
            marker,
        })
    }

    pub(super) const fn marker(&self) -> bool {
        self.marker
    }

    pub(super) fn write(&self, out: &mut [u8]) -> Option<usize> {
        let len = HEADER_BYTES.checked_add(self.bytes.len())?;
        let (header, bytes) = out.get_mut(..len)?.split_at_mut_checked(HEADER_BYTES)?;
        let (sequence, offset) = header.split_at_mut_checked(size_of::<u64>())?;
        sequence.copy_from_slice(&self.sequence.to_be_bytes());
        offset.copy_from_slice(&self.offset.to_be_bytes());
        bytes.copy_from_slice(self.bytes);
        Some(len)
    }

    pub(super) fn end(&self) -> usize {
        usize::from(self.offset).saturating_add(self.bytes.len())
    }

    pub(super) fn read(marker: bool, payload: &'a [u8]) -> Option<Self> {
        let (sequence, rest) = payload.split_first_chunk::<8>()?;
        let (offset, bytes) = rest.split_first_chunk::<2>()?;
        let offset = u16::from_be_bytes(*offset);
        let end = usize::from(offset).checked_add(bytes.len())?;
        if end > MAX_BYTES
            || (!marker && end == MAX_BYTES)
            || (bytes.is_empty() && !(marker && offset == 0))
        {
            return None;
        }
        Some(Self {
            sequence: u64::from_be_bytes(*sequence),
            offset,
            bytes,
            marker,
        })
    }

    pub(super) fn starts_record(&self) -> bool {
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
pub(super) struct Assembler {
    last_started: Option<u64>,
    partial: Option<Record>,
}

impl Assembler {
    pub(super) fn partial_sequence(&self) -> Option<u64> {
        self.partial.as_ref().map(|record| record.sequence)
    }

    pub(super) fn discard_partial(&mut self) {
        self.partial = None;
    }

    pub(super) fn push(&mut self, timestamp: u32, marker: bool, payload: &[u8]) -> Assembly {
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
