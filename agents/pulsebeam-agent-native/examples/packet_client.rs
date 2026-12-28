//! Host-driven packet client. Take scopes from the admitted bindings. Feed each
//! primary to any combination of these consumers, then drain on input or deadline.
//! The host runs the protected pump and retains rejected packets for retry.

use std::{
    num::NonZeroU64,
    time::{Duration, Instant},
};

use pulsebeam_agent_native::{
    ClientSession, ConnectionId, DesiredState, Generation, NativeEvent, NativeResource,
    OpaquePublication, OpaqueSubscription, TrackSelector,
    assembly::{Assembler, Discontinuity, Picture},
    bindings::{
        self, Bindings, MediaScope, Primary, RejectedRtp, RtpExtension, RtpPacket, RtpPayload,
        Sender,
    },
    h264, jitter,
    media::{
        H264, PacketBudget,
        descriptor::{
            self, DecodeTargetIndication, DependencyDescriptor, FrameDependencyTemplate,
            TemplateDependencyStructure,
        },
        units,
    },
    resource_control::{CatalogDisclosure, ResourceControl, SuccessorProof},
};

/// A socket and its installed association. The Agent owns HTTPS and successor
/// policy; keep its ResourceControl across replacements, not the old socket.
pub struct Leg<S> {
    pub socket: S,
    pub bindings: Bindings,
    pub connection: ConnectionId,
    generation: Generation,
    grant: Option<NonZeroU64>,
}

impl<S> Leg<S> {
    /// Call after the pump reports connected, not on the HTTPS 201.
    pub fn ready(
        socket: S,
        session: Box<ClientSession>,
        generation: Generation,
        connection: ConnectionId,
    ) -> Result<(Self, NativeEvent), bindings::Error> {
        if session.generation().get() != generation.get() {
            return Err(bindings::Error::Generation);
        }
        let bindings = Bindings::new(session);
        bindings.check_control_ready()?;
        let ready = NativeEvent::Ready {
            generation,
            connection: connection.clone(),
        };
        Ok((
            Self {
                socket,
                bindings,
                generation,
                connection,
                grant: None,
            },
            ready,
        ))
    }

    pub fn authorize(
        &mut self,
        control: &mut ResourceControl,
        revision: Option<NonZeroU64>,
        disclosure: Option<CatalogDisclosure>,
        elapsed: Duration,
    ) -> Result<(), bindings::Error> {
        self.bindings
            .authorize(control, self.generation, revision, disclosure, elapsed)?;
        self.grant = revision;
        Ok(())
    }

    /// Forward only matched Update::Ownership results from this leg.
    pub fn ownership(&self, proof: Option<SuccessorProof>) -> Option<NativeEvent> {
        Some(NativeEvent::Successor {
            generation: self.generation,
            connection: self.connection.clone(),
            grant_revision: self.grant?,
            proof,
        })
    }

    pub fn fence(&mut self, control: &mut ResourceControl) -> Result<(), bindings::Error> {
        self.grant = None;
        control.disconnect(self.generation.get());
        self.bindings.disconnect()
    }
}

/// Agree on labels in the application. Submit the resulting desired states to
/// the respective agents and look up each scope with Bindings::live_target.
pub fn packet_track(
    publisher: &mut DesiredState,
    reader: &mut DesiredState,
    source: TrackSelector,
    clock: pulsebeam_agent_native::native::OpaqueClock,
    requirements: pulsebeam_agent_native::native::OpaqueRequirements,
) -> (NativeResource, NativeResource) {
    let label = source.track_id.clone();
    publisher.opaque_publications.push(OpaquePublication {
        label: label.clone(),
        clock,
        requirements,
    });
    reader.opaque_subscriptions.push(OpaqueSubscription {
        source: source.clone(),
        decode_target: None,
    });
    (
        NativeResource::DataPublication(label),
        NativeResource::DataSubscription(source),
    )
}

