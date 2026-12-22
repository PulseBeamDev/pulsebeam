//! Lift only against the leading reporter RR, never against a cache or the latest send.
use super::{Association, Error, SrtpError, Stream};
use pulsebeam_core::{
    packet::{PacketError, RtcpCompound},
    rtcp::{FeedbackPacket, ReceiverReport, ReportBlock, SenderReport, ccfb::Status},
};
use std::collections::BTreeMap;

#[derive(Debug)]
pub struct Control {
    pub index: u32,
    pub bytes: Vec<u8>,
    /// Validated wire positions. Only observations carry fresh accounting credit.
    pub feedback: Vec<Feedback>,
    pub observations: Vec<super::Observation>,
    pub pictures: Vec<super::Picture>,
    pub stalled_source: Option<u32>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Feedback {
    Metric {
        ssrc: u32,
        index: u64,
        timestamp: u32,
        status: Status,
    },
    Nack {
        ssrc: u32,
        index: u64,
    },
}

#[derive(Clone, Copy)]
struct Snapshot {
    block: ReportBlock,
    first: u64,
    high: u64,
}

impl Snapshot {
    fn lift(self, sequence: u16) -> Result<u64, PacketError> {
        let delta = self.high.wrapping_sub(u64::from(sequence)) & 0xffff;
        self.high
            .checked_sub(delta)
            .filter(|x| *x >= self.first)
            .ok_or(PacketError::InvalidValue)
    }
    fn offset(self, start: u64, offset: u64) -> Result<u64, PacketError> {
        start
            .checked_add(offset)
            .filter(|x| *x <= self.high)
            .ok_or(PacketError::InvalidValue)
    }
}

type Reports = BTreeMap<u32, Option<Snapshot>>;

impl Association {
    fn snapshot(&self, block: ReportBlock) -> Result<Option<Snapshot>, PacketError> {
        let (ssrc, h) = (block.ssrc, block.highest_sequence);
        let Some(Some(Stream::Send {
            first,
            anchor,
            counter,
        })) = self.send.entries.get(&ssrc)
        else {
            return Ok(None);
        };
        let next = counter.peek().ok_or(PacketError::InvalidValue)?;
        if next == *first {
            return Ok(None);
        }
        let delta = u64::from(h).wrapping_sub(*anchor) & 0xffff_ffff;
        let high = anchor
            .checked_add(delta)
            .filter(|x| *x < next)
            .ok_or(PacketError::InvalidValue)?;
        Ok(Some(Snapshot {
            block,
            first: *first,
            high,
        }))
    }

