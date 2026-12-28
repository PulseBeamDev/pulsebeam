use pulsebeam_core::fabric::emission::{Emission, Opaque};
pub fn emission(facts: pulsebeam_proto::state::DataTrack) -> Option<Emission> {
    // SDK records and layered pictures have client-defined fragment
    // boundaries and a shared sample time. Neither is a Fabric datagram.

    let admission_clock = facts.clock_rate == pulsebeam_core::fabric::Profile::Opaque.clock_rate()
        && facts.topic_delivery.is_none()
        && !facts.require_descriptor;
    Emission::opaque(Opaque {
        clock_rate: facts.clock_rate,
        require_descriptor: facts.require_descriptor,
        dependency_descriptor: facts.dependency_descriptor,
        require_capture_time: facts.require_capture_time,
        capture_time: facts.capture_time,
        admission_clock,
        ordered: facts.topic_delivery == Some(pulsebeam_proto::state::DataDelivery::Ordered.into()),
        refreshable: facts.refreshable,
        portable_bytes: match facts.portable_bytes {
            Some(bytes) => Some(pulsebeam_proto::state::channel_limit(bytes)?),
            None => None,
        },
        low_delay: facts.low_delay,
    })
}
