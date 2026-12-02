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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Handoff {
    pub destination: crate::route::NodeTransportAddress,
    pub branch: crate::shard::router::FabricLocalBranch,
    pub ingress: Option<std::num::NonZeroU64>,
    pub id: u64,
}
