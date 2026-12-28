//! One client DATA message is one Fabric datagram. The inner marker ends
//! an SDK record or picture. Relays use the outer DD without opening the
//! message; the receiving edge checks it against the original descriptor.
use super::{Packet, Publisher, SharedPacket};
use pulsebeam_core::{
    fabric::{Extension, ExtensionKind, FabricPacket, Header, Profile, canonical::Position},
    rtp_wire::ChannelPacket,
};
use pulsebeam_core::{
    fabric::{OwnedPacket, emission::Emission},
    packet::RtpPacket,
    rtp_wire::PrimaryRtp,
};
use pulsebeam_proto::data_endpoint::{SCTP_ACT_ID, SCTP_DD_ID, SCTP_RTP_PAYLOAD_TYPE};
use pulsebeam_runtime::time::Instant;

impl Publisher {
    pub(crate) fn publish_datagram(
        &self,
        position: Position,
        arrival: Instant,
        bytes: Vec<u8>,
        descriptor: Option<&[u8]>,
    ) {
        let Some(clock) = &self.datagram_clock else {
            return;
        };
        let dd = descriptor
            .filter(|_| self.origin().emission().selects_dd_encoding())
            .map(|value| Extension {
                kind: ExtensionKind::DependencyDescriptor,
                value,
            });
        let Ok(image) = FabricPacket::new(
            Header {
                profile: Profile::Opaque,
                position,
                marker: true,
                timestamp: clock.timestamp(Instant::now().into_std()),
            },
            dd.as_slice(),
            bytes.into(),
        ) else {
            return;
        };
        self.publish(Packet::local(image, position.get(), arrival).into());
    }

    pub(crate) fn publish_rtp(&self, packet: SharedPacket, ssrc: u32) {
        let emission = self.origin().emission();
        if emission.datagram_limit().is_none() {
            self.publish(packet);
            return;
        }
        // An RTP endpoint that offered portable DATA has the same application
        // format as a channel writer. Apply its negotiated budget before fanout.
        let Some(wire) = channel(emission, ssrc) else {
            return;
        };
        let image = &packet.image;
        let header = image.header();
        let mut inner = ChannelPacket {
            sequence: low16(header.position),
            timestamp: header.timestamp,
            marker: header.marker,
            payload: image.payload(),
            ..Default::default()
        };
        for ext in image.extensions() {
            match ext.kind {
                ExtensionKind::DependencyDescriptor => inner.descriptor = Some(ext.value),
                ExtensionKind::AbsoluteCaptureTime => inner.capture_time = Some(ext.value),
                _ => return,
            }
        }
        let mut bytes = Vec::with_capacity(wire.wire_budget());
        if wire.write(inner, &mut bytes) {
            self.publish_datagram(header.position, packet.arrival, bytes, inner.descriptor);
        }
    }
}

fn channel(emission: Emission, ssrc: u32) -> Option<PrimaryRtp> {
    PrimaryRtp::new(ssrc, SCTP_RTP_PAYLOAD_TYPE, emission.datagram_limit()?)?
        .with_metadata(SCTP_DD_ID, SCTP_ACT_ID)
}

pub(super) fn client_image(emission: Emission, image: &OwnedPacket) -> Option<OwnedPacket> {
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

fn channel_image<P: AsRef<[u8]>>(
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

fn low16(position: Position) -> u16 {
    let [lo, hi, ..] = position.get().to_le_bytes();
    u16::from_le_bytes([lo, hi])
}
