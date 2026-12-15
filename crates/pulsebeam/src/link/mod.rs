//! Provisioned peer sockets and trusted regional media operations.

mod control;
pub(crate) mod fabric_codec;
pub use control::Control;
pub(crate) mod wan_host;

use crate::route::NodeRouteAddress;
use pulsebeam_link::DeliveryTag;

pub(crate) const PEERS: usize = 64;

pub(crate) fn delivery_tag(address: NodeRouteAddress) -> DeliveryTag {
    DeliveryTag::from_raw((u64::from(address.epoch) << 32) | u64::from(address.route.get()))
}
