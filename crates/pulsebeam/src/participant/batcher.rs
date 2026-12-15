use super::transport::Ingress;
use arrayvec::ArrayVec;
use pulsebeam_runtime::{net, sync::oneshot};
use std::{collections::VecDeque, net::SocketAddr};

#[derive(Default)]
pub(crate) struct UdpWork {
    control: VecDeque<(SocketAddr, Vec<u8>, Ingress)>,
    // A protected media handoff ends the RTC turn until its receipt is resolved.
    media: Option<(pulsebeam_udp::SendEntry, MediaWrite)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Handoff {
    pub scope: pulsebeam_rtc::MediaScope,
    pub id: u64,
}

pub(crate) struct TcpFrame {
    pub handoff: Handoff,
    pub grant: Option<crate::route::fabric::subscriber::Subscriber>,
    pub cutoff: Option<crate::shard_update::PacketCutoff>,
}

struct MediaWrite {
    permit: crate::fabric::WritePermit,
    done: oneshot::Sender<bool>,
}

impl UdpWork {
    pub(crate) fn offer(self, writer: &pulsebeam_queue::Sender<Self>) {
        // Refusal drops the media completion, resolving the outstanding handoff as unsent.
        if !self.is_empty() && writer.try_send(self).is_err() {
            metrics::counter!("udp_writer_refused").increment(1);
        }
    }

    pub(super) fn push_control(
        &mut self,
        owner: &Ingress,
        dst: SocketAddr,
        contents: Vec<u8>,
    ) -> bool {
        if !self.admits(&contents) {
            return false;
        }
        self.control.push_back((dst, contents, owner.clone()));
        true
    }

    pub(super) fn push_media(
        &mut self,
        dst: SocketAddr,
        contents: Vec<u8>,
        permit: crate::fabric::WritePermit,
    ) -> Option<oneshot::Receiver<bool>> {
        if !self.admits(&contents) {
            return None;
        }
        let (done, receipt) = oneshot::channel();
        self.media = Some((
            pulsebeam_udp::SendEntry::new(dst, contents),
            MediaWrite { permit, done },
        ));
        Some(receipt)
    }

    fn admits(&self, contents: &[u8]) -> bool {
        !self.is_full()
            && !contents.is_empty()
            && contents.len() <= usize::from(pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES)
    }

    pub fn is_full(&self) -> bool {
        self.media.is_some() || self.control.len() >= net::BATCH_SIZE
    }

    pub fn discard(&mut self) {
        *self = Self::default();
    }

    pub fn is_empty(&self) -> bool {
        self.media.is_none() && self.control.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn into_control(self) -> impl Iterator<Item = (SocketAddr, Vec<u8>)> {
        assert!(self.media.is_none());
        self.control.into_iter().map(|(dst, bytes, _)| (dst, bytes))
    }
}

enum Submission {
    Control(Ingress),
    Media(MediaWrite),
}

impl Submission {
    fn live(&self) -> bool {
        match self {
            Self::Control(endpoint) => !endpoint.is_closed(),
            Self::Media(write) => !write.done.is_closed() && write.permit.is_live(),
        }
    }
}

pub(crate) struct UdpBatch {
    max_segments: usize,
    packets: ArrayVec<(pulsebeam_udp::SendEntry, Submission), { net::BATCH_SIZE }>,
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
            let Some((dst, contents, owner)) = work.control.pop_front() else {
                if let Some((entry, write)) = work.media.take() {
                    self.packets.push((entry, Submission::Media(write)));
                }
                return true;
            };
            let mut entry = pulsebeam_udp::SendEntry::new(dst, contents);
            while let Some((dst, payload, _)) = work.control.front()
                && entry.try_append(*dst, payload, self.max_segments)
            {
                work.control.pop_front();
            }
            self.packets.push((entry, Submission::Control(owner)));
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
            if handoff.live() {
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
            if let Submission::Media(write) = handoff {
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
        let mut batch = UdpBatch::new(4);
        let (writer, mut queued) = pulsebeam_queue::bounded(std::num::NonZeroUsize::MIN);
        let mut stage = |byte, permit| {
            let mut work = UdpWork::default();
            let receipt = work.push_media(addr, vec![byte; 400], permit).unwrap();
            assert!(work.is_full());
            work.offer(&writer);
            assert!(batch.fill(&mut queued.try_recv().unwrap()));
            receipt
        };
        let (revoked, _, _old) = crate::fabric::WritePermit::fixture();
        let (stopped, controller, _endpoint) = crate::fabric::WritePermit::fixture();
        let (current, _, _new) = crate::fabric::WritePermit::fixture();
        let mut stopped_receipt = stage(9, stopped);
        let mut first = stage(1, revoked.clone());
        let mut second = stage(2, current.clone());
        let cancelled = stage(0, current.clone());
        let mut third = stage(3, current.clone());
        let mut work = UdpWork::default();
        let (old, inbox) = crate::participant::transport::ingress(std::task::Waker::noop().clone());
        assert!(work.push_control(&old, addr, vec![0; 400]));
        work.offer(&writer);
        let mut work = UdpWork::default();
        let mut refusal = work.push_media(addr, vec![8; 400], current).unwrap();
        work.offer(&writer);
        assert!(matches!(
            refusal.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        let mut work = queued.try_recv().unwrap();
        assert!(batch.fill(&mut work));
        drop(inbox);
        let (live, _inbox) =
            crate::participant::transport::ingress(std::task::Waker::noop().clone());
        assert!(work.push_control(&live, addr, vec![4; 400]));
        assert!(work.push_control(&live, addr, vec![5; 400]));
        assert!(batch.fill(&mut work));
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