/// An application-defined block of signed samples, delta-coded independently
/// so that a missing packet does not corrupt the next block.
#[derive(Debug, PartialEq, Eq)]
pub struct Samples(pub [i16; 16]);

impl Samples {
    pub fn encode(&self) -> [u8; 32] {
        let mut block = [0; 32];
        let mut previous = 0;
        for (chunk, sample) in block.as_chunks_mut::<2>().0.iter_mut().zip(self.0) {
            chunk.copy_from_slice(&sample.wrapping_sub(previous).to_be_bytes());
            previous = sample;
        }
        block
    }

    pub fn decode(block: &[u8]) -> Option<Self> {
        let block: &[u8; 32] = block.try_into().ok()?;
        let mut previous = 0_i16;
        let mut samples = [0; 16];
        for (sample, delta) in samples.iter_mut().zip(block.as_chunks::<2>().0) {
            *sample = previous.wrapping_add(i16::from_be_bytes(*delta));
            previous = *sample;
        }
        Some(Self(samples))
    }
}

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

/// Drain on packet input and on the ordering deadline. A gap is a decoder
/// discontinuity; do not let later packets complete the interrupted picture.
pub struct Encoded {
    pub ordered: Ordered,
    scope: MediaScope,
    decoder: units::Depacketizer<MediaScope>,
}

impl Encoded {
    pub fn new(scope: MediaScope, codec: units::Codec) -> Self {
        Self {
            ordered: Ordered::new(scope),
            scope,
            decoder: units::Depacketizer::new(scope, codec),
        }
    }

    pub fn whole(scope: MediaScope, codec: units::Codec) -> Self {
        let mut reader = Self::new(scope, codec);
        reader.decoder = reader.decoder.with_av1_whole_source();
        reader
    }

    pub fn poll(&mut self, at: Instant) -> Result<Option<units::Event<MediaScope>>, &'static str> {
        while let Some(released) = self.ordered.poll(at).map_err(|_| "clock regressed")? {
            let result = match released {
                Released::Gap { sequence, reason } => self
                    .decoder
                    .gap(self.scope, sequence, reason)
                    .map(|gap| Some(units::Event::Discontinuity(gap))),
                Released::Packet {
                    input,
                    sequence,
                    timestamp,
                } => {
                    let packet = &input.packet;
                    self.decoder.push(
                        input.source,
                        units::OrderedPacket {
                            sequence,
                            timestamp: input.timestamp,
                            rtp_time: timestamp,
                            arrived_at: input.arrived_at,
                            marker: packet.header.marker,
                            payload: &packet.payload,
                            descriptor: packet
                                .extensions
                                .iter()
                                .find(|ext| ext.uri.as_ref() == descriptor::WEBRTC_URI)
                                .map(|ext| ext.value.as_ref()),
                        },
                    )
                }
            };
            if let Some(event) = result.map_err(|_| "packet outside the current ordered stream")? {
                return Ok(Some(event));
            }
        }
        Ok(None)
    }
}

