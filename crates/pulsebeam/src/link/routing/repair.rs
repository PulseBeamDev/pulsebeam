use crate::route::NodeRouteAddress;

pub(crate) use pulsebeam_fabric::wan::repair::{
    Admission, Demand, MAX_REPAIR_LIFETIME, RepairIngress, RepairRoute, supports_media_refresh,
};

pub(crate) type Interest = pulsebeam_fabric::wan::repair::Interest<NodeRouteAddress>;
pub(crate) type InterestEvent = pulsebeam_fabric::wan::repair::InterestEvent<NodeRouteAddress>;
pub(crate) type MediaInterest = pulsebeam_fabric::wan::repair::MediaInterest<NodeRouteAddress>;
pub(crate) type MediaRepairChild =
    pulsebeam_fabric::wan::repair::MediaRepairChild<NodeRouteAddress>;
pub(crate) type RepairChild = pulsebeam_fabric::wan::repair::RepairChild<NodeRouteAddress>;
