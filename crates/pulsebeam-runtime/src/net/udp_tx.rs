use std::{
    collections::VecDeque,
    io,
    net::SocketAddr,
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
};

use arrayvec::ArrayVec;
use pulsebeam_udp::{SendDatagram, SendReport, SendStop};

use super::{
    BATCH_SIZE, DatagramSubmission, MAX_UDP_GSO_PAYLOAD_SIZE, MAX_UDP_PAYLOAD_SIZE, UdpBinding,
    UdpWriter,
};
use crate::time::Instant;

/// Bounded participant staging for protected datagrams.
pub struct UdpPacketQueue<H> {
    max_segments: usize,
    packets: VecDeque<OwnedPacket<H>>,
    issuer: Option<TxIssuer>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UdpWindow {
    pub send_at: Option<Instant>,
    pub deadline: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdpOutcome {
    Submitted,
    Cutoff,
    Expired,
    Cancelled,
    Failed,
    Uncertain,
}

/// Identifies protected output admitted by a producer, not the executor or socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxTicket {
    producer: NonZeroU64,
    sequence: NonZeroU64,
}

struct TxIssuer {
    producer: NonZeroU64,
    sequence: u64,
}

impl TxIssuer {
    fn allocate() -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let producer = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .ok()
            .and_then(NonZeroU64::new)?;
        Some(Self {
            producer,
            sequence: 0,
        })
    }

    fn next(&mut self) -> Option<TxTicket> {
        self.sequence = self.sequence.checked_add(1)?;
        Some(TxTicket {
            producer: self.producer,
            sequence: NonZeroU64::new(self.sequence)?,
        })
    }
}

pub enum TxOffer {
    Queued(TxTicket),
    Full(Vec<u8>),
    Rejected(Vec<u8>),
}

/// One final disposition for a submitted or discarded batch entry. A GSO
/// aggregate has one disposition, not one per segment.
pub struct UdpCompletion<H> {
    pub ticket: Option<TxTicket>,
    pub permit: Option<H>,
    pub outcome: UdpOutcome,
    pub segment_size: usize,
}

pub struct UdpSubmission<H> {
    pub accepted: usize,
    pub completions: ArrayVec<UdpCompletion<H>, BATCH_SIZE>,
}

impl<H> Default for UdpSubmission<H> {
    fn default() -> Self {
        Self {
            accepted: 0,
            completions: ArrayVec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxPath {
    source: Option<SocketAddr>,
    destination: SocketAddr,
}

/// One immutable protocol-owned datagram loaned to the writer at a time.
/// The protocol keeps its bytes on WouldBlock; the slot keeps their ticket
/// and the original writer. It never queues a second copy of the datagram.
pub struct UdpTxSlot<K> {
    issuer: Option<TxIssuer>,
    pending: Option<Reservation<K>>,
}

struct Reservation<K> {
    ticket: TxTicket,
    output: K,
    binding: UdpBinding,
    path: TxPath,
    window: UdpWindow,
}

pub struct TxDatagram<'a, K> {
    pub output: K,
    pub path: TxPath,
    pub window: UdpWindow,
    pub payload: &'a [u8],
}

impl<K> Default for UdpTxSlot<K> {
    fn default() -> Self {
        Self {
            issuer: None,
            pending: None,
        }
    }
}

impl<K: Eq> UdpTxSlot<K> {
    /// Forget the ticket only after its protocol image has been withdrawn or
    /// settled. A previously captured permit does not authorize later retries.
    pub fn retain_output(&mut self, current: Option<K>) {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| Some(&pending.output) != current.as_ref())
        {
            self.pending = None;
        }
    }

    pub fn submit(
        &mut self,
        writer: &mut UdpWriter<'_>,
        now: Instant,
        datagram: TxDatagram<'_, K>,
    ) -> io::Result<DatagramSubmission> {
        let binding = writer.binding();
        self.submit_bound(binding, now, datagram, |path, payload| {
            let Some(source) = path.source else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "protected datagram has no source",
                ));
            };
            writer.submit_from(source, path.destination, payload)
        })
        .map(|(_, outcome)| outcome)
    }

    fn submit_bound(
        &mut self,
        binding: UdpBinding,
        now: Instant,
        datagram: TxDatagram<'_, K>,
        send: impl FnOnce(TxPath, &[u8]) -> io::Result<DatagramSubmission>,
    ) -> io::Result<(TxTicket, DatagramSubmission)> {
        let TxDatagram {
            output,
            path,
            window,
            payload,
        } = datagram;
        if let Some(pending) = &self.pending {
            if pending.output != output {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "UDP write slot already contains another output",
                ));
            }
            if pending.binding != binding || pending.path != path || pending.window != window {
                self.pending = None;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "protected UDP path changed while pending",
                ));
            }
        }
        if window.deadline.is_some_and(|deadline| deadline <= now) {
            self.pending = None;
            return Err(io::ErrorKind::TimedOut.into());
        }
        let ticket = if let Some(pending) = &self.pending {
            pending.ticket
        } else {
            if payload.is_empty() || payload.len() > MAX_UDP_PAYLOAD_SIZE {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            if self.issuer.is_none() {
                self.issuer = TxIssuer::allocate();
            }
            let ticket = self
                .issuer
                .as_mut()
                .and_then(TxIssuer::next)
                .ok_or_else(|| io::Error::other("UDP ticket identities exhausted"))?;
            self.pending = Some(Reservation {
                ticket,
                output,
                binding,
                path,
                window,
            });
            ticket
        };
        if window.send_at.is_some_and(|at| at > now) {
            return Ok((ticket, DatagramSubmission::Blocked));
        }
        let outcome = send(path, payload);
        if !matches!(&outcome, Ok(DatagramSubmission::Blocked)) {
            self.pending = None;
        }
        outcome.map(|outcome| (ticket, outcome))
    }
}

