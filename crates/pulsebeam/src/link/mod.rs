//! SFU adapters for explicit Link provisioning and host-owned UDP delivery.

mod control;
pub use control::Control;
pub(crate) mod wan_host;

use crate::route::{NodeRouteAddress, RouteId};
use pulsebeam_link::DeliveryTag;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiveKind {
    Forward,
}

/// Local delivery after the Fabric WAN host accepts a peer image.
#[derive(Clone, Debug)]
pub(crate) struct WanDelivery {
    pub ingress: pulsebeam_link::FabricIngress,
    pub image: pulsebeam_fabric::wan::NetworkPacket,
}

pub(crate) fn delivery_tag(address: NodeRouteAddress) -> DeliveryTag {
    DeliveryTag::from_raw((u64::from(address.epoch) << 32) | u64::from(address.route.get()))
}

pub(crate) fn delivery_address(tag: DeliveryTag) -> Option<NodeRouteAddress> {
    let raw = tag.as_raw();
    let epoch = u16::try_from(raw >> 32).ok()?;
    let route = u32::try_from(raw & u64::from(u32::MAX)).ok()?;
    Some(NodeRouteAddress::new(RouteId::from_raw(route), epoch))
}
