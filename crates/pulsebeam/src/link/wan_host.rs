//! Application delivery adapter for the protected Fabric WAN socket service.

use std::{io, net::SocketAddr, num::NonZeroU64};

use pulsebeam_fabric::wan::{NetworkPacket, service as fabric};
use pulsebeam_link::{DeliveryTag, FabricIngress};
use pulsebeam_runtime::{sync::CancellationToken, time::Instant};

use crate::{route::NodeRouteAddress, shard::worker::ShardFrame};

#[cfg(test)]
mod egress;
#[cfg(feature = "sim")]
mod sim;
#[cfg(all(test, target_os = "linux", not(feature = "sim")))]
mod tests;

#[cfg(test)]
pub(crate) use egress::SendFixture;
pub(crate) use pulsebeam_fabric::wan::{
    WarmFence,
    egress::{ParentSend, PendingTx, SendParent, SendPolicy, WanTx},
    service::{Error, MAX_EPOCH_WINDOWS, ReceiveActivity, WarmReceive, WarmRepairPacket},
};
#[cfg(all(test, target_os = "linux", not(feature = "sim")))]
pub(crate) use tests::live_send_fixture;

pub(crate) struct ShardDelivery;

impl fabric::Delivery for ShardDelivery {
    type Address = NodeRouteAddress;
    type Frame = ShardFrame;

    fn tag(address: NodeRouteAddress) -> DeliveryTag {
        super::delivery_tag(address)
    }

    fn frame(ingress: FabricIngress, image: NetworkPacket) -> ShardFrame {
        ShardFrame::FabricWanImage { ingress, image }
    }
}

pub(crate) type ChildInstall<T> = fabric::ChildInstall<ShardDelivery, T>;
pub(crate) type Commands = fabric::Commands<ShardDelivery>;
pub(crate) type Provisioner = fabric::Provisioner<ShardDelivery>;
pub(crate) type ReceiveCommand = fabric::ReceiveCommand<ShardDelivery>;

pub(crate) struct Service(fabric::Service<ShardDelivery>);

impl Service {
    pub(crate) async fn bind(
        address: SocketAddr,
        origin: Instant,
        protected_egress_bps: Option<NonZeroU64>,
    ) -> io::Result<(Self, Provisioner)> {
        #[cfg(feature = "sim")]
        let hooks = sim::HOOKS;
        #[cfg(not(feature = "sim"))]
        let hooks = fabric::SocketHooks::default();
        let (service, provisioner) =
            fabric::Service::bind(address, origin, protected_egress_bps, hooks).await?;
        Ok((Self(service), provisioner))
    }

    #[cfg(all(test, target_os = "linux", not(feature = "sim")))]
    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.0.local_addr()
    }

    pub(crate) async fn run(self, shutdown: CancellationToken) -> io::Result<()> {
        self.0.run(shutdown).await
    }
}