impl TxPath {
    pub fn from_tuple(source: SocketAddr, destination: SocketAddr) -> Self {
        Self {
            source: Some(source),
            destination,
        }
    }
}

struct OwnedPacket<H> {
    path: TxPath,
    contents: Vec<u8>,
    handoff: Option<H>,
    ticket: Option<TxTicket>,
    window: UdpWindow,
}

impl<H: Copy> UdpPacketQueue<H> {
    pub fn with_capacity(max_segments: usize) -> Self {
        debug_assert_ne!(max_segments, 0);
        Self {
            max_segments,
            packets: VecDeque::with_capacity(max_segments),
            issuer: None,
        }
    }

    pub fn push_back(&mut self, dst: SocketAddr, contents: Vec<u8>) -> bool {
        self.push_with_handoff(dst, contents, None)
    }

    pub fn push_with_handoff(
        &mut self,
        dst: SocketAddr,
        contents: Vec<u8>,
        handoff: Option<H>,
    ) -> bool {
        self.push_scheduled(dst, contents, handoff, UdpWindow::default())
    }

    pub fn push_scheduled(
        &mut self,
        dst: SocketAddr,
        contents: Vec<u8>,
        handoff: Option<H>,
        window: UdpWindow,
    ) -> bool {
        self.push_on_path(
            TxPath {
                source: None,
                destination: dst,
            },
            contents,
            handoff,
            window,
        )
    }

    pub fn push_on_path(
        &mut self,
        path: TxPath,
        contents: Vec<u8>,
        handoff: Option<H>,
        window: UdpWindow,
    ) -> bool {
        if let Some(permit) = handoff {
            return matches!(
                self.submit_protected(path, contents, permit, window),
                TxOffer::Queued(_)
            );
        }
        if self.is_full() || contents.is_empty() || contents.len() > MAX_UDP_PAYLOAD_SIZE {
            return false;
        }
        self.packets.push_back(OwnedPacket {
            path,
            contents,
            handoff: None,
            ticket: None,
            window,
        });
        true
    }

    pub fn submit_protected(
        &mut self,
        path: TxPath,
        contents: Vec<u8>,
        permit: H,
        window: UdpWindow,
    ) -> TxOffer {
        if contents.is_empty() || contents.len() > MAX_UDP_PAYLOAD_SIZE {
            return TxOffer::Rejected(contents);
        }
        if self.is_full() || self.packets.try_reserve(1).is_err() {
            return TxOffer::Full(contents);
        }
        if self.issuer.is_none() {
            self.issuer = TxIssuer::allocate();
        }
        let Some(ticket) = self.issuer.as_mut().and_then(TxIssuer::next) else {
            return TxOffer::Rejected(contents);
        };
        self.packets.push_back(OwnedPacket {
            path,
            contents,
            handoff: Some(permit),
            ticket: Some(ticket),
            window,
        });
        TxOffer::Queued(ticket)
    }

    pub fn is_full(&self) -> bool {
        self.packets.len() >= BATCH_SIZE
    }

