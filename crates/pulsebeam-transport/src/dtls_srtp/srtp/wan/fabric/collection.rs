//! Association-owned feedback. Arrival times and gaps are in authenticated
//! transmission space, independent of original admission and media selection.
use super::{Association, Batch, Error, Metrics};
use pulsebeam_core::{
    rtcp::ccfb::{ArrivalOffset, Status},
    rtp_nack::{NackSchedule, Timing},
};
use pulsebeam_feedback::{
    Epoch, PacketId, Receipt, Receiver, ReceiverConfig, ReportOrder, ReportWindow, SpaceId,
};
use std::{
    collections::BTreeMap,
    num::NonZeroU64,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug)]
pub struct Reporting {
    pub(super) session_bps: NonZeroU64,
    pub(super) interval: Duration,
    pub(super) max_age: Duration,
    reorder: Duration,
}

impl Reporting {
    pub fn new(session_bps: NonZeroU64, interval_ms: u32, max_age_ms: u32) -> Option<Self> {
        let interval = Duration::from_millis(u64::from(interval_ms));
        let max_age = Duration::from_millis(u64::from(max_age_ms));
        (!interval.is_zero() && interval.max(Timing::REORDER) < max_age).then_some(Self {
            session_bps,
            interval,
            max_age,
            reorder: Timing::REORDER,
        })
    }

    /// Wait for the qualified path's reordering horizon, independently of CCFB.
    pub fn with_reorder(self, reorder: Duration) -> Option<Self> {
        (!reorder.is_zero() && reorder < self.max_age).then_some(Self { reorder, ..self })
    }
}

// A receiver cannot migrate to a replacement association. SSRC retirement is terminal.
const EPOCH: Epoch = Epoch(1);
const WINDOW: usize = 1024;

pub(super) struct Source {
    receipts: Receiver,
    pub(super) gaps: Option<NackSchedule>,
}

impl Source {
    pub(super) fn new(policy: Reporting, ssrc: u32, repairable: bool) -> Result<Self, Error> {
        let config = ReceiverConfig {
            capacity: WINDOW,
            max_report_statuses: WINDOW,
            interval: policy.interval,
            order: ReportOrder::Continuous(SpaceId(u64::from(ssrc))),
        };
        let mut receipts = Receiver::new(config, EPOCH).map_err(|_| Error::Binding)?;
        receipts
            .reserve(config.minimum_storage_bytes().ok_or(Error::Exhausted)?)
            .map_err(|_| Error::Exhausted)?;
        let gaps = repairable.then(|| {
            NackSchedule::new(Timing {
                reorder: policy.reorder,
                retry: Duration::ZERO,
                attempts: 1,
            })
        });
        Ok(Self { receipts, gaps })
    }
}

pub(super) struct Collection {
    start: Instant,
    pub(super) policy: Reporting,
    pub(super) sources: BTreeMap<u32, Source>,
    cursor: u32,
}

