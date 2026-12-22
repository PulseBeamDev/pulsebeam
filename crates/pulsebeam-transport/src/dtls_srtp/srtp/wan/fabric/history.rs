//! One exact transmission ledger per association. Neither a report edge nor a
//! missing range is evidence about positions omitted from a CCFB block.
use super::{Association, Datagram, Error, Feedback};
use pulsebeam_core::{
    fabric::canonical::{Original, Priority},
    rtcp::ccfb::Status,
};
use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};

// Also bounds retained plaintext to fewer than 5 MiB at B=1232.
pub(super) const CAPACITY: usize = 4096;
type Key = (u32, u64);

#[derive(Debug, PartialEq, Eq)]
pub struct Observation {
    pub ssrc: u32,
    pub index: u64,
    pub sent: Instant,
    pub protected_bytes: usize,
    pub timestamp: u32,
    pub status: Status,
}

struct Entry {
    sent: Instant,
    protected_bytes: usize,
    received: Option<bool>,
    marked: bool,
    primary: Option<Vec<u8>>,
    requested: bool,
}

pub(super) struct History {
    retention: Duration,
    pub(super) governor: super::congestion::Governor,
    order: VecDeque<Key>,
    entries: BTreeMap<Key, Entry>,
}

impl History {
    pub(super) fn new(
        policy: super::Reporting,
        ceiling: pulsebeam_core::fabric::canonical::Budget,
        ipv6: bool,
    ) -> Self {
        Self {
            retention: policy.max_age,
            governor: super::congestion::Governor::new(policy, ceiling, ipv6),
            order: VecDeque::new(),
            entries: BTreeMap::new(),
        }
    }
    fn evict(&mut self) {
        if let Some(key) = self.order.pop_front()
            && let Some(entry) = self.entries.remove(&key)
        {
            self.governor
                .observe(key.0, entry.sent, entry.received, entry.marked);
        }
    }
    pub(super) fn expire(&mut self, now: Instant) {
        while let Some(key) = self.order.front()
            && self
                .entries
                .get(key)
                .is_none_or(|entry| now.saturating_duration_since(entry.sent) >= self.retention)
        {
            self.evict();
        }
    }
    pub(super) fn record(
        &mut self,
        now: Instant,
        key: Key,
        protected_bytes: usize,
        primary: Option<&[u8]>,
    ) {
        self.expire(now);
        if self.order.len() >= CAPACITY {
            self.evict();
        }
        self.order.push_back(key);
        self.entries.insert(
            key,
            Entry {
                sent: now,
                protected_bytes,
                received: None,
                marked: false,
                primary: primary.map(<[u8]>::to_vec),
                requested: false,
            },
        );
    }
    pub(super) fn retire(&mut self, id: u32) {
        self.governor.retire(id);
        self.order.retain(|key| {
            if key.0 != id {
                return true;
            }
            self.entries.remove(key);
            false
        });
    }
    pub(super) fn apply(&mut self, now: Instant, feedback: &[Feedback]) -> Vec<Observation> {
        self.expire(now);
        let mut observations = Vec::new();
        for item in feedback {
            match *item {
                Feedback::Metric {
                    ssrc,
                    index,
                    timestamp,
                    status,
                } => {
                    let Some(entry) = self.entries.get_mut(&(ssrc, index)) else {
                        continue;
                    };
                    let received = matches!(status, Status::Received { .. });
                    if entry.received == Some(true) || entry.received == Some(received) {
                        continue;
                    }
                    entry.received = Some(received);
                    entry.marked = matches!(status, Status::Received { ecn: 3, .. });
                    if received {
                        entry.primary = None;
                    }
                    observations.push(Observation {
                        ssrc,
                        index,
                        sent: entry.sent,
                        protected_bytes: entry.protected_bytes,
                        timestamp,
                        status,
                    });
                }
                Feedback::Nack { ssrc, index } => {
                    if let Some(entry) = self.entries.get_mut(&(ssrc, index))
                        && entry.primary.is_some()
                    {
                        entry.requested = true;
                    }
                }
            }
        }
        observations
    }
    fn take(&mut self, now: Instant, key: Key) -> Option<Vec<u8>> {
        self.expire(now);
        let entry = self.entries.get_mut(&key)?;
        if !entry.requested || now.saturating_duration_since(entry.sent) >= self.retention {
            return None;
        }
        entry.primary.take()
    }
}

impl Association {
    /// Retain transmission accounting but revoke content from an obsolete supply.
    pub fn discard_repairs(&mut self, primary: u32) {
        for (_, entry) in self
            .history
            .entries
            .range_mut((primary, 0)..=(primary, u64::MAX))
        {
            entry.primary = None;
        }
    }

    pub fn seal_primary(
        &mut self,
        now: Instant,
        primary: u32,
        packet: Original<'_>,
    ) -> Result<Datagram, Error> {
        self.seal_rtp(now, primary, packet, None)
    }

    /// Consume the authenticated request even if selection or the final path
    /// budget no longer permits a response. A miss never leaves this hop.
    pub fn repair(
        &mut self,
        now: Instant,
        primary: u32,
        index: u64,
        selection: u32,
        permit: impl FnOnce(usize) -> bool,
    ) -> Result<Option<Datagram>, Error> {
        let Some(clear) = self.history.take(now, (primary, index)) else {
            return Ok(None);
        };
        let binding = self.bindings.get(&primary).ok_or(Error::Binding)?;
        let budget = self.limits.packet_budget;
        let (packet, tx) = binding.decode(budget, &clear).map_err(|_| Error::Binding)?;
        if !packet
            .dd
            .select(selection)
            .is_some_and(|d| d.priority != Priority::Prune)
        {
            return Ok(None);
        }
        let Ok(bytes) = budget.protected_len(packet.dd, packet.payload.len(), true) else {
            return Ok(None);
        };
        let repair = binding.repair.ok_or(Error::Binding)?;
        if self.stopped(now, primary)
            || !permit(bytes)
            || self.reserve_media(now, repair, bytes).is_err()
        {
            return Ok(None);
        }
        self.seal_rtp(now, primary, packet, Some(tx.sequence))
            .map(Some)
    }
}
