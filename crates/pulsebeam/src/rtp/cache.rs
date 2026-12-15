use crate::rtp::RtpPacket;

/// Ring capacity. Must be a power of two so `seq & PACKET_WINDOW_MASK` indexes a slot.
pub(crate) const PACKET_WINDOW_CAPACITY: usize = 512;
const PACKET_WINDOW_MASK: u64 = (PACKET_WINDOW_CAPACITY - 1) as u64;
const _: () = assert!(PACKET_WINDOW_CAPACITY.is_power_of_two());
#[derive(Debug)]
pub(crate) struct PacketWindow {
    ring: Box<[Option<RtpPacket>]>,
    newest_seq: Option<u64>,
}

impl Default for PacketWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl PacketWindow {
    pub(crate) fn new() -> Self {
        Self {
            ring: std::iter::repeat_with(|| None)
                .take(PACKET_WINDOW_CAPACITY)
                .collect(),
            newest_seq: None,
        }
    }

    pub(crate) fn push(&mut self, pkt: RtpPacket) -> Option<RtpPacket> {
        let seq = *pkt.seq_no;
        if let Some(newest) = self.newest_seq
            && seq.wrapping_add(PACKET_WINDOW_CAPACITY as u64) <= newest
        {
            return Some(pkt);
        }

        let index = (seq & PACKET_WINDOW_MASK) as usize;
        let Some(slot) = self.ring.get_mut(index) else {
            return Some(pkt);
        };
        *slot = Some(pkt);
        self.newest_seq = Some(self.newest_seq.map_or(seq, |n| n.max(seq)));
        None
    }

    pub(crate) fn take_all_sorted(&mut self) -> Vec<RtpPacket> {
        let mut packets: Vec<_> = self.ring.iter_mut().filter_map(Option::take).collect();
        packets.sort_unstable_by_key(|pkt| *pkt.seq_no);
        self.newest_seq = None;
        packets
    }

    pub(crate) fn clear(&mut self) {
        for slot in &mut self.ring {
            *slot = None;
        }
        self.newest_seq = None;
    }
}
