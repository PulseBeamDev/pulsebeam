/// One transmit SSRC under one key epoch. The low sixteen bits are RTP SEQ;
/// the remaining thirty-two bits are the SRTP rollover counter.
pub(super) struct Counter {
    next: u64,
}

impl Counter {
    pub(super) fn new(random: u16) -> Self {
        Self {
            next: u64::from(random & 0x7fff),
        }
    }

    pub(super) fn peek(&self) -> Option<u64> {
        (self.next < 0x1_0000_0000_0000_u64).then_some(self.next)
    }

    pub(super) fn spend(&mut self) -> Option<u64> {
        let index = self.peek()?;
        self.next = index.checked_add(1)?;
        Some(index)
    }

    #[cfg(any(test, kani))]
    pub(super) fn at(next: u64) -> Self {
        Self { next }
    }
}