impl Collection {
    pub(super) fn new(start: Instant, policy: Reporting) -> Self {
        Self {
            start,
            policy,
            sources: BTreeMap::new(),
            cursor: 0,
        }
    }
    pub(super) fn observe(
        &mut self,
        now: Instant,
        ssrc: u32,
        index: u64,
        previous: Option<u64>,
        ecn: Option<super::Ecn>,
    ) -> Result<(), Error> {
        let source = self.sources.get_mut(&ssrc).ok_or(Error::Binding)?;
        let receipt = Receipt {
            space: SpaceId(u64::from(ssrc)),
            packet: PacketId(index),
            arrived_at: now.saturating_duration_since(self.start),
            ecn,
            tag: 0,
        };
        source
            .receipts
            .observe(EPOCH, receipt)
            .map_err(|_| Error::Exhausted)?;
        if let Some(gaps) = &mut source.gaps {
            gaps.observe(
                previous,
                index,
                now,
                Some(
                    now.checked_add(self.policy.max_age)
                        .ok_or(Error::Exhausted)?,
                ),
            );
        }
        Ok(())
    }
    pub(super) fn next(&self, now: Instant) -> Option<(Instant, Option<u32>)> {
        self.sources
            .iter()
            .filter_map(|(&id, source)| {
                let metrics = source
                    .receipts
                    .deadline()
                    .and_then(|at| self.start.checked_add(at))
                    .map(|at| (at, None));
                let nack = source
                    .gaps
                    .as_ref()
                    .and_then(|g| g.live_positions(now).map(|(_, due)| (due, Some(id))).min());
                metrics.into_iter().chain(nack).min()
            })
            .min()
    }
    fn ranges(&mut self, now: Duration, max_positions: usize) -> Result<Vec<Range>, Error> {
        let mut ranges = Vec::new();
        let cursor = self.cursor;
        let ids: Vec<_> = self
            .sources
            .range((
                std::ops::Bound::Excluded(cursor),
                std::ops::Bound::Unbounded,
            ))
            .chain(self.sources.range(..=cursor))
            .filter(|(_, source)| source.receipts.deadline().is_some_and(|at| at <= now))
            .take(31)
            .map(|(&ssrc, _)| ssrc)
            .collect();
        let mut positions = 0usize;
        for ssrc in ids {
            let history = &mut self.sources.get_mut(&ssrc).ok_or(Error::Binding)?.receipts;
            let Some(mut window) = history.report(now) else {
                continue;
            };
            let mut statuses = Vec::with_capacity(window.count);
            let mut discard = 0;
            let mut fresh = false;
            for offset in 0..window.count {
                let index = window.base.0.saturating_add(offset as u64);
                let Some(receipt) = history.receipt(window.space, PacketId(index)) else {
                    statuses.push(Status::NotReceived);
                    continue;
                };
                let age = now.saturating_sub(receipt.arrived_at);
                if age >= self.policy.max_age {
                    // A late arrival can precede stale history. Never discard that
                    // fresh update or report an expired receipt as a wire loss.
                    if fresh {
                        break;
                    }
                    discard = offset.saturating_add(1);
                    statuses.clear();
                } else {
                    fresh = true;
                    statuses.push(Status::Received {
                        ecn: match receipt.ecn {
                            None | Some(super::Ecn::NotEct) => 0,
                            Some(super::Ecn::Ect1) => 1,
                            Some(super::Ecn::Ect0) => 2,
                            Some(super::Ecn::Ce) => 3,
                        },
                        arrival_offset: ArrivalOffset::from_delay(age),
                    });
                }
            }
            if discard > 0 {
                history
                    .accept(window, discard, now)
                    .map_err(|_| Error::Binding)?;
                let Some(rest) = history.report(now) else {
                    continue;
                };
                window = rest;
            }
            positions = positions.saturating_add(statuses.len());
            ranges.push(Range {
                ssrc,
                window,
                statuses,
            });
            if positions >= max_positions {
                break;
            }
        }
        Ok(ranges)
    }
}

struct Range {
    ssrc: u32,
    window: ReportWindow,
    statuses: Vec<Status>,
}

impl Association {
    pub(super) fn emit_feedback(
        &mut self,
        now: Instant,
        ntp: u64,
        nack: Option<u32>,
    ) -> Result<Batch, Error> {
        if let Some(id) = nack {
            let gaps = self
                .collection
                .sources
                .get(&id)
                .and_then(|s| s.gaps.as_ref())
                .ok_or(Error::Binding)?;
            let missing: Vec<_> = gaps
                .live_positions(now)
                .filter_map(|(index, due)| (due <= now).then_some(index))
                .collect();
            let batch = self.seal_nack(now, id, &missing)?;
            let gaps = self
                .collection
                .sources
                .get_mut(&id)
                .and_then(|s| s.gaps.as_mut())
                .ok_or(Error::Binding)?;
            for index in missing.into_iter().take(batch.complete) {
                if batch.packet.is_some() {
                    gaps.reported(index, now);
                } else {
                    gaps.fill(index);
                }
            }
            return Ok(batch);
        }
        let elapsed = now.saturating_duration_since(self.collection.start);
        let ranges = self
            .collection
            .ranges(elapsed, self.limits.packet_budget.bytes() / 2)?;
        let metrics: Vec<_> = ranges
            .iter()
            .map(|r| Metrics {
                ssrc: r.ssrc,
                first: r.window.base.0,
                statuses: &r.statuses,
            })
            .collect();
        let [_, _, a, b, c, d, _, _] = ntp.to_be_bytes();
        let batch = self.seal_metrics(now, u32::from_be_bytes([a, b, c, d]), &metrics)?;
        for (i, range) in ranges.iter().enumerate() {
            let count = if i < batch.complete {
                range.statuses.len()
            } else {
                batch.prefix
            };
            if count == 0 {
                break;
            }
            self.collection
                .sources
                .get_mut(&range.ssrc)
                .ok_or(Error::Binding)?
                .receipts
                .accept(range.window, count, elapsed)
                .map_err(|_| Error::Binding)?;
            self.collection.cursor = range.ssrc;
            if i == batch.complete {
                break;
            }
        }
        Ok(batch)
    }
}
