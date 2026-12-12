//! Host-driven packet client. Take scopes from the admitted bindings. Feed each
//! primary to any combination of these consumers, then drain on input or deadline.
//! The host runs the protected pump and retains rejected packets for retry.

use std::time::{Duration, Instant};

use pulsebeam_agent_lite::{
    assembly::{Assembler, Discontinuity},
    bindings::{MediaScope, Primary, RejectedRtp, RtpExtension, RtpPacket, RtpPayload, Sender},
    h264, jitter,
    media::{
        H264, PacketBudget,
        descriptor::{
            self, DecodeTargetIndication, DependencyDescriptor, FrameDependencyTemplate,
            TemplateDependencyStructure,
        },
    },
};

/// The caller maps sampling time. Only the destination owns the new RTP identity.
pub fn forward(
    sender: Sender<'_>,
    at: Instant,
    input: &RtpPacket,
    timestamp: u32,
) -> Result<(), RejectedRtp<RtpPayload>> {
    let mut output = input.forward_payload();
    output.timestamp = timestamp;
    sender.submit(at, output)
}

pub type Released = jitter::Output<MediaScope, RtpPacket, Instant>;

/// For Opus the released payload already is the encoded sample.
pub struct Ordered(jitter::Buffer<MediaScope, RtpPacket, Instant>);

impl Ordered {
    pub fn new(scope: MediaScope) -> Self {
        Self(jitter::Buffer::new(scope, jitter::Limits::default()))
    }

    pub fn push(
        &mut self,
        at: Instant,
        input: &Primary<'_>,
    ) -> jitter::Push<MediaScope, RtpPacket, Instant> {
        self.0
            .push_with_policy(at, input.jitter_input(), |_, latest| latest)
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.0.deadline()
    }

    pub fn poll(&mut self, at: Instant) -> Result<Option<Released>, jitter::ClockWentBackwards> {
        self.0.poll(at)
    }
}

/// First independent frame of a single-target H.264 source. Pass each result
/// to Sender::submit and keep it on WouldBlock before advancing the iterator.
pub fn keyframe(
    budget: PacketBudget,
    timestamp: u32,
    annex_b: Vec<u8>,
) -> Result<impl Iterator<Item = Result<RtpPayload, descriptor::WriteError>>, &'static str> {
    let packets = H264::new(budget)
        .ok_or("insufficient H.264 payload budget")?
        .packetize(0, timestamp, annex_b)
        .map_err(|_| "invalid access unit")?;
    let template = FrameDependencyTemplate {
        dtis: [DecodeTargetIndication::Switch].into_iter().collect(),
        ..Default::default()
    };
    let facts = DependencyDescriptor {
        frame_dependencies: template.clone(),
        attached_structure: Some(Box::new(TemplateDependencyStructure {
            decode_target_count: 1,
            templates: [template].into_iter().collect(),
            ..Default::default()
        })),
        ..Default::default()
    };
    let mut writer = descriptor::Publisher::new(0);
    Ok(packets.map(move |packet| {
        let dd = writer.write(&packet, packet.first.then_some(&facts))?;
        Ok(RtpPayload {
            timestamp: packet.timestamp,
            marker: packet.marker,
            payload: packet.payload.into(),
            extensions: vec![RtpExtension {
                uri: descriptor::WEBRTC_URI.into(),
                value: dd.as_bytes().to_vec().into(),
            }],
        })
    }))
}

struct Fragment(RtpPacket);

impl AsRef<[u8]> for Fragment {
    fn as_ref(&self) -> &[u8] {
        &self.0.payload
    }
}

/// Assemble only contiguous, descriptor-framed pictures. The codec-specific
/// step converts the completed RTP fragments back to an Annex B access unit.
pub struct Pictures(Assembler<MediaScope, Fragment, Instant>);

impl Pictures {
    pub fn new(scope: MediaScope) -> Self {
        Self(Assembler::new(
            scope,
            jitter::Usage {
                packets: 64,
                bytes: 80_000,
            },
            Duration::from_millis(250),
        ))
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.0.deadline()
    }

    pub fn poll(
        &mut self,
        at: Instant,
        released: Option<Released>,
    ) -> Result<Option<h264::AccessUnit>, Discontinuity> {
        let input = match released {
            Some(Released::Packet { input, .. }) => input,
            Some(Released::Gap { sequence, .. }) => return Err(self.0.gap(sequence)),
            None => {
                self.0.poll(at)?;
                return Ok(None);
            }
        };
        let marker = input.packet.header.marker;
        let dd = input
            .packet
            .extensions
            .iter()
            .find(|ext| ext.uri.as_ref() == descriptor::WEBRTC_URI)
            .map(|ext| ext.value.clone())
            .unwrap_or_default();
        let fragment = jitter::Input {
            packet: Fragment(input.packet),
            source: input.source,
            sequence: input.sequence,
            timestamp: input.timestamp,
            arrived_at: input.arrived_at,
            retained_bytes: input.retained_bytes,
        };
        let Some(picture) = self.0.push(at, fragment, marker, &dd)? else {
            return Ok(None);
        };
        let [frame] = picture.frames.as_slice() else {
            return Err(Discontinuity::Conflict);
        };
        let mut decoder = h264::Depacketizer::new();
        let mut fragments = frame.fragments.iter().enumerate().peekable();
        while let Some((i, part)) = fragments.next() {
            if let Some(unit) = decoder
                .push(part.as_ref(), i == 0, fragments.peek().is_none())
                .map_err(|_| Discontinuity::Conflict)?
            {
                return Ok(Some(unit));
            }
        }
        Err(Discontinuity::Conflict)
    }
}
