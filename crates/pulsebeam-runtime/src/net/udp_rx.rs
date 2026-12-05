use std::net::SocketAddr;

use pulsebeam_udp::{Ecn, ReceiveTime, ReceivedDatagram};

use super::{MAX_UDP_GSO_PAYLOAD_SIZE, UDP_MAX_GSO_SEGMENTS};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UdpMode {
    /// Standard `send_to` (Low latency, lower throughput)
    Scalar,
    /// Batch `sendmmsg`/GSO (Higher throughput, slight buffering latency)
    Batch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Transport {
    Udp(UdpMode),
}

#[derive(Debug, Clone)]
pub struct RecvPacketBatch {
    pub src: SocketAddr,
    pub dst: SocketAddr,
    pub buf: Vec<u8>,
    pub stride: usize,
    pub len: usize,
    pub transport: Transport,
    pub received_at: ReceiveTime,
    pub ecn: Option<Ecn>,

    pub offset: usize,
}

impl RecvPacketBatch {
    pub fn single(datagram: ReceivedDatagram<'_>) -> Self {
        Self::from_datagram(UdpMode::Scalar, datagram)
    }

    fn from_datagram(mode: UdpMode, datagram: ReceivedDatagram<'_>) -> Self {
        let len = datagram.payload.len();
        Self {
            src: datagram.source,
            dst: datagram.destination,
            buf: datagram.payload.to_vec(),
            stride: len.max(1),
            len,
            transport: Transport::Udp(mode),
            received_at: datagram.received_at,
            ecn: datagram.ecn,
            offset: 0,
        }
    }

    /// Return the populated aggregate, independent of the packet cursor.
    #[inline]
    pub fn data(&self) -> &[u8] {
        debug_assert!(self.len <= self.buf.len());
        self.buf.get(..self.len).unwrap_or_default()
    }

    #[inline]
    pub fn next_packet(&mut self) -> Option<&[u8]> {
        debug_assert_ne!(self.stride, 0);
        debug_assert!(self.len <= self.buf.len());
        debug_assert!(self.stride <= self.len.max(1));
        debug_assert!(self.offset <= self.len);
        if self.offset == self.len {
            return None;
        }
        let tail = self.len.min(self.offset.saturating_add(self.stride));
        debug_assert!(tail > self.offset);

        let buf = self.buf.get(self.offset..tail)?;
        self.offset = tail;
        Some(buf)
    }
}

/// One owned packet, independent of the socket's receive arena.
#[derive(Clone, Debug)]
pub struct OwnedUdpDatagram {
    source: SocketAddr,
    destination: SocketAddr,
    received_at: ReceiveTime,
    ecn: Option<Ecn>,
    payload: Box<[u8]>,
}

impl OwnedUdpDatagram {
    pub fn new(item: ReceivedDatagram<'_>) -> Self {
        Self {
            source: item.source,
            destination: item.destination,
            received_at: item.received_at,
            ecn: item.ecn,
            payload: item.payload.into(),
        }
    }

    pub fn received_at(&self) -> ReceiveTime {
        self.received_at
    }

    pub fn payload_mut(&mut self) -> &mut [u8] {
        &mut self.payload
    }

    pub fn as_received(&self) -> ReceivedDatagram<'_> {
        ReceivedDatagram {
            source: self.source,
            destination: self.destination,
            received_at: self.received_at,
            ecn: self.ecn,
            payload: &self.payload,
        }
    }
}

/// Copy accepted datagrams into bounded same-path receive aggregates.
pub fn append_udp(out: &mut Vec<RecvPacketBatch>, mode: UdpMode, datagram: ReceivedDatagram<'_>) {
    let len = datagram.payload.len();
    if mode == UdpMode::Batch
        && len > 0
        && let Some(previous) = out.last_mut()
        && previous.src == datagram.source
        && previous.dst == datagram.destination
        && previous.transport == Transport::Udp(mode)
        && previous.received_at == datagram.received_at
        && previous.ecn == datagram.ecn
        && previous.offset == 0
        && previous.stride == len
        && previous.len.div_ceil(previous.stride) < UDP_MAX_GSO_SEGMENTS
        && previous.len.saturating_add(len) <= MAX_UDP_GSO_PAYLOAD_SIZE
    {
        previous.buf.extend_from_slice(datagram.payload);
        previous.len = previous.len.saturating_add(len);
        return;
    }
    out.push(RecvPacketBatch::from_datagram(mode, datagram));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_udp_handoff_preserves_bounded_batches_and_arrival_identity() {
        let mut out = Vec::new();
        let payload = [7; 800];
        let datagram = ReceivedDatagram {
            source: SocketAddr::from(([127, 0, 0, 1], 1000)),
            destination: SocketAddr::from(([127, 0, 0, 1], 2000)),
            payload: &payload,
            received_at: ReceiveTime::now(),
            ecn: None,
        };
        for _ in 0..=UDP_MAX_GSO_SEGMENTS {
            append_udp(&mut out, UdpMode::Batch, datagram);
        }
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].len, payload.len() * UDP_MAX_GSO_SEGMENTS);
        assert_eq!(out[1].len, payload.len());
        assert_eq!(out[0].received_at, datagram.received_at);
        for _ in 0..UDP_MAX_GSO_SEGMENTS {
            assert_eq!(out[0].next_packet(), Some(payload.as_slice()));
        }
        assert!(out[0].next_packet().is_none());
        let later = ReceivedDatagram {
            received_at: ReceiveTime {
                monotonic: datagram.received_at.monotonic + std::time::Duration::from_nanos(1),
                ..datagram.received_at
            },
            ..datagram
        };
        append_udp(&mut out, UdpMode::Batch, later);
        assert_eq!(out.len(), 3);
        append_udp(
            &mut out,
            UdpMode::Batch,
            ReceivedDatagram {
                destination: SocketAddr::from(([127, 0, 0, 1], 3000)),
                ..later
            },
        );
        assert_eq!(out.len(), 4);
        append_udp(&mut out, UdpMode::Scalar, later);
        append_udp(&mut out, UdpMode::Scalar, later);
        assert_eq!(out.len(), 6);
        append_udp(&mut out, UdpMode::Batch, later);
        let marked = ReceivedDatagram {
            ecn: Some(Ecn::Ce),
            ..later
        };
        append_udp(&mut out, UdpMode::Batch, marked);
        assert_eq!(out.len(), 8);
        assert_eq!(out[6].ecn, None);
        assert_eq!(out[7].ecn, Some(Ecn::Ce));
        let owned = OwnedUdpDatagram::new(marked);
        let view = owned.as_received();
        assert_eq!(
            (
                view.source,
                view.destination,
                view.received_at,
                view.ecn,
                view.payload
            ),
            (
                marked.source,
                marked.destination,
                marked.received_at,
                marked.ecn,
                marked.payload
            )
        );
    }
}
