//! Directional Fabric WAN path qualification after authenticated capability acceptance.

use std::{
    net::SocketAddr,
    num::NonZeroU64,
    time::{Duration, Instant},
};

use super::{
    Error, PacketBudget,
    write::{Dropped, Handoff},
};
use pulsebeam_dtls::Role;

const INTERVAL: Duration = Duration::from_secs(2);
const LIFETIME: Duration = Duration::from_secs(6);

/// Local identity only. Epoch and generation are never taken from peer bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Binding {
    pub epoch: NonZeroU64,
    pub generation: NonZeroU64,
    pub peer: SocketAddr,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Lease {
    binding: Binding,
    witness: NonZeroU64,
}

struct Qualified {
    lease: Lease,
    expires: Instant,
}

pub struct Path {
    probe_bytes: usize,
    binding: Binding,
    role: Role,
    now: Instant,
    next_id: Option<NonZeroU64>,
    next_probe: Instant,
    challenge: Option<NonZeroU64>,
    qualified: Option<Qualified>,
    peer_probe: Option<NonZeroU64>,
    peer_ready: bool,
    next_receipt: Instant,
}

impl Path {
    pub fn after_accept(binding: Binding, role: Role, now: Instant, budget: PacketBudget) -> Self {
        Self {
            binding,
            probe_bytes: super::app::probe_bytes(budget),
            role,
            now,
            next_id: Some(NonZeroU64::MIN),
            next_probe: now,
            challenge: None,
            qualified: None,
            peer_probe: None,
            peer_ready: false,
            next_receipt: now,
        }
    }

    pub const fn binding(&self) -> Binding {
        self.binding
    }

    pub fn next_probe_at(&self) -> Option<Instant> {
        (self.next_id.is_some() && (self.role == Role::Client || self.peer_ready))
            .then_some(self.next_probe)
    }

    pub fn qualification_expires_at(&self) -> Option<Instant> {
        self.qualified.as_ref().map(|q| q.expires)
    }

    pub fn lease(&self, now: Instant) -> Option<Lease> {
        let qualified = self.qualified.as_ref()?;
        (now >= self.now && now < qualified.expires).then_some(qualified.lease)
    }

    /// A route replacement is forward-only within this exporter epoch. Probe
    /// IDs and rate limits do not restart with the path.
    pub fn replace(&mut self, now: Instant, binding: Binding) -> bool {
        if binding.epoch != self.binding.epoch
            || binding.generation <= self.binding.generation
            || !self.advance(now)
        {
            return false;
        }
        self.binding = binding;
        self.challenge = None;
        self.qualified = None;
        self.peer_ready = false;
        true
    }

    pub(super) fn invalidate(&mut self, now: Instant, binding: Binding) {
        if binding == self.binding && self.advance(now) {
            self.challenge = None;
            self.qualified = None;
        }
    }

    /// Rate-limit every attempt, but arm the reply only for a complete submission.
    pub(super) fn probe(
        &mut self,
        now: Instant,
        send: impl FnOnce(NonZeroU64) -> Result<Handoff<()>, Error>,
    ) -> Result<(), Error> {
        if !self.advance(now) || self.next_probe_at().is_none_or(|at| at > now) {
            return Ok(());
        }
        let id = self.next_id.ok_or(Error::Exhausted)?;
        self.next_id = id.checked_add(1);
        self.next_probe = now.checked_add(INTERVAL).ok_or(Error::Exhausted)?;
        match send(id)? {
            Handoff::Accepted(write) if write.bytes() == self.probe_bytes => {
                self.challenge = Some(id);
            }
            Handoff::Dropped(Dropped::Mtu) => self.invalidate(now, self.binding),
            _ => {}
        }
        Ok(())
    }

    pub(super) fn challenge(&mut self, now: Instant, id: NonZeroU64, wire_len: usize) -> bool {
        if wire_len != self.probe_bytes
            || !self.advance(now)
            || self.peer_probe.is_some_and(|latest| id <= latest)
        {
            return false;
        }
        self.peer_probe = Some(id);
        self.peer_ready = true;
        if now < self.next_receipt {
            return false;
        }
        let Some(next) = now.checked_add(INTERVAL) else {
            return false;
        };
        self.next_receipt = next;
        true
    }

    pub(super) fn reply(&mut self, now: Instant, id: NonZeroU64) -> bool {
        if !self.advance(now) || self.challenge != Some(id) {
            return false;
        }
        let Some(expires) = now.checked_add(LIFETIME) else {
            return false;
        };
        let lease = self.lease(now).unwrap_or(Lease {
            binding: self.binding,
            witness: id,
        });
        self.qualified = Some(Qualified { lease, expires });
        self.challenge = None;
        true
    }

    pub(super) fn advance(&mut self, now: Instant) -> bool {
        if now < self.now {
            return false;
        }
        self.now = now;
        if now >= self.next_probe {
            self.challenge = None;
        }
        if self
            .qualified
            .as_ref()
            .is_some_and(|qualified| now >= qualified.expires)
        {
            self.qualified = None;
        }
        true
    }
}

#[cfg(test)]
mod tests;