    pub fn discard(&mut self) {
        self.packets.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    /// Move all staged datagrams into an empty reusable queue, including their
    /// pacing windows and exact receipt tickets. Both retain staging storage.
    pub fn transfer_to_empty(&mut self, output: &mut Self) -> bool {
        if !output.is_empty() {
            return false;
        }
        std::mem::swap(&mut self.packets, &mut output.packets);
        output.max_segments = self.max_segments;
        true
    }

    pub fn pop_packet(&mut self) -> Option<(SocketAddr, Vec<u8>)> {
        self.packets
            .pop_front()
            .map(|packet| (packet.path.destination, packet.contents))
    }
}

#[derive(Clone, Copy)]
struct GsoPacketMeta<H> {
    dst: SocketAddr,
    segment_size: usize,
    start: usize,
    end: usize,
    handoff: Option<H>,
    ticket: Option<TxTicket>,
    window: UdpWindow,
}

#[derive(Default)]
struct UdpEgressCounters {
    submitted_datagrams: u64,
    submitted_bytes: u64,
    discarded_datagrams: u64,
    discarded_bytes: u64,
}

/// Exclusive reusable submission arena and driver-local completion state.
pub struct UdpTxBatch<H> {
    binding: Option<UdpBinding>,
    source: Option<SocketAddr>,
    arena: Vec<u8>,
    packets: ArrayVec<GsoPacketMeta<H>, BATCH_SIZE>,
    counters: UdpEgressCounters,
}

impl<H: Copy> UdpTxBatch<H> {
    pub fn preallocated() -> Self {
        Self::with_reserved_bytes(BATCH_SIZE.saturating_mul(MAX_UDP_GSO_PAYLOAD_SIZE))
    }

    pub fn with_reserved_bytes(bytes: usize) -> Self {
        Self {
            binding: None,
            source: None,
            arena: Vec::with_capacity(bytes),
            packets: ArrayVec::new(),
            counters: UdpEgressCounters::default(),
        }
    }

    pub fn is_full(&self) -> bool {
        self.packets.len() == self.packets.capacity()
    }

    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    /// Stage a single image with one turn-wide authorization decision.
    /// Other datagrams must not share this turn.
    pub fn stage_image(&mut self, path: TxPath, payload: &[u8], window: UdpWindow) -> bool {
        if !self.is_empty() || payload.is_empty() || payload.len() > MAX_UDP_PAYLOAD_SIZE {
            return false;
        }
        self.source = path.source;
        let start = self.arena.len();
        self.arena.extend_from_slice(payload);
        self.packets.push(GsoPacketMeta {
            dst: path.destination,
            segment_size: payload.len(),
            start,
            end: self.arena.len(),
            handoff: None,
            ticket: None,
            window,
        });
        true
    }

    pub fn append_from(&mut self, queue: &mut UdpPacketQueue<H>) -> bool {
        debug_assert!(!self.is_full());
        let Some(first) = queue.packets.front() else {
            return false;
        };
        debug_assert!(!first.contents.is_empty());
        if first.contents.len() > MAX_UDP_PAYLOAD_SIZE {
            debug_assert!(false, "UDP packets must fit the configured MTU");
            return false;
        }

        let path = first.path;
        if !self.is_empty() && self.source != path.source {
            return false;
        }
        self.source = path.source;
        let handoff = first.handoff;
        let ticket = first.ticket;
        let window = first.window;
        let segment_size = first.contents.len();
        let start = self.arena.len();
        let mut segment_count = 0;

        while let Some(packet) = queue.packets.front() {
            debug_assert!(!packet.contents.is_empty());
            if packet.contents.len() > MAX_UDP_PAYLOAD_SIZE {
                debug_assert!(false, "UDP packets must fit the configured MTU");
                break;
            }
            debug_assert!(segment_count <= queue.max_segments);
            debug_assert!(self.arena.len().saturating_sub(start) <= MAX_UDP_GSO_PAYLOAD_SIZE);

            // A revocable datagram cannot share a GSO submission with
            // datagrams whose authority and outcomes are independent.
            if packet.path != path
                || packet.window != window
                || (segment_count != 0 && (handoff.is_some() || packet.handoff.is_some()))
                || segment_count >= queue.max_segments
                || self
                    .arena
                    .len()
                    .saturating_sub(start)
                    .saturating_add(packet.contents.len())
                    > MAX_UDP_GSO_PAYLOAD_SIZE
                || packet.contents.len() > segment_size
            {
                break;
            }

            let is_tail = packet.contents.len() < segment_size;
            self.arena.extend_from_slice(&packet.contents);
            segment_count = segment_count.saturating_add(1);
            queue.packets.pop_front();
            if is_tail {
                break;
            }
        }

        let end = self.arena.len();
        debug_assert_ne!(segment_count, 0);
        debug_assert!(end > start);
        debug_assert!(end.saturating_sub(start) <= MAX_UDP_GSO_PAYLOAD_SIZE);
        self.packets.push(GsoPacketMeta {
            dst: path.destination,
            segment_size,
            start,
            end,
            handoff,
            ticket,
            window,
        });
        true
    }

    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        self.packets
            .iter()
            .flat_map(|entry| {
                [
                    entry.window.send_at.filter(|&at| at > now),
                    entry.window.deadline,
                ]
                .into_iter()
                .flatten()
            })
            .min()
    }

