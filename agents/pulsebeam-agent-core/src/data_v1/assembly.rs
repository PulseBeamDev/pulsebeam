use core::time::Duration;

pub(super) const UNIT_LIMIT: usize = 64;
pub(super) const BYTE_LIMIT: usize = 4 * 1024 * 1024;

pub(super) struct Partial<P> {
    pub count: u16,
    pub received: u64,
    pub payload: P,
}

pub(super) struct PendingReceipt {
    pub count: u16,
    pub expires: Duration,
    pub retry_at: Option<Duration>,
}

impl PendingReceipt {
    pub fn deadline(&self) -> Duration {
        self.retry_at
            .map_or(Duration::ZERO, |retry| retry.min(self.expires))
    }
}

pub(super) struct Completion<P> {
    pub seq: u64,
    pub payload: P,
    pub receipt: Option<PendingReceipt>,
}

pub(super) fn fragment_mask(count: u16) -> Option<u64> {
    u64::MAX.checked_shr(u64::BITS.checked_sub(u32::from(count))?)
}

#[derive(PartialEq, Eq)]
pub(super) enum Placement {
    New,
    Duplicate,
    Conflict,
}

pub(super) fn fragment_span(
    count: u16,
    index: u16,
    stride: usize,
    length: usize,
) -> Option<(u64, core::ops::Range<usize>)> {
    if index >= count || u32::from(count) > u64::BITS || length > stride {
        return None;
    }
    let bit = 1_u64.checked_shl(u32::from(index))?;
    let start = usize::from(index).checked_mul(stride)?;
    Some((bit, start..start.checked_add(length)?))
}

pub(super) fn place_bytes(
    received: &mut u64,
    count: u16,
    index: u16,
    stride: usize,
    bytes: &mut [u8],
    fragment: &[u8],
) -> Option<Placement> {
    let (bit, span) = fragment_span(count, index, stride, fragment.len())?;
    let target = bytes.get_mut(span)?;
    if *received & bit != 0 {
        return Some(if target == fragment {
            Placement::Duplicate
        } else {
            Placement::Conflict
        });
    }
    target.copy_from_slice(fragment);
    *received |= bit;
    Some(Placement::New)
}

pub(super) fn has_credit(used: usize, additional: usize, limit: usize) -> bool {
    used.checked_add(additional).is_some_and(|sum| sum <= limit)
}

pub(super) fn assemble<P>(
    partial: &mut Option<Partial<P>>,
    seq: u64,
    expected: Option<u16>,
    reliable: bool,
    now: Duration,
    expires: Duration,
) -> Option<Completion<P>> {
    let unit = partial.as_ref()?;
    if now >= expires || unit.received != fragment_mask(unit.count)? {
        return None;
    }
    let receipt = if reliable {
        let count = expected?;
        if count != unit.count {
            return None;
        }
        Some(PendingReceipt {
            count,
            expires,
            retry_at: None,
        })
    } else {
        None
    };
    let unit = partial.take()?;
    Some(Completion {
        seq,
        payload: unit.payload,
        receipt,
    })
}
