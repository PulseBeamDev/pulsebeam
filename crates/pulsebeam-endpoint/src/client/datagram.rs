use pulsebeam_core::fabric::emission::{Emission, Opaque};
use pulsebeam_core::{
    fabric::{
        Extension, ExtensionKind, FabricPacket, Header, OwnedPacket, Profile, canonical::Position,
    },
    packet::RtpPacket,
    rtp_wire::{ChannelPacket, PrimaryRtp},
};
use pulsebeam_proto::data_endpoint::{SCTP_ACT_ID, SCTP_DD_ID, SCTP_RTP_PAYLOAD_TYPE};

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
pub fn channel(emission: Emission, ssrc: u32) -> Option<PrimaryRtp> {
    PrimaryRtp::new(ssrc, SCTP_RTP_PAYLOAD_TYPE, emission.datagram_limit()?)?
        .with_metadata(SCTP_DD_ID, SCTP_ACT_ID)
}

pub fn client_image(emission: Emission, image: &OwnedPacket) -> Option<OwnedPacket> {
    // The inner SSRC is a sender-local coordinate, never a lookup key.
    // The authenticated publication and installed match select the output.
    let bytes = image.shared_payload();
    let ssrc = RtpPacket::parse(&bytes).ok()?.ssrc();
    let mut inner = channel(emission, ssrc)?.parse(&bytes).ok()?;
    if emission.admission_clock && inner.descriptor.is_none() {
        inner.marker = true;
        inner.timestamp = image.header().timestamp;
    }
    let position = image.header().position;
    if inner.sequence != low16(position) || inner.payload.is_empty() {
        return None;
    }
    if emission.selects_dd_encoding() && image.extensions().next()?.value != inner.descriptor? {
        return None;
    }
    let mut packet = channel_image(position, inner, bytes.slice_ref(inner.payload))?;
    if emission.selects_dd_encoding()
        && let Ok(dd) = image.dependencies()
    {
        packet = packet.with_target_count(dd.count()).ok()?;
    }
    emission.accepts(&packet).then_some(packet)
}

pub fn channel_image<P: AsRef<[u8]>>(
    position: Position,
    inner: ChannelPacket<'_>,
    payload: P,
) -> Option<FabricPacket<P>> {
    let mut extensions = arrayvec::ArrayVec::<_, 2>::new();
    if let Some(value) = inner.descriptor {
        extensions.push(Extension {
            kind: ExtensionKind::DependencyDescriptor,
            value,
        });
    }
    if let Some(value) = inner.capture_time {
        extensions.push(Extension {
            kind: ExtensionKind::AbsoluteCaptureTime,
            value,
        });
    }
    FabricPacket::new(
        Header {
            profile: Profile::Opaque,
            position,
            marker: inner.marker,
            timestamp: inner.timestamp,
        },
        &extensions,
        payload,
    )
    .ok()
}

pub fn low16(position: Position) -> u16 {
    let [lo, hi, ..] = position.get().to_le_bytes();
    u16::from_le_bytes([lo, hi])
}
