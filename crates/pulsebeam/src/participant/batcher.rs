use pulsebeam_runtime::net::{UdpPacketQueue, UdpTxBatch};

pub(crate) type OwnedPacketQueue = UdpPacketQueue<Handoff>;
pub(crate) type GsoSendBatch = UdpTxBatch<Handoff>;

pub(crate) enum AppendStatus {
    Drained,
    Full,
}

pub(crate) trait NetworkEgress {
    fn append_udp(&mut self, packets: &mut OwnedPacketQueue) -> AppendStatus;
    fn flush(&mut self) -> bool;
}

impl NetworkEgress for GsoSendBatch {
    fn append_udp(&mut self, packets: &mut OwnedPacketQueue) -> AppendStatus {
        while !self.is_full() && self.append_from(packets) {}
        if packets.is_empty() {
            AppendStatus::Drained
        } else {
            AppendStatus::Full
        }
    }

    fn flush(&mut self) -> bool {
        // Submission and its authorization occur outside the connection turn.
        false
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Handoff {
    pub destination: crate::route::NodeTransportAddress,
    pub branch: crate::shard::router::FabricLocalBranch,
    pub ingress: Option<std::num::NonZeroU64>,
    pub id: u64,
}
