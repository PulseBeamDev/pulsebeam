use arrayvec::ArrayVec;
use pulsebeam_runtime::{net, sync::oneshot};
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

struct MediaWrite {
    permit: crate::fabric::WritePermit,
    done: oneshot::Sender<bool>,
}

struct OwnedPacket {
    dst: SocketAddr,
    contents: Vec<u8>,
    handoff: Option<MediaWrite>,
}

impl UdpWork {
    pub fn push_back(&mut self, dst: SocketAddr, contents: Vec<u8>) -> bool {
        self.push(dst, contents, None)
    }

    pub(super) fn push_media(
        &mut self,
        dst: SocketAddr,
        contents: Vec<u8>,
        permit: crate::fabric::WritePermit,
    ) -> Option<oneshot::Receiver<bool>> {
        let (done, receipt) = oneshot::channel();
        self.push(dst, contents, Some(MediaWrite { permit, done }))
            .then_some(receipt)
    }

    fn push(&mut self, dst: SocketAddr, contents: Vec<u8>, handoff: Option<MediaWrite>) -> bool {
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

    pub(crate) fn flush_checked(&mut self, socket: &mut pulsebeam_udp::UdpSocket) -> usize {
        self.submit(|packets| {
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
        send: impl FnOnce(&[pulsebeam_udp::SendDatagram<'_>]) -> usize,
    ) -> usize {
        let mut packets = ArrayVec::<pulsebeam_udp::SendDatagram<'_>, { net::BATCH_SIZE }>::new();
        let mut offered = [None; net::BATCH_SIZE];
        for ((entry, handoff), included) in self.packets.iter().zip(&mut offered) {
            if handoff
                .as_ref()
                .is_none_or(|write| !write.done.is_closed() && write.permit.is_live())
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
        for ((_entry, handoff), index) in self.packets.drain(..).zip(offered) {
            let committed = index.is_some_and(|i| i < accepted);
            if let Some(write) = handoff {
                let _ = write.done.send(committed);
                #[cfg(feature = "sim")]
                if committed {
                    crate::sim_metrics::record_fabric_udp_submission(
                        _entry.datagram().payload.len(),
                    );
                }
            }
        }
        accepted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[test]
    fn revocation_and_a_short_udp_prefix_resolve_exact_handoffs() {
        let addr = create_test_addr();
        let mut queue = UdpWork::default();
        let (revoked, _, _old) = crate::fabric::WritePermit::fixture();
        let (stopped, controller, _endpoint) = crate::fabric::WritePermit::fixture();
        let mut stopped_receipt = queue.push_media(addr, vec![9; 400], stopped).unwrap();
        let (current, _, _new) = crate::fabric::WritePermit::fixture();
        let mut first = queue
            .push_media(addr, vec![1; 400], revoked.clone())
            .unwrap();
        let mut second = queue
            .push_media(addr, vec![2; 400], current.clone())
            .unwrap();
        let cancelled = queue
            .push_media(addr, vec![0; 400], current.clone())
            .unwrap();
        let mut third = queue.push_media(addr, vec![3; 400], current).unwrap();
        assert!(queue.push_back(addr, vec![4; 400]));
        assert!(queue.push_back(addr, vec![5; 400]));
        let mut batch = UdpBatch::new(4);
        assert!(batch.fill(&mut queue));
        revoked.authority.revoke();
        controller.stop_execution();
        drop(cancelled);
        let accepted = batch.submit(|offered| {
            assert_eq!(offered.len(), 3);
            assert_eq!(offered[0].payload, [2; 400]);
            assert_eq!(offered[1].payload, [3; 400]);
            assert_eq!(offered[2].gso_segment_size.unwrap().get(), 400);
            1
        });
        assert_eq!(accepted, 1);
        assert_eq!(stopped_receipt.try_recv(), Ok(false));
        assert_eq!(first.try_recv(), Ok(false));
        assert_eq!(second.try_recv(), Ok(true));
        assert_eq!(third.try_recv(), Ok(false));
        assert!(batch.is_empty());
    }

    fn create_test_addr() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080)
    }
}
