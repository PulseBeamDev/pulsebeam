use std::{collections::VecDeque, net::SocketAddr};

use arrayvec::ArrayVec;
use pulsebeam_udp::{SendDatagram, SendReport, UdpSocket};

use super::{BATCH_SIZE, MAX_UDP_GSO_PAYLOAD_SIZE, MAX_UDP_PAYLOAD_SIZE};

/// Bounded participant staging for protected datagrams.
pub struct UdpPacketQueue<H> {
    max_segments: usize,
    packets: VecDeque<OwnedPacket<H>>,
}

pub struct UdpCompletion<H> {
    pub permit: H,
    pub accepted: bool,
    pub segment_size: usize,
}

pub struct UdpSubmission<H> {
    pub accepted: usize,
    pub completions: ArrayVec<UdpCompletion<H>, BATCH_SIZE>,
}

struct OwnedPacket<H> {
    dst: SocketAddr,
    contents: Vec<u8>,
    handoff: Option<H>,
}

impl<H: Copy> UdpPacketQueue<H> {
    pub fn with_capacity(max_segments: usize) -> Self {
        debug_assert_ne!(max_segments, 0);
        Self {
            max_segments,
            packets: VecDeque::with_capacity(max_segments),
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
        if self.is_full() {
            return false;
        }
        debug_assert!(!contents.is_empty(), "Pushed content must not be empty");
        debug_assert!(
            contents.len() <= MAX_UDP_GSO_PAYLOAD_SIZE,
            "Packet exceeds the maximum framed payload"
        );
        self.packets.push_back(OwnedPacket {
            dst,
            contents,
            handoff,
        });
        true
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

    pub fn pop_packet(&mut self) -> Option<(SocketAddr, Vec<u8>)> {
        self.packets
            .pop_front()
            .map(|packet| (packet.dst, packet.contents))
    }
}

#[derive(Clone, Copy)]
struct GsoPacketMeta<H> {
    dst: SocketAddr,
    segment_size: usize,
    start: usize,
    end: usize,
    handoff: Option<H>,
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
    arena: Vec<u8>,
    packets: ArrayVec<GsoPacketMeta<H>, BATCH_SIZE>,
    counters: UdpEgressCounters,
}

impl<H: Copy> UdpTxBatch<H> {
    pub fn preallocated() -> Self {
        Self {
            arena: Vec::with_capacity(BATCH_SIZE.saturating_mul(MAX_UDP_GSO_PAYLOAD_SIZE)),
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

        let dst = first.dst;
        let handoff = first.handoff;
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
            if packet.dst != dst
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
            dst,
            segment_size,
            start,
            end,
            handoff,
        });
        true
    }

    pub fn flush_checked(
        &mut self,
        socket: &mut UdpSocket,
        authorized: impl FnMut(H) -> bool,
    ) -> UdpSubmission<H> {
        self.submit(authorized, |packets| {
            let report = socket.try_send_batch(packets);
            if report.accepted < packets.len() {
                tracing::trace!(
                    accepted = report.accepted,
                    offered = packets.len(),
                    stop = ?report.stop,
                    "UDP egress suffix discarded"
                );
            }
            report
        })
    }

    pub fn submit(
        &mut self,
        mut authorized: impl FnMut(H) -> bool,
        send: impl FnOnce(&[SendDatagram<'_>]) -> SendReport,
    ) -> UdpSubmission<H> {
        let mut packets = ArrayVec::<SendDatagram<'_>, BATCH_SIZE>::new();
        let mut submitted = ArrayVec::<usize, BATCH_SIZE>::new();
        for (index, packet) in self.packets.iter().enumerate() {
            if packet.handoff.is_some_and(|handoff| !authorized(handoff)) {
                continue;
            }
            debug_assert!(packet.start < packet.end);
            debug_assert!(packet.end <= self.arena.len());
            debug_assert_ne!(packet.segment_size, 0);
            let Some(buf) = self.arena.get(packet.start..packet.end) else {
                debug_assert!(false, "queued packet escapes the arena");
                continue;
            };
            submitted.push(index);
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
        let accepted = if packets.is_empty() {
            0
        } else {
            send(&packets).accepted.min(packets.len())
        };
        drop(packets);
        let mut submission = UdpSubmission {
            accepted,
            completions: ArrayVec::new(),
        };
        let mut accepted_indexes = submitted.iter().take(accepted).copied().peekable();
        for (index, packet) in self.packets.iter().enumerate() {
            let accepted = accepted_indexes.next_if_eq(&index).is_some();
            if let Some(permit) = packet.handoff {
                submission.completions.push(UdpCompletion {
                    permit,
                    accepted,
                    segment_size: packet.segment_size,
                });
            }
            let bytes = packet.end.saturating_sub(packet.start) as u64;
            let datagrams = packet
                .end
                .saturating_sub(packet.start)
                .div_ceil(packet.segment_size) as u64;
            if accepted {
                self.counters.submitted_bytes = self.counters.submitted_bytes.saturating_add(bytes);
                self.counters.submitted_datagrams =
                    self.counters.submitted_datagrams.saturating_add(datagrams);
            } else {
                self.counters.discarded_bytes = self.counters.discarded_bytes.saturating_add(bytes);
                self.counters.discarded_datagrams =
                    self.counters.discarded_datagrams.saturating_add(datagrams);
            }
        }
        self.packets.clear();
        self.arena.clear();
        submission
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
                .map(|value| (value.permit, value.accepted))
                .collect::<Vec<_>>(),
            [(1, false), (2, true), (3, false)]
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

        let mut batch = UdpTxBatch::preallocated();
        assert!(batch.append_from(&mut packets));
        assert!(batch.append_from(&mut packets));
        assert!(batch.append_from(&mut packets));

        assert_eq!(&batch.arena[0..500], &[1; 500]);
        assert_eq!(&batch.arena[500..1100], &[2; 600]);
        assert_eq!(&batch.arena[1100..1700], &[3; 600]);
        assert_eq!(batch.packets[2].dst, other);
    }
}
