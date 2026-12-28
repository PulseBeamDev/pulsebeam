//! One client DATA message is one Fabric datagram. The inner marker ends
//! an SDK record or picture. Relays use the outer DD without opening the
//! message; the receiving edge checks it against the original descriptor.
use super::{Packet, Publisher, SharedPacket};
use pulsebeam_core::{
    fabric::{Extension, ExtensionKind, FabricPacket, Header, Profile, canonical::Position},
    rtp_wire::ChannelPacket,
};
use pulsebeam_endpoint::client::datagram::{channel, low16};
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
