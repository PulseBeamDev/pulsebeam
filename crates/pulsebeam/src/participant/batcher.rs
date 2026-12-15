use arrayvec::ArrayVec;
use pulsebeam_runtime::net;
use std::{collections::VecDeque, net::SocketAddr};

#[derive(Default)]
pub(crate) struct UdpWork {
    packets: VecDeque<OwnedPacket>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Handoff {
    pub participant: crate::keys::ParticipantHandle,
    pub scope: pulsebeam_rtc::MediaScope,
    pub id: u64,
}

pub(crate) struct Submission {
    pub accepted: usize,
    pub handoffs: ArrayVec<(Handoff, bool), { net::BATCH_SIZE }>,
}

type MediaWrite = (Handoff, crate::fabric::WritePermit);

struct OwnedPacket {
    dst: SocketAddr,
    contents: Vec<u8>,
    handoff: Option<MediaWrite>,
}

impl UdpWork {
    pub fn push_back(&mut self, dst: SocketAddr, contents: Vec<u8>) -> bool {
        self.push_with_handoff(dst, contents, None)
    }

    pub(crate) fn push_with_handoff(
        &mut self,
        dst: SocketAddr,
        contents: Vec<u8>,
        handoff: Option<MediaWrite>,
    ) -> bool {
        if self.is_full()
            || contents.is_empty()
            || contents.len() > usize::from(pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES)
        {
            return false;
        }
        self.packets.push_back(OwnedPacket {
            dst,
            contents,
            handoff,
        });
        true
    }

    pub fn is_full(&self) -> bool {
        self.packets.len() >= net::BATCH_SIZE
    }

    pub fn discard(&mut self) {
        self.packets.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn pop_packet(&mut self) -> Option<(SocketAddr, Vec<u8>)> {
        self.packets
            .pop_front()
            .map(|packet| (packet.dst, packet.contents))
    }
}

pub(crate) struct UdpBatch {
    max_segments: usize,
    packets: ArrayVec<(pulsebeam_udp::SendEntry, Option<MediaWrite>), { net::BATCH_SIZE }>,
}

impl UdpBatch {
    pub(crate) fn new(max_segments: usize) -> Self {
        Self {
            max_segments,
            packets: ArrayVec::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    pub(crate) fn fill(&mut self, work: &mut UdpWork) -> bool {
        while !self.packets.is_full() {
            let Some(first) = work.packets.pop_front() else {
                return true;
            };
            let mut entry = pulsebeam_udp::SendEntry::new(first.dst, first.contents);
            // Each revocable write needs its own authorization and completion.
            if first.handoff.is_none() {
                while let Some(next) = work.packets.front()
                    && next.handoff.is_none()
                    && entry.try_append(next.dst, &next.contents, self.max_segments)
                {
                    work.packets.pop_front();
                }
            }
            self.packets.push((entry, first.handoff));
        }
        work.is_empty()
    }

    pub(crate) fn flush_checked(
        &mut self,
        socket: &mut pulsebeam_udp::UdpSocket,
        authorized: impl FnMut(Handoff) -> bool,
    ) -> Submission {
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
            report.accepted
        })
    }

    pub(crate) fn submit(
        &mut self,
        mut authorized: impl FnMut(Handoff) -> bool,
        send: impl FnOnce(&[pulsebeam_udp::SendDatagram<'_>]) -> usize,
    ) -> Submission {
        let mut packets = ArrayVec::<pulsebeam_udp::SendDatagram<'_>, { net::BATCH_SIZE }>::new();
        let mut offered = [None; net::BATCH_SIZE];
        for ((entry, handoff), included) in self.packets.iter().zip(&mut offered) {
            if handoff
                .as_ref()
                .is_none_or(|(ticket, permit)| permit.is_live() && authorized(*ticket))
            {
                *included = Some(packets.len());
                packets.push(entry.datagram());
            }
        }
        let accepted = if packets.is_empty() {
            0
        } else {
            send(&packets).min(packets.len())
        };
        drop(packets);
        let mut submission = Submission {
            accepted,
            handoffs: ArrayVec::new(),
        };
        for ((_entry, handoff), index) in self.packets.drain(..).zip(offered) {
            let committed = index.is_some_and(|i| i < accepted);
            if let Some((handoff, _)) = handoff {
                submission.handoffs.push((handoff, committed));
                #[cfg(feature = "sim")]
                if committed {
                    crate::sim_metrics::record_fabric_udp_submission(
                        _entry.datagram().payload.len(),
                    );
                }
            }
        }
        submission
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[test]
    fn revocation_and_a_short_udp_prefix_resolve_exact_handoffs() {
        let participant = slotmap::SlotMap::with_key().insert(());
        let scope = pulsebeam_rtc::MediaScope::new(std::num::NonZeroU128::MIN);
        let ticket = |id| Handoff {
            participant,
            scope,
            id,
        };
        let addr = create_test_addr();
        let mut queue = UdpWork::default();
        let (revoked, _old) = crate::fabric::WritePermit::fixture();
        let (current, _new) = crate::fabric::WritePermit::fixture();
        for id in 1..=3 {
            assert!(queue.push_with_handoff(
                addr,
                vec![u8::try_from(id).unwrap(); 400],
                Some((
                    ticket(id),
                    if id == 1 {
                        revoked.clone()
                    } else {
                        current.clone()
                    }
                ))
            ));
        }
        assert!(queue.push_back(addr, vec![4; 400]));
        assert!(queue.push_back(addr, vec![5; 400]));
        let mut batch = UdpBatch::new(4);
        assert!(batch.fill(&mut queue));
        revoked.authority.revoke();
        let result = batch.submit(
            |_| true,
            |offered| {
                assert_eq!(offered.len(), 3);
                assert_eq!(offered[0].payload, [2; 400]);
                assert_eq!(offered[1].payload, [3; 400]);
                assert_eq!(offered[2].gso_segment_size.unwrap().get(), 400);
                1
            },
        );
        assert_eq!(result.accepted, 1);
        assert_eq!(
            result.handoffs.as_slice(),
            &[(ticket(1), false), (ticket(2), true), (ticket(3), false)]
        );
        assert!(batch.is_empty());
    }

    fn create_test_addr() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080)
    }
}
