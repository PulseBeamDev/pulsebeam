use vstd::prelude::*;

verus! {

const UDP_IPV6_BYTES: u128 = 40 + 8;
const NANOBITS_PER_BYTE: u128 = 8_000_000_000;

/// One directed send binding owns one bucket. Clock values are nanoseconds on
/// the socket owner's clock; credit is in nanobits to retain fractional refill.
pub(crate) struct Envelope {
    rate: u64,
    max_datagram: u32,
    burst: u128,
    credit: u128,
    updated: u128,
}

fn wire_cost(protected_udp_bytes: u32) -> (cost: u128)
    ensures
        cost as int == (protected_udp_bytes as int + 48) * 8_000_000_000,
        cost <= 0x4_0000_0000_0000_0000u128,
{
    (protected_udp_bytes as u128)
        .saturating_add(UDP_IPV6_BYTES)
        .saturating_mul(NANOBITS_PER_BYTE)
}

impl Envelope {
    pub(crate) fn new(rate: u64, now: u128, max_datagram: u32, packets: u32) -> (out: Self)
        ensures
            out.rate == rate,
            out.max_datagram == max_datagram,
            out.burst as int == packets as int * ((max_datagram as int + 48) * 8_000_000_000),
            out.credit == out.burst,
            out.updated == now,
    {
        let cost = wire_cost(max_datagram);
        assert(packets as int * cost as int <= u128::MAX as int) by (nonlinear_arith)
            requires packets <= u32::MAX, cost <= 0x4_0000_0000_0000_0000u128,
        {}
        let burst = (packets as u128).saturating_mul(cost);
        Self { rate, max_datagram, burst, credit: burst, updated: now }
    }

    pub(crate) fn rate(&self) -> (rate: u64)
        ensures rate == self.rate,
    {
        self.rate
    }

    spec fn replenished(&self, now: u128) -> int {
        let total = self.credit as int + (now as int - self.updated as int) * self.rate as int;
        if total >= self.burst as int { self.burst as int } else { total }
    }

    fn available(&self, now: u128) -> (available: u128)
        requires self.credit <= self.burst, now >= self.updated,
        ensures available <= self.burst, available as int == self.replenished(now),
    {
        let room = self.burst.saturating_sub(self.credit);
        let elapsed = now.saturating_sub(self.updated);
        match elapsed.checked_mul(self.rate as u128) {
            Some(added) if added < room => self.credit.saturating_add(added),
            _ => self.burst,
        }
    }

    /// Non-consuming check, returning the successor to install only for an
    /// accepted or possibly accepted datagram. A quote is not a departure.
    pub(crate) fn funding(&self, now: u128, deadline: u128, protected_udp_bytes: u32) -> (next: Option<Self>)
        ensures
            next.is_some() == (self.credit <= self.burst && self.updated <= now && now < deadline
                && 0 < protected_udp_bytes && protected_udp_bytes <= self.max_datagram
                && self.replenished(now) >= (protected_udp_bytes as int + 48) * 8_000_000_000),
            match next {
                Some(out) => out.rate == self.rate && out.burst == self.burst
                    && out.max_datagram == self.max_datagram && out.updated == now
                    && out.credit <= self.burst
                    && out.credit as int == self.replenished(now) - (protected_udp_bytes as int + 48) * 8_000_000_000,
                None => true,
            },
    {
        if self.credit > self.burst || now < self.updated || now >= deadline
            || protected_udp_bytes == 0 || protected_udp_bytes > self.max_datagram
        {
            return None;
        }
        let available = self.available(now);
        let cost = wire_cost(protected_udp_bytes);
        if available < cost {
            return None;
        }
        let credit = available.saturating_sub(cost);
        Some(Self { credit, updated: now, ..*self })
    }
}

} // verus!