    pub(super) fn correlate(
        &mut self,
        now: std::time::Instant,
        index: u32,
        bytes: Vec<u8>,
    ) -> Result<Control, Error> {
        const INVALID: SrtpError = SrtpError::InvalidPacket;
        let mut packets = RtcpCompound::parse(&bytes).map_err(|_| INVALID)?;
        let leading = packets.next().ok_or(INVALID)?.map_err(|_| INVALID)?;
        let sender = leading.sender_ssrc().map_err(|_| INVALID)?;
        let reporter = sender == self.role.opposite().reporter();
        let mut reports = Reports::new();
        let mut pictures = Vec::new();
        let sr = leading.sender_report().map_err(|_| INVALID)?;
        let rr = leading.receiver_report().map_err(|_| INVALID)?;
        if sr.is_none() && rr.is_none() {
            return Err(INVALID.into());
        }
        for block in rr
            .iter()
            .flat_map(ReceiverReport::reports)
            .chain(sr.iter().flat_map(SenderReport::reports))
        {
            let snapshot = match self.snapshot(block) {
                Ok(value) => value,
                Err(_) if !reporter => continue,
                Err(_) => return Err(INVALID.into()),
            };
            if reports.insert(block.ssrc, snapshot).is_some() {
                return Err(INVALID.into());
            }
        }
        // Empty reporter RRs carry independent commands, not lift snapshots.
        // Reordering them must neither move the anchor nor lose a distinct PLI/FIR.
        let ordered = reporter && !reports.is_empty();
        if ordered && self.last_snapshot.is_some_and(|last| index <= last) {
            return Err(SrtpError::Replay.into());
        }
        let mut cname = false;
        let mut feedback = Vec::new();
        for packet in packets {
            let packet = packet.map_err(|_| INVALID)?;
            if let Some(sdes) = packet.sdes().map_err(|_| INVALID)? {
                cname |= sdes.chunks().any(|chunk| {
                    chunk.ssrc() == sender
                        && chunk
                            .items()
                            .any(|item| item.kind() == 1 && !item.value().is_empty())
                });
            }
            if let Some(item) = packet.feedback().map_err(|_| INVALID)? {
                match &item {
                    FeedbackPacket::Pli(_) | FeedbackPacket::Fir(_)
                        if !reporter || packet.sender_ssrc().map_err(|_| INVALID)? != sender =>
                    {
                        return Err(INVALID.into());
                    }
                    FeedbackPacket::Pli(pli) => pictures.push((pli.media_ssrc(), None)),
                    FeedbackPacket::Fir(fir) => pictures
                        .extend(fir.entries().map(|e| (e.ssrc(), Some(e.sequence_number())))),
                    _ => {}
                }
                self.expand(&reports, sender, item, &mut feedback)
                    .map_err(|_| INVALID)?;
            }
        }
        if !cname {
            return Err(INVALID.into());
        }
        // Report blocks in SRs and early RRs also inform the safety
        // limits, but only the ordered reporter RR can move a lift anchor.
        let intervals = self.schedule.breaker_intervals(sr.is_some());
        for snapshot in reports.values().flatten() {
            let block = snapshot.block;
            let sample = self
                .receivers
                .get(&block.ssrc)
                .and_then(|r| r.rtt(now, block));
            if let Some(source) = self.senders.get_mut(&block.ssrc) {
                let active = source.breaker.trip.is_none();
                source
                    .breaker
                    .receive(now, snapshot.high, block.fraction_lost, sample, intervals);
                if active && let Some(reason) = source.breaker.trip {
                    self.stops.insert(block.ssrc, (reason, source.breaker.hold));
                }
            }
            if let Some(sample) = sample {
                self.pictures.rtt = Some(sample);
            }
        }
        let stalled_source = sr.and_then(|sr| {
            let id = sr.sender_ssrc();
            let high = self.highest(id);
            self.receivers
                .get_mut(&id)?
                .sender_report(now, index, sr, high)
                .then_some(id)
        });
        // Commit as a unit, even when all referenced payloads have already expired.
        if ordered {
            for (ssrc, snapshot) in reports {
                if let Some(snapshot) = snapshot
                    && let Some(Stream::Send { anchor, .. }) = self.send.active_mut(ssrc)
                {
                    *anchor = snapshot.high;
                }
            }
            self.last_snapshot = Some(index);
        }
        Ok(Control {
            pictures: self.incoming_pictures(index, pictures),
            observations: self.history.apply(now, &feedback),
            index,
            bytes,
            feedback,
            stalled_source,
        })
    }

    fn expand(
        &self,
        reports: &Reports,
        sender: u32,
        item: FeedbackPacket<'_>,
        out: &mut Vec<Feedback>,
    ) -> Result<(), PacketError> {
        let paired = |source, ssrc| {
            if source != sender || source != self.role.opposite().reporter() {
                return Err(PacketError::InvalidValue);
            }
            reports.get(&ssrc).copied().ok_or(PacketError::InvalidValue)
        };
        match item {
            FeedbackPacket::Ccfb(report) => {
                for block in report.blocks() {
                    let ssrc = block.ssrc;
                    if block.statuses().len() == 0 {
                        continue;
                    }
                    let Some(snapshot) = paired(report.sender_ssrc, ssrc)? else {
                        continue;
                    };
                    let start = snapshot.lift(block.begin_sequence)?;
                    for (offset, status) in (0_u64..).zip(block.statuses()) {
                        let index = snapshot.offset(start, offset)?;
                        out.push(Feedback::Metric {
                            ssrc,
                            index,
                            timestamp: report.timestamp,
                            status,
                        });
                    }
                }
            }
            FeedbackPacket::Nack(nack) => {
                let ssrc = nack.media_ssrc();
                let Some(snapshot) = paired(nack.sender_ssrc(), ssrc)? else {
                    return Ok(());
                };
                let repair = self.bindings.get(&ssrc).is_some_and(|b| b.repair.is_some());
                for (pid, mask) in nack.pairs() {
                    let start = snapshot.lift(pid)?;
                    for sequence in pulsebeam_core::packet::GenericNack::pair_sequences((pid, mask))
                    {
                        let index =
                            snapshot.offset(start, u64::from(sequence.wrapping_sub(pid)))?;
                        if repair {
                            out.push(Feedback::Nack { ssrc, index });
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}