    pub fn wants_write(&self, now: Instant) -> bool {
        self.packets.iter().any(|entry| {
            entry.window.send_at.is_none_or(|at| at <= now)
                && entry.window.deadline.is_none_or(|at| at > now)
        })
    }

    pub fn tickets(&self) -> impl Iterator<Item = TxTicket> + '_ {
        self.packets.iter().filter_map(|packet| packet.ticket)
    }

    pub(crate) fn expiry(&self) -> Option<Instant> {
        self.packets
            .iter()
            .filter_map(|packet| packet.window.deadline)
            .min()
    }

    pub(crate) fn expire(&mut self, now: Instant) -> UdpSubmission<H> {
        let mut outcomes = [None; BATCH_SIZE];
        for (packet, outcome) in self.packets.iter().zip(&mut outcomes) {
            if packet.window.deadline.is_some_and(|at| at <= now) {
                *outcome = Some(UdpOutcome::Expired);
            }
        }
        self.resolve(0, outcomes)
    }

    pub(crate) fn prepare_scoped(
        &mut self,
        binding: UdpBinding,
        control_expiry: Option<Instant>,
    ) -> bool {
        if self.binding.is_some_and(|current| current != binding)
            || self.source.is_none()
            || self.is_empty()
            || self
                .packets
                .iter()
                .any(|packet| match (packet.handoff, packet.ticket) {
                    (Some(_), Some(_)) => packet.window.deadline.is_none(),
                    (None, None) => control_expiry.is_none(),
                    _ => true,
                })
        {
            return false;
        }
        if let Some(deadline) = control_expiry {
            for packet in self
                .packets
                .iter_mut()
                .filter(|packet| packet.handoff.is_none())
            {
                packet.window.deadline = Some(
                    packet
                        .window
                        .deadline
                        .map_or(deadline, |original| original.min(deadline)),
                );
            }
        }
        self.binding = Some(binding);
        true
    }

    /// Validate immediately before the synchronous socket call. The caller
    /// exclusively owns both cutoff state and the batch for this whole step.
    pub fn flush_checked(
        &mut self,
        writer: &mut UdpWriter<'_>,
        now: Instant,
        mut authorized: impl FnMut(H) -> bool,
    ) -> UdpSubmission<H> {
        self.flush_scoped(writer, now, |permit| permit.is_none_or(&mut authorized))
    }

    pub(crate) fn flush_scoped(
        &mut self,
        writer: &mut UdpWriter<'_>,
        now: Instant,
        authorized: impl FnMut(Option<H>) -> bool,
    ) -> UdpSubmission<H> {
        let source = self.source;
        self.submit_bound(writer.binding(), now, authorized, |packets| {
            let report = writer.submit_batch(source, packets);
            if let Some(SendStop::Error(error)) = report.stop.as_ref() {
                tracing::debug!(accepted = report.accepted, offered = packets.len(), %error, "UDP submission failed");
            }
            report
        })
    }

    fn submit_bound(
        &mut self,
        binding: UdpBinding,
        now: Instant,
        authorized: impl FnMut(Option<H>) -> bool,
        send: impl FnOnce(&[SendDatagram<'_>]) -> SendReport,
    ) -> UdpSubmission<H> {
        if self
            .binding
            .replace(binding)
            .is_some_and(|old| old != binding)
            && !self.is_empty()
        {
            return self.resolve(0, [Some(UdpOutcome::Cutoff); BATCH_SIZE]);
        }
        self.submit_scoped(now, authorized, send)
    }

    pub fn submit(
        &mut self,
        now: Instant,
        mut authorized: impl FnMut(H) -> bool,
        send: impl FnOnce(&[SendDatagram<'_>]) -> SendReport,
    ) -> UdpSubmission<H> {
        self.submit_scoped(now, |permit| permit.is_none_or(&mut authorized), send)
    }

    fn submit_scoped(
        &mut self,
        now: Instant,
        mut authorized: impl FnMut(Option<H>) -> bool,
        send: impl FnOnce(&[SendDatagram<'_>]) -> SendReport,
    ) -> UdpSubmission<H> {
        let mut packets = ArrayVec::<SendDatagram<'_>, BATCH_SIZE>::new();
        let mut offered = ArrayVec::<_, BATCH_SIZE>::new();
        let mut outcomes = [None; BATCH_SIZE];
        for (packet, outcome) in self.packets.iter().zip(&mut outcomes) {
            if !authorized(packet.handoff) {
                *outcome = Some(UdpOutcome::Cutoff);
            } else if packet.window.deadline.is_some_and(|at| at <= now) {
                *outcome = Some(UdpOutcome::Expired);
            } else if packet.window.send_at.is_none_or(|at| at <= now) {
                let Some(buf) = self.arena.get(packet.start..packet.end) else {
                    debug_assert!(false, "queued packet escapes the arena");
                    *outcome = Some(UdpOutcome::Failed);
                    continue;
                };
                offered.push(outcome);
                packets.push(SendDatagram {
                    destination: packet.dst,
                    payload: buf,
                    gso_segment_size: (packet.segment_size < buf.len())
                        .then(|| {
                            u16::try_from(packet.segment_size)
                                .ok()
                                .and_then(std::num::NonZeroU16::new)
                        })
                        .flatten(),
                });
            }
        }
        let (accepted, suffix) = if packets.is_empty() {
            (0, None)
        } else {
            let result = send(&packets);
            if result.accepted > offered.len() {
                (0, Some(UdpOutcome::Uncertain))
            } else {
                let suffix = match result.stop {
                    Some(SendStop::Blocked) => None,
                    Some(SendStop::Error(_)) => Some(UdpOutcome::Failed),
                    None => Some(UdpOutcome::Uncertain),
                };
                (result.accepted, suffix)
            }
        };
        for (position, outcome) in offered.into_iter().enumerate() {
            *outcome = if position < accepted {
                Some(UdpOutcome::Submitted)
            } else {
                suffix
            };
        }
        drop(packets);
        self.resolve(accepted, outcomes)
    }

    /// Settle revoked work without waiting for socket writability. The retained
    /// suffix remains subject to authorization at the actual send boundary.
    pub fn fence(&mut self, mut authorized: impl FnMut(H) -> bool) -> UdpSubmission<H> {
        let mut outcomes = [None; BATCH_SIZE];
        for (packet, outcome) in self.packets.iter().zip(&mut outcomes) {
            if packet.handoff.is_some_and(|permit| !authorized(permit)) {
                *outcome = Some(UdpOutcome::Cutoff);
            }
        }
        self.resolve(0, outcomes)
    }

    pub(crate) fn cutoff(&mut self) -> UdpSubmission<H> {
        self.resolve(0, [Some(UdpOutcome::Cutoff); BATCH_SIZE])
    }

    /// Only the exclusive owner may cancel pending entries. An already
    /// resolved socket submission is absent and cannot complete twice.
    pub fn cancel(&mut self) -> UdpSubmission<H> {
        self.resolve(0, [Some(UdpOutcome::Cancelled); BATCH_SIZE])
    }

    fn resolve(
        &mut self,
        accepted: usize,
        outcomes: [Option<UdpOutcome>; BATCH_SIZE],
    ) -> UdpSubmission<H> {
        let mut result = UdpSubmission {
            accepted,
            ..UdpSubmission::default()
        };
        let mut retained_end = 0;
        for (mut packet, outcome) in std::mem::take(&mut self.packets).into_iter().zip(outcomes) {
            let bytes = packet.end.saturating_sub(packet.start);
            let Some(outcome) = outcome else {
                if packet.start != retained_end {
                    self.arena
                        .copy_within(packet.start..packet.end, retained_end);
                }
                packet.start = retained_end;
                packet.end = retained_end.saturating_add(bytes);
                retained_end = packet.end;
                self.packets.push(packet);
                continue;
            };
            result.completions.push(UdpCompletion {
                ticket: packet.ticket,
                permit: packet.handoff,
                outcome,
                segment_size: packet.segment_size,
            });
            let datagrams = bytes.div_ceil(packet.segment_size) as u64;
            if outcome == UdpOutcome::Submitted {
                self.counters.submitted_bytes =
                    self.counters.submitted_bytes.saturating_add(bytes as u64);
                self.counters.submitted_datagrams =
                    self.counters.submitted_datagrams.saturating_add(datagrams);
            } else {
                self.counters.discarded_bytes =
                    self.counters.discarded_bytes.saturating_add(bytes as u64);
                self.counters.discarded_datagrams =
                    self.counters.discarded_datagrams.saturating_add(datagrams);
            }
        }
        self.arena.truncate(retained_end);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[test]
    fn udp_submission_accounts_only_accepted_entries_including_gso_short_tail() {
        let mut queue = UdpPacketQueue::<u8>::with_capacity(64);
        let first: SocketAddr = SocketAddr::from(([127, 0, 0, 1], 1));
        let second: SocketAddr = SocketAddr::from(([127, 0, 0, 1], 2));
        assert!(queue.push_back(first, vec![1; 800]));
        assert!(queue.push_back(first, vec![2; 237]));
        assert!(queue.push_back(second, vec![3; 400]));
        let mut batch = UdpTxBatch::preallocated();
        assert!(batch.append_from(&mut queue));
        assert!(batch.append_from(&mut queue));
        let result = batch.submit(
            Instant::now(),
            |_| false,
            |offered| {
                assert_eq!(offered.len(), 2);
                SendReport {
                    accepted: 1,
                    stop: None,
                }
            },
        );
        assert_eq!(result.accepted, 1);
        assert_eq!(batch.counters.submitted_datagrams, 2);
        assert_eq!(batch.counters.submitted_bytes, 1037);
        assert_eq!(batch.counters.discarded_datagrams, 1);
        assert_eq!(batch.counters.discarded_bytes, 400);
    }

    #[test]
    fn revocation_and_a_short_udp_prefix_resolve_exact_handoffs() {
        let addr = create_test_addr();
        let mut queue = UdpPacketQueue::<u8>::with_capacity(4);
        for id in 1..=3 {
            assert!(queue.push_with_handoff(addr, vec![id; 400], Some(id)));
        }
        assert!(queue.push_back(addr, vec![4; 400]));
        assert!(queue.push_back(addr, vec![5; 400]));
        let mut batch = UdpTxBatch::preallocated();
        while batch.append_from(&mut queue) {}
        let result = batch.submit(
            Instant::now(),
            |permit| permit != 1,
            |offered| {
                assert_eq!(offered.len(), 3);
                assert_eq!(offered[0].payload, [2; 400]);
                assert_eq!(offered[1].payload, [3; 400]);
                assert_eq!(
                    offered[2].gso_segment_size.map(std::num::NonZeroU16::get),
                    Some(400)
                );
                SendReport {
                    accepted: 1,
                    stop: None,
                }
            },
        );
        assert_eq!(result.accepted, 1);
        assert_eq!(
            result
                .completions
                .iter()
                .map(|value| (value.permit, value.outcome))
                .collect::<Vec<_>>(),
            [
                (Some(1), UdpOutcome::Cutoff),
                (Some(2), UdpOutcome::Submitted),
                (Some(3), UdpOutcome::Uncertain),
                (None, UdpOutcome::Uncertain),
            ]
        );
        assert_eq!(batch.counters.submitted_datagrams, 1);
        assert_eq!(batch.counters.discarded_datagrams, 4);
        assert!(batch.is_empty());
    }

    fn create_test_addr() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080)
    }

    #[test]
    fn owned_packets_fill_preallocated_send_batch() {
        let addr = create_test_addr();
        let mut packets = UdpPacketQueue::<u8>::with_capacity(4);
        packets.push_back(addr, vec![1; 1000]);
        packets.push_back(addr, vec![2; 1000]);
        packets.push_back(addr, vec![3; 500]);
        let mut output = UdpTxBatch::preallocated();

        assert!(output.append_from(&mut packets));
        assert_eq!(output.packets[0].dst, addr);
        assert_eq!(output.packets[0].segment_size, 1000);
        assert_eq!(
            output.packets[0]
                .end
                .saturating_sub(output.packets[0].start),
            2500
        );
        assert!(!output.append_from(&mut packets));
    }

    #[test]
    fn send_batch_packs_datagrams_into_one_contiguous_arena() {
        let first_addr = create_test_addr();
        let second_addr = SocketAddr::new(first_addr.ip(), first_addr.port().saturating_add(1));
        let mut packets = UdpPacketQueue::<u8>::with_capacity(4);
        packets.push_back(first_addr, vec![1; 1000]);
        packets.push_back(first_addr, vec![2; 500]);
        packets.push_back(second_addr, vec![3; 700]);
        let mut batch = UdpTxBatch::preallocated();
        let capacity = batch.arena.capacity();

        assert!(batch.append_from(&mut packets));
        assert!(batch.append_from(&mut packets));

        assert_eq!(batch.packets.len(), 2);
        assert_eq!(batch.packets[0].start, 0);
        assert_eq!(batch.packets[0].end, 1500);
        assert_eq!(batch.packets[1].start, batch.packets[0].end);
        assert_eq!(batch.packets[1].end, 2200);
        assert_eq!(batch.arena.capacity(), capacity);
    }

    #[test]
    fn owned_packets_preserve_incompatible_packet_for_next_buffer() {
        let addr = create_test_addr();
        let other = SocketAddr::new(addr.ip(), addr.port().saturating_add(1));
        let mut packets = UdpPacketQueue::<u8>::with_capacity(4);
        packets.push_back(addr, vec![1; 500]);
        packets.push_back(addr, vec![2; 600]);
        packets.push_back(other, vec![3; 600]);
        let selected = TxPath::from_tuple("127.0.0.2:8080".parse().unwrap(), other);
        assert!(packets.push_on_path(selected, vec![4; 600], None, UdpWindow::default()));

        let mut batch = UdpTxBatch::preallocated();
        assert!(batch.append_from(&mut packets));
        assert!(batch.append_from(&mut packets));
        assert!(batch.append_from(&mut packets));

        assert_eq!(&batch.arena[0..500], &[1; 500]);
        assert_eq!(&batch.arena[500..1100], &[2; 600]);
        assert_eq!(&batch.arena[1100..1700], &[3; 600]);
        assert_eq!(batch.packets[2].dst, other);
        assert!(!batch.append_from(&mut packets));
        assert_eq!(packets.packets.front().unwrap().path, selected);
        batch.cancel();
        assert!(batch.append_from(&mut packets));
        assert_eq!(batch.source, selected.source);
    }

    #[test]
    fn blocked_suffix_is_revalidated_and_terminal_results_do_not_repeat() {
        let now = Instant::now();
        let retry = now + std::time::Duration::from_millis(2);
        let addr = create_test_addr();
        let mut queue = UdpPacketQueue::<u8>::with_capacity(4);
        for id in 1..=6 {
            let window = match id {
                3 => UdpWindow {
                    deadline: Some(retry),
                    ..UdpWindow::default()
                },
                6 => UdpWindow {
                    send_at: Some(retry),
                    ..UdpWindow::default()
                },
                _ => UdpWindow::default(),
            };
            assert!(queue.push_scheduled(addr, vec![id; 100], Some(id), window));
        }
        let mut batch = UdpTxBatch::preallocated();
        while batch.append_from(&mut queue) {}

        let first = batch.submit(
            now,
            |_| true,
            |offered| {
                assert_eq!(
                    offered
                        .iter()
                        .map(|entry| entry.payload[0])
                        .collect::<Vec<_>>(),
                    [1, 2, 3, 4, 5]
                );
                SendReport {
                    accepted: 1,
                    stop: Some(SendStop::Blocked),
                }
            },
        );
        assert_eq!(first.accepted, 1);
        assert_eq!(outcomes(&first), [(Some(1), UdpOutcome::Submitted)]);
        assert!(batch.wants_write(now));
        assert_eq!(batch.next_deadline(now), Some(retry));

        let fenced = batch.fence(|permit| permit != 2);
        assert_eq!(fenced.accepted, 0);
        assert_eq!(outcomes(&fenced), [(Some(2), UdpOutcome::Cutoff)]);
        assert!(batch.fence(|permit| permit != 2).completions.is_empty());
        let second = batch.submit(
            retry,
            |permit| permit != 5,
            |offered| {
                assert_eq!(
                    offered
                        .iter()
                        .map(|entry| entry.payload[0])
                        .collect::<Vec<_>>(),
                    [4, 6]
                );
                SendReport {
                    accepted: 1,
                    stop: Some(SendStop::Error(std::io::Error::other("terminal"))),
                }
            },
        );
        assert_eq!(second.accepted, 1);
        assert_eq!(
            outcomes(&second),
            [
                (Some(3), UdpOutcome::Expired),
                (Some(4), UdpOutcome::Submitted),
                (Some(5), UdpOutcome::Cutoff),
                (Some(6), UdpOutcome::Failed),
            ]
        );
        assert!(!batch.wants_write(retry));
        assert!(batch.cancel().completions.is_empty());
    }

    #[test]
    fn full_staging_does_not_consume_a_ticket_or_take_the_bytes() {
        let mut queue = UdpPacketQueue::with_capacity(1);
        let path = TxPath::from_tuple(create_test_addr(), create_test_addr());
        let mut last = None;
        for permit in 0..BATCH_SIZE {
            let TxOffer::Queued(ticket) =
                queue.submit_protected(path, vec![1], permit, UdpWindow::default())
            else {
                panic!("expected capacity for staged output");
            };
            last = Some(ticket);
        }
        let TxOffer::Full(bytes) =
            queue.submit_protected(path, vec![2], BATCH_SIZE, UdpWindow::default())
        else {
            panic!("expected the caller to retain its bytes");
        };
        assert_eq!(bytes, [2]);
        queue.discard();
        let TxOffer::Queued(next) =
            queue.submit_protected(path, bytes, BATCH_SIZE, UdpWindow::default())
        else {
            panic!("expected capacity after discarding");
        };
        let last = last.unwrap();
        assert_eq!(next.producer, last.producer);
        assert_eq!(next.sequence.get(), last.sequence.get() + 1);
    }

    #[test]
    fn future_packet_does_not_wait_for_write_and_cancels_once() {
        let now = Instant::now();
        let send_at = now + std::time::Duration::from_millis(2);
        let mut queue = UdpPacketQueue::<u8>::with_capacity(1);
        assert!(queue.push_scheduled(
            create_test_addr(),
            vec![1; 100],
            Some(1),
            UdpWindow {
                send_at: Some(send_at),
                deadline: None,
            }
        ));
        let mut output = UdpPacketQueue::with_capacity(1);
        assert!(output.push_back(create_test_addr(), vec![2]));
        assert!(!queue.transfer_to_empty(&mut output));
        output.discard();
        assert!(queue.transfer_to_empty(&mut output));
        assert!(queue.is_empty());
        let mut batch = UdpTxBatch::preallocated();
        assert!(batch.append_from(&mut output));
        assert_eq!(batch.next_deadline(now), Some(send_at));
        assert!(!batch.wants_write(now));
        let empty = batch.submit(
            now,
            |_| true,
            |offered| {
                assert!(offered.is_empty(), "future output must not be offered");
                SendReport {
                    accepted: 0,
                    stop: None,
                }
            },
        );
        assert!(empty.completions.is_empty());
        assert_eq!(
            outcomes(&batch.cancel()),
            [(Some(1), UdpOutcome::Cancelled)]
        );
        assert!(batch.cancel().completions.is_empty());
    }

    #[test]
    fn loaned_datagram_keeps_its_ticket_and_binding_until_settled() {
        let now = Instant::now();
        let initial = UdpBinding::allocate();
        let replacement = UdpBinding::allocate();
        let path = TxPath::from_tuple(create_test_addr(), create_test_addr());
        let deadline = now + std::time::Duration::from_millis(2);
        let datagram = |output| TxDatagram {
            output,
            path,
            window: UdpWindow {
                send_at: None,
                deadline: Some(deadline),
            },
            payload: b"original payload",
        };
        let mut slot = UdpTxSlot::default();
        let blocked = || Ok(DatagramSubmission::Blocked);
        let first = slot
            .submit_bound(initial, now, datagram(1), |_, _| blocked())
            .unwrap();
        assert_eq!(
            slot.submit_bound(initial, now, datagram(1), |_, _| blocked())
                .unwrap(),
            first
        );
        assert!(
            slot.submit_bound(initial, now, datagram(2), |_, _| panic!(
                "another output was offered"
            ))
            .is_err()
        );
        assert!(
            slot.submit_bound(replacement, now, datagram(1), |_, _| panic!(
                "output reached a replacement listener"
            ))
            .is_err()
        );
        assert!(slot.pending.is_none());

        let next = slot
            .submit_bound(replacement, now, datagram(2), |_, _| blocked())
            .unwrap();
        assert_ne!(next.0, first.0);
        assert!(
            slot.submit_bound(replacement, deadline, datagram(2), |_, _| panic!(
                "expired output was offered"
            ))
            .is_err()
        );
        assert!(slot.pending.is_none());
    }

    #[test]
    fn retained_output_never_reaches_a_replacement_listener() {
        let now = Instant::now();
        let initial = UdpBinding::allocate();
        let replacement = UdpBinding::allocate();
        let mut queue = UdpPacketQueue::with_capacity(1);
        let mut batch = UdpTxBatch::preallocated();
        assert!(queue.push_with_handoff(create_test_addr(), vec![1], Some(1)));
        assert!(batch.append_from(&mut queue));
        let blocked = batch.submit_bound(
            initial,
            now,
            |_| true,
            |_| SendReport {
                accepted: 0,
                stop: Some(SendStop::Blocked),
            },
        );
        assert!(blocked.completions.is_empty());
        let cutoff = batch.submit_bound(
            replacement,
            now,
            |_| true,
            |offered| {
                assert!(offered.is_empty(), "must not offer an old binding's output");
                SendReport {
                    accepted: 0,
                    stop: None,
                }
            },
        );
        assert_eq!(outcomes(&cutoff), [(Some(1), UdpOutcome::Cutoff)]);
        assert!(queue.push_with_handoff(create_test_addr(), vec![2], Some(2)));
        assert!(batch.append_from(&mut queue));
        let fresh = batch.submit_bound(
            replacement,
            now,
            |_| true,
            |offered| {
                assert_eq!(offered.len(), 1);
                SendReport {
                    accepted: 1,
                    stop: None,
                }
            },
        );
        assert_eq!(outcomes(&fresh), [(Some(2), UdpOutcome::Submitted)]);
    }

    fn outcomes(report: &UdpSubmission<u8>) -> Vec<(Option<u8>, UdpOutcome)> {
        report
            .completions
            .iter()
            .map(|entry| (entry.permit, entry.outcome))
            .collect()
    }
}