/// Single-target H.264 with each inter picture referencing the preceding
/// picture. Keep the publisher and logical packet sequence across frames.
/// Retain a refused payload before advancing the iterator.
pub fn h264_frame(
    writer: &mut descriptor::Publisher,
    sequence: u32,
    budget: PacketBudget,
    timestamp: u32,
    entry: bool,
    annex_b: Vec<u8>,
) -> Result<impl Iterator<Item = Result<RtpPayload, descriptor::WriteError>> + '_, &'static str> {
    let packets = H264::new(budget)
        .ok_or("insufficient H.264 payload budget")?
        .packetize(sequence, timestamp, annex_b)
        .map_err(|_| "invalid access unit")?;
    let independent = FrameDependencyTemplate {
        dtis: [DecodeTargetIndication::Switch].into_iter().collect(),
        ..Default::default()
    };
    let dependent = FrameDependencyTemplate {
        dtis: [DecodeTargetIndication::Required].into_iter().collect(),
        frame_diffs: [1].into_iter().collect(),
        ..Default::default()
    };
    let facts = DependencyDescriptor {
        template_id: u8::from(!entry),
        frame_number: writer.next_frame(),
        frame_dependencies: if entry {
            independent.clone()
        } else {
            dependent.clone()
        },
        attached_structure: entry.then(|| {
            Box::new(TemplateDependencyStructure {
                decode_target_count: 1,
                templates: [independent, dependent].into_iter().collect(),
                ..Default::default()
            })
        }),
        ..Default::default()
    };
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

/// A tiny layered image codec. Predict one plane from the first pixels of
/// its declared reference planes. The encoder can work a fragment at a time;
/// the decoder receives complete planes from Pictures.
#[derive(Default)]
pub struct Planes {
    references: std::collections::VecDeque<(u16, u8)>,
    prediction: Option<(u16, u8)>,
}

impl Planes {
    fn predict(&mut self, dd: &DependencyDescriptor) -> Option<u8> {
        if dd.start_of_frame {
            let mut predicted = 0u8;
            for &diff in &dd.frame_dependencies.frame_diffs {
                let needed = dd.frame_number.wrapping_sub(diff);
                predicted =
                    predicted.wrapping_add(self.references.iter().find(|(id, _)| *id == needed)?.1);
            }
            self.prediction = Some((dd.frame_number, predicted));
        }
        let (frame, value) = self.prediction?;
        (frame == dd.frame_number).then_some(value)
    }

    fn remember(&mut self, dd: &DependencyDescriptor, pixel: u8) {
        if dd.start_of_frame {
            // Two pictures of three spatial layers in this application.
            if self.references.len() == 6 {
                self.references.pop_front();
            }
            self.references.push_back((dd.frame_number, pixel));
        }
    }

    pub fn encode(&mut self, dd: &DependencyDescriptor, pixels: &mut [u8]) -> Option<()> {
        let predicted = self.predict(dd)?;
        self.remember(dd, *pixels.first()?);
        for pixel in pixels {
            *pixel = pixel.wrapping_sub(predicted);
        }
        Some(())
    }

    pub fn decode(
        &mut self,
        frame: &pulsebeam_agent_native::assembly::Frame<impl AsRef<[u8]>>,
    ) -> Option<Vec<u8>> {
        let predicted = self.predict(&frame.start)?;
        let pixels: Vec<_> = frame
            .fragments
            .iter()
            .flat_map(AsRef::as_ref)
            .map(|x| x.wrapping_add(predicted))
            .collect();
        self.remember(&frame.start, *pixels.first()?);
        Some(pixels)
    }
}

pub struct Fragment(RtpPacket);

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

    pub fn assemble(
        &mut self,
        at: Instant,
        released: Option<Released>,
    ) -> Result<Option<Picture<Fragment>>, Discontinuity> {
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
        self.0.push(at, fragment, marker, &dd)
    }

    pub fn poll(
        &mut self,
        at: Instant,
        released: Option<Released>,
    ) -> Result<Option<(DependencyDescriptor, h264::AccessUnit)>, Discontinuity> {
        let Some(picture) = self.assemble(at, released)? else {
            return Ok(None);
        };
        let Ok([frame]) = <[_; 1]>::try_from(picture.frames) else {
            return Err(Discontinuity::Conflict);
        };
        let mut decoder = h264::Depacketizer::new();
        let mut fragments = frame.fragments.iter().enumerate().peekable();
        while let Some((i, part)) = fragments.next() {
            if let Some(unit) = decoder
                .push(part.as_ref(), i == 0, fragments.peek().is_none())
                .map_err(|_| Discontinuity::Conflict)?
            {
                return Ok(Some((frame.start, unit)));
            }
        }
        Err(Discontinuity::Conflict)
    }
}
