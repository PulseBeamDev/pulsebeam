//! Own the actual RTP instances of one physical Native connection.
//!
//! ResourceControl owns desired state and authenticates the control observations
//! against that state. This adapter owns the local packet cutoff, not signaling,
//! entropy, socket capacity, or scheduling.

use std::{
    collections::BTreeMap,
    num::{NonZeroU64, NonZeroU128, NonZeroUsize},
    time::{Duration, Instant},
};

use pulsebeam_agent_core::{
    Generation, NativeResource, jitter,
    resource_control::{self, BindingChange, MAX_RESOURCES, Preparation, ResourceControl, Update},
};
use pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES;
use pulsebeam_proto::{
    native::{Direction, ExtensionForm, InvalidProfile},
    state::{
        ControlLive, ControlResult, DataTrack, NativeRtpInstance, control_result::Outcome,
        datagram::MAX_CONTROL_BYTES, track::Kind,
    },
};
use pulsebeam_rtc::{
    BoundedRtp, Event, RtcConnection, RtpBinding, RtpConfigurationError, RtpConfigurationPatch,
};
use thiserror::Error;

use crate::{ClientSession, message, pump};

pub struct Bindings {
    pub(crate) session: Box<ClientSession>,
    closed: bool,
    last_resource: u64,
    slots: BTreeMap<u64, Slot>,
    by_primary: BTreeMap<u32, u64>,
}

/// Evidence of an actual local install, not permission to use the binding.
#[derive(Debug)]
pub struct Prepared {
    preparation: Preparation,
    instance: NativeRtpInstance,
}

impl Prepared {
    pub fn into_parts(self) -> (Preparation, NativeRtpInstance) {
        (self.preparation, self.instance)
    }
}

/// The committed carrier facts for an admitted resource, not a new resource
/// description. Directions, formats, PT and extensions come from bootstrap.
#[derive(Clone, Copy, Debug)]
pub struct LiveBinding<'a> {
    pub preparation: &'a Preparation,
    pub instance: &'a NativeRtpInstance,
    pub rtp: &'a RtpBinding,
    pub admission: &'a ControlLive,
    pub admitted_at: Instant,
    pub scope: MediaScope,
}

impl LiveBinding<'_> {
    /// PLI must be both part of the directional profile and enabled on this source.
    pub fn refreshable(&self) -> bool {
        self.rtp
            .codec
            .parameters
            .feedback
            .contains(pulsebeam_proto::state::RtcpFeedback::NackPli.as_str())
            && data_facts(self.admission).is_none_or(|facts| facts.refreshable)
    }

    fn publication_refresh(&self) -> Option<MediaScope> {
        (self.preparation.direction() == Direction::ClientToEdge
            && data_facts(self.admission).is_none_or(|facts| facts.refreshable))
        .then_some(self.scope)
    }

    /// Create an optional consumer, not another installed binding. Feed only
    /// primaries from this scope and discard it when the scope is retired.
    pub fn message_receiver(
        &self,
        limits: jitter::Limits,
        lifetime: Duration,
    ) -> Option<message::Receiver> {
        // The edge may omit MID on a qualified leg. The normalized primary
        // no longer includes the negotiated RTX prefix or transport overhead.
        let stream = message::ByteStream::new(
            self.instance.primary,
            self.rtp.codec.payload_type,
            u16::try_from(pulsebeam_core::fabric::MAX_GCM_RTP_BYTES).ok()?,
        )?;
        Some(message::Receiver::new(
            stream,
            self.preparation.receive_mode()?,
            limits,
            lifetime,
        ))
    }
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("not the active Native connection generation")]
    Generation,
    #[error("not an outstanding exact RTP preparation")]
    Preparation,
    #[error("Native binding capacity exhausted")]
    Capacity,
    #[error("could not allocate a fresh Native SSRC")]
    Ssrc,
    #[error(transparent)]
    Profile(#[from] InvalidProfile),
    #[error(transparent)]
    Rtc(#[from] RtpConfigurationError),
    #[error("RTP instance collides with an issued identity or live MID")]
    Collision,
    #[error(transparent)]
    Control(#[from] resource_control::Error),
    #[error("could not offer protected Native control: {0:?}")]
    ControlWrite(WriteError),
}

enum Slot {
    Pending(Preparation),
    Installed(Box<Installed>),
}

struct Installed {
    preparation: Preparation,
    instance: NativeRtpInstance,
    rtp: RtpBinding,
    scope: MediaScope,
    next: u64,
    admission: Option<Admission>,
}

struct Admission {
    control: ControlLive,
    active_since: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Forwarding {
    Whole,
    DescriptorRequired,
}

struct SendLeg<'a> {
    rtp: &'a RtpBinding,
    instance: &'a NativeRtpInstance,
    scope: MediaScope,
    next: &'a mut u64,
    facts: Option<&'a DataTrack>,
}

pub use pulsebeam_core::rtp_wire::ABS_CAPTURE_TIME_URI;
pub use pulsebeam_rtc::{
    MediaPayloadBitrate, MediaScope, ReceiverReport, RejectedRtp, RtpExtension, RtpPacket,
    RtpPayload, SenderReport, WriteError,
};

fn data_facts(live: &ControlLive) -> Option<&DataTrack> {
    match live.track.as_ref()?.kind.as_ref()? {
        Kind::Data(facts) => Some(facts),
        _ => None,
    }
}

fn has_metadata(
    instance: &NativeRtpInstance,
    facts: Option<&DataTrack>,
    extensions: &[RtpExtension],
) -> bool {
    let described =
        instance.require_descriptor || facts.is_some_and(|data| data.require_descriptor);
    (!described
        || extensions
            .iter()
            .any(|ext| ext.uri.as_ref() == pulsebeam_core::dd::WEBRTC_URI && !ext.value.is_empty()))
        && (!facts.is_some_and(|data| data.require_capture_time)
            || extensions.iter().any(|ext| {
                ext.uri.as_ref() == ABS_CAPTURE_TIME_URI
                    && pulsebeam_core::rtp_wire::valid_absolute_capture_time(&ext.value)
            }))
}

fn portable_limit(extensions: &[RtpExtension], facts: Option<&DataTrack>) -> Option<usize> {
    let Some(bytes) = facts.and_then(|data| data.portable_bytes) else {
        return Some(usize::MAX);
    };
    let dd = extensions
        .iter()
        .any(|ext| ext.uri.as_ref() == pulsebeam_core::dd::WEBRTC_URI);
    let capture = extensions
        .iter()
        .find(|ext| ext.uri.as_ref() == ABS_CAPTURE_TIME_URI)
        .map(|ext| ext.value.len());
    pulsebeam_core::rtp_wire::channel::projected_payload_budget(
        pulsebeam_proto::state::channel_limit(bytes)?,
        dd,
        capture,
    )
}

/// One normalized primary. The immutable bytes can be shared with independent consumers.
pub struct Primary<'a> {
    pub scope: MediaScope,
    pub resource: u64,
    pub packet: &'a RtpPacket,
}

impl Primary<'_> {
    pub fn descriptor(&self) -> Option<&[u8]> {
        self.packet
            .extensions
            .iter()
            .find(|ext| ext.uri.as_ref() == pulsebeam_core::dd::WEBRTC_URI)
            .map(|ext| ext.value.as_ref())
    }

    /// Optional ordered delivery. Reading the primary directly is arrival order
    /// and does not construct an input or allocate a queue.
    pub fn jitter_input(&self) -> jitter::Input<MediaScope, RtpPacket, Instant> {
        let packet = self.packet;
        let bytes = packet
            .extensions
            .iter()
            .fold(packet.payload.len(), |size, extension| {
                size.saturating_add(extension.value.len())
            });
        jitter::Input {
            source: self.scope,
            sequence: packet.position,
            timestamp: packet.header.timestamp,
            arrived_at: packet.arrival,
            retained_bytes: NonZeroUsize::new(bytes).unwrap_or(NonZeroUsize::MIN),
            packet: packet.clone(),
        }
    }
}

#[derive(Debug)]
pub enum Feedback<'a> {
    Sender(MediaScope, &'a SenderReport),
    Receiver(MediaScope, &'a ReceiverReport),
    Refresh(MediaScope),
    /// Connection-wide, not a per-encoding allocation.
    Budget(MediaPayloadBitrate),
}

fn resource_id(scope: MediaScope) -> Option<u64> {
    u64::try_from(scope.owner().get() & u128::from(u64::MAX)).ok()
}

pub struct Sender<'a> {
    rtc: &'a mut RtcConnection,
    installed: Option<SendLeg<'a>>,
    max_udp_bytes: usize,
}

impl<'a> Sender<'a> {
    /// Apply a smaller known path limit to both primary and repair.
    pub fn with_udp_limit(mut self, bytes: usize) -> Self {
        self.max_udp_bytes = self.max_udp_bytes.min(bytes);
        self
    }

    /// Smaller of the protected path budget and any requested cross-carrier ceiling.
    /// A projected descriptor may attach a full template even on a short input.
    pub fn payload_budget(&self, extensions: &[RtpExtension]) -> Option<usize> {
        let installed = self.installed.as_ref()?;
        if !has_metadata(installed.instance, installed.facts, extensions) {
            return None;
        }
        let udp = installed.rtp.udp_payload_budget(
            installed.instance.primary,
            extensions,
            self.max_udp_bytes,
        )?;
        Some(udp.min(portable_limit(extensions, installed.facts)?))
    }

    /// Wake the shared pump on this deadline or on new input.
    pub fn deadline(&self, at: Instant) -> Option<Instant> {
        self.installed.as_ref()?;
        self.rtc.rtp_send_deadline(at)
    }

    /// Reserve this exact packet. WouldBlock leaves packet and index unspent.
    pub fn ready(
        self,
        at: Instant,
        packet: RtpPayload,
    ) -> Result<Ready<'a>, RejectedRtp<RtpPayload>> {
        let Some(SendLeg {
            rtp,
            instance,
            scope,
            next,
            facts,
        }) = self.installed
        else {
            return Err(RejectedRtp {
                reason: WriteError::InvalidState,
                packet,
            });
        };
        if !has_metadata(instance, facts, &packet.extensions) {
            return Err(RejectedRtp {
                reason: WriteError::InvalidRtp,
                packet,
            });
        }
        if portable_limit(&packet.extensions, facts)
            .is_none_or(|budget| packet.payload.len() > budget)
        {
            return Err(RejectedRtp {
                packet,
                reason: WriteError::RtpTooLarge,
            });
        }
        let prepared = self
            .rtc
            .prepare_rtp_bounded(
                at,
                &rtp.mid,
                Some(instance.primary),
                packet.positioned(*next),
                BoundedRtp {
                    max_wire_bytes: self.max_udp_bytes,
                    max_primary_wire_bytes: None,
                    clock: None,
                    scope: Some(scope),
                    replace_queued: false,
                },
            )
            .map_err(|err| RejectedRtp {
                reason: err.reason,
                packet: err.packet.into(),
            })?;
        Ok(Ready { prepared, next })
    }

    /// Submit a caller-packetized payload or indivisible sample unchanged.
    pub fn submit(self, at: Instant, packet: RtpPayload) -> Result<(), RejectedRtp<RtpPayload>> {
        self.ready(at, packet).map(Ready::submit)
    }

    /// Submit one fragment using the installed size contract. Topics reserve cross-carrier space.
    /// On backpressure the message retains its cursor. Drive the pump before retrying.
    pub fn submit_message(
        self,
        at: Instant,
        elapsed: Duration,
        sender: &mut message::Sender,
    ) -> Result<message::SendStep, WriteError> {
        let mut descriptor = RtpExtension {
            uri: pulsebeam_core::dd::WEBRTC_URI.into(),
            value: vec![0; message::MAX_DESCRIPTOR_BYTES].into(),
        };
        let budget = self
            .payload_budget(std::slice::from_ref(&descriptor))
            .ok_or(WriteError::InvalidState)?;
        sender.try_send(elapsed, budget, |fragment| {
            descriptor.value = fragment.descriptor.into();
            self.submit(
                at,
                RtpPayload {
                    timestamp: fragment.timestamp,
                    marker: fragment.marker,
                    payload: fragment.payload.into(),
                    extensions: vec![descriptor],
                },
            )
            .map_err(|rejected| rejected.reason)
        })
    }

    /// Submit at most one fragment of sliceable encoded input. Only the last
    /// fragment carries the proposed marker. Supply that fragment's metadata
    /// on each call; no offsets or additional bytes are put on the wire.
    /// Success returns any suffix, rejection the entire unconsumed input.
    pub fn submit_slice(
        self,
        at: Instant,
        mut input: RtpPayload,
    ) -> Result<Option<RtpPayload>, RejectedRtp<RtpPayload>> {
        let Some(limit) = self.payload_budget(&input.extensions) else {
            let reason = if self.installed.is_none() {
                WriteError::InvalidState
            } else {
                WriteError::InvalidRtp
            };
            return Err(RejectedRtp {
                reason,
                packet: input,
            });
        };
        if input.payload.len() <= limit {
            return self.submit(at, input).map(|()| None);
        }
        if limit == 0 {
            return Err(RejectedRtp {
                reason: WriteError::RtpTooLarge,
                packet: input,
            });
        }
        let prefix = RtpPayload {
            timestamp: input.timestamp,
            marker: false,
            payload: input.payload.slice(..limit),
            extensions: std::mem::take(&mut input.extensions),
        };
        match self.submit(at, prefix) {
            Ok(()) => {
                input.payload = input.payload.slice(limit..);
                Ok(Some(input))
            }
            Err(rejected) => {
                input.extensions = rejected.packet.extensions;
                Err(RejectedRtp {
                    reason: rejected.reason,
                    packet: input,
                })
            }
        }
    }
}

/// Exclusive until submission or cancellation. No local authority or path
/// change can interleave. The pump checks authority again at actual handoff.
#[must_use]
pub struct Ready<'a> {
    prepared: pulsebeam_rtc::PreparedRtp<'a>,
    next: &'a mut u64,
}

impl Ready<'_> {
    pub fn cancel(self) -> RtpPayload {
        self.prepared.cancel().into()
    }

    /// Local admission only. RTC rejects indices outside the 48-bit SRTP space.
    pub fn submit(self) {
        self.prepared.submit();
        *self.next = self.next.saturating_add(1);
    }
}

impl Bindings {
    pub fn new(session: Box<ClientSession>) -> Self {
        Self {
            session,
            closed: false,
            last_resource: 0,
            slots: BTreeMap::new(),
            by_primary: BTreeMap::new(),
        }
    }

    pub fn session(&self) -> &ClientSession {
        &self.session
    }

    pub fn control_payload<'a>(&self, event: &'a pump::Event) -> Option<&'a [u8]> {
        self.check_generation(event.generation).ok()?;
        Some(self.session.control.receive_payload(&event.inner)?.as_ref())
    }

    pub fn submit_control(&mut self, at: Instant, payload: Vec<u8>) -> Result<(), WriteError> {
        if self.closed {
            return Err(WriteError::Closed);
        }
        if payload.len() > MAX_CONTROL_BYTES {
            return Err(WriteError::RtpTooLarge);
        }
        self.session.control.write_payload(
            &mut self.session.rtc,
            at,
            &payload.into(),
            MAX_UDP_PAYLOAD_BYTES.into(),
        )
    }

    /// Execute an Authorization effect only on the carrier that produced Ready.
    pub fn authorize(
        &self,
        control: &mut ResourceControl,
        generation: Generation,
        grant: Option<NonZeroU64>,
        disclosure: Option<resource_control::CatalogDisclosure>,
        elapsed: Duration,
    ) -> Result<(), Error> {
        self.check_generation(generation.get())?;
        if !control.is_connected(generation.get()) {
            self.check_control_ready()?;
            control.connect_shared(
                generation.get(),
                self.session.resource_generation,
                MAX_CONTROL_BYTES,
                None,
                elapsed,
            )?;
        }
        control.authorize_session(generation.get(), grant, disclosure, elapsed)?;
        Ok(())
    }

    /// Execute a Reconcile effect. Apply changes in order before the next pump turn.
    pub fn reconcile(
        &self,
        agent: &mut crate::Agent,
        control: &mut ResourceControl,
        generation: Generation,
        elapsed: Duration,
    ) -> Result<Vec<BindingChange>, Error> {
        self.check_generation(generation.get())?;
        let snapshot = agent.snapshot();
        let (Some(room), Some(participant)) = (&snapshot.room_id, &snapshot.participant_id) else {
            return Ok(Vec::new());
        };
        let changes = agent.reconcile_native(
            control,
            generation.get(),
            room,
            participant,
            self.session.profiles.table(),
            elapsed,
        )?;
        agent.retire_native_data_publications(control, generation);
        Ok(changes)
    }

    pub fn check_control_ready(&self) -> Result<(), Error> {
        const MAX_PAYLOAD: &[u8] = &[0; MAX_CONTROL_BYTES];
        self.check_generation(self.session.generation.get())?;
        self.session
            .control
            .check_payload(
                &self.session.rtc,
                &MAX_PAYLOAD.into(),
                MAX_UDP_PAYLOAD_BYTES.into(),
            )
            .map_err(Error::ControlWrite)
    }

    #[cfg(any(test, feature = "udp"))]
    pub(crate) fn control_deadline(&self, control: &ResourceControl) -> Option<Duration> {
        if self.closed || !control.is_connected(self.session.generation.get()) {
            return None;
        }
        control.next_deadline()
    }

    /// Offer one bounded turn of control. On backpressure the core's retry
    /// schedule owns the next offer; the carrier keeps no second send queue.
    pub fn offer_control(
        &mut self,
        control: &mut ResourceControl,
        at: Instant,
        elapsed: Duration,
    ) -> Result<(), Error> {
        if self.closed || !control.is_connected(self.session.generation.get()) {
            return Ok(());
        }
        for _ in 0..4 {
            let Some(message) = control.poll(elapsed)? else {
                break;
            };
            self.check_generation(message.generation)?;
            match self.submit_control(at, message.payload) {
                Ok(()) => (),
                Err(WriteError::WouldBlock) => break,
                Err(error) => return Err(Error::ControlWrite(error)),
            }
        }
        Ok(())
    }

    /// Ingest protected control, applying its exact local effect before the
    /// host can observe readiness or cutoff in the returned update.
    pub fn receive_control(
        &mut self,
        control: &mut ResourceControl,
        event: &pump::Event,
        at: Instant,
        elapsed: Duration,
    ) -> Result<Option<Update>, Error> {
        let generation = self.session.generation.get();
        if self.closed {
            return Ok(None);
        }
        let update = self
            .control_payload(event)
            .and_then(|payload| control.receive(generation, payload, elapsed));
        if let Some(Update::Resource(result)) = &update {
            self.observe_result(generation, result, at)?;
        }
        Ok(update)
    }

    /// Consume changes in the order returned by ResourceControl, before offering
    /// any new control payload. Only completion of local preparation may lag.
    /// If RTC rejects removal, local use is already fenced; close the session
    /// rather than continuing with a carrier that could not be retired.
    pub fn apply(&mut self, change: BindingChange) -> Result<(), Error> {
        match change {
            BindingChange::Unsupported(_) => Err(InvalidProfile.into()),
            BindingChange::Prepare(preparation) => {
                self.check_generation(preparation.generation())?;
                let resource = preparation.resource();
                // ResourceControl issues monotonically increasing resource IDs.
                // A high-water mark fences replays without retaining tombstones.
                if resource <= self.last_resource {
                    return Err(Error::Preparation);
                }
                if self.slots.len() == MAX_RESOURCES {
                    return Err(Error::Capacity);
                }
                self.last_resource = resource;
                self.slots.insert(resource, Slot::Pending(preparation));
                Ok(())
            }
            BindingChange::Retire {
                generation,
                resource,
            } => {
                self.check_generation(generation)?;
                self.last_resource = self.last_resource.max(resource);
                self.retire(resource)
            }
        }
    }

    /// Install a raw binding independently of any delivery stages.
    /// The entropy source supplies fresh SSRCs and the initial send position.
    /// Report the returned facts to
    /// ResourceControl with `binding_prepared`. If it rejects the completion,
    /// retire this resource locally before driving the connection again.
    /// Allocate on the actual RTC registry, including identities of retired
    /// and control encodings. The host supplies entropy and its per-attempt CNAME.
    pub fn prepare_allocated(
        &mut self,
        preparation: &Preparation,
        cname: &str,
        forwarding: Forwarding,
        mut entropy: impl FnMut() -> Option<u32>,
    ) -> Result<Prepared, Error> {
        let generation = preparation.generation();
        let resource = preparation.resource();
        self.check_generation(generation)?;
        if !matches!(self.slots.get(&resource), Some(Slot::Pending(pending)) if pending == preparation)
        {
            return Err(Error::Preparation);
        }
        let profile = self
            .session
            .profiles
            .table()
            .get(preparation.profile_id(), preparation.direction())
            .ok_or(InvalidProfile)?;
        let mut fresh = |exclude| {
            for _ in 0..16 {
                let ssrc = entropy().ok_or(Error::Ssrc)?;
                if ssrc != 0 && ssrc != exclude && !self.session.rtc.rtp_ssrc_reserved(ssrc) {
                    return Ok(ssrc);
                }
            }
            Err(Error::Ssrc)
        };
        let primary = fresh(0)?;
        let repair = profile
            .rtx_payload_type
            .map(|_| fresh(primary))
            .transpose()?;
        let instance = NativeRtpInstance {
            // This is a monotonic physical lifetime, not a logical SDK slot.
            mid: format!("{resource:x}"),
            primary,
            repair,
            cname: cname.into(),
            require_descriptor: forwarding == Forwarding::DescriptorRequired,
        };
        let initial = if preparation.direction() == Direction::ClientToEdge {
            let [a, b, ..] = entropy().ok_or(Error::Ssrc)?.to_be_bytes();
            u16::from_be_bytes([a, b]) & 0x7fff
        } else {
            0
        };
        self.prepare(generation, resource, instance, initial)
    }

    pub fn prepare(
        &mut self,
        generation: u64,
        resource: u64,
        instance: NativeRtpInstance,
        initial: u16,
    ) -> Result<Prepared, Error> {
        self.check_generation(generation)?;
        let Some(Slot::Pending(preparation)) = self.slots.get(&resource) else {
            return Err(Error::Preparation);
        };
        let direction = preparation.direction();
        let profile_id = preparation.profile_id();
        let profiles = &self.session.profiles;
        let profile = profiles
            .table()
            .get(profile_id, direction)
            .ok_or(InvalidProfile)?;
        if profile.extension_form == ExtensionForm::OneByte
            && !(1..=16).contains(&instance.mid.len())
        {
            return Err(InvalidProfile.into());
        }
        let rtp = profiles.binding(direction, profile_id, &instance)?;
        let scope = MediaScope::new(
            NonZeroU128::new((u128::from(generation) << 64) | u128::from(resource))
                .ok_or(Error::Preparation)?,
        );
        let rtc = &mut self.session.rtc;
        let mut paused = rtp.clone();
        for encoding in &mut paused.encodings {
            encoding.active = false;
        }
        install(rtc, direction, paused)?;
        let prepared = Prepared {
            preparation: preparation.clone(),
            instance: instance.clone(),
        };
        self.slots.insert(
            resource,
            Slot::Installed(Box::new(Installed {
                preparation: preparation.clone(),
                instance,
                rtp,
                scope,
                next: initial.into(),
                admission: None,
            })),
        );
        Ok(prepared)
    }

    /// Apply a resource result returned by ResourceControl::receive on this
    /// generation, in the same turn. Do not pass unvalidated wire results.
    /// Returns whether local admission or cutoff changed.
    fn observe_result(
        &mut self,
        generation: u64,
        result: &ControlResult,
        now: Instant,
    ) -> Result<bool, Error> {
        self.check_generation(generation)?;
        let resource = result.resource;
        let Some(slot) = self.slots.get_mut(&resource) else {
            return Ok(false);
        };
        match &result.outcome {
            Some(Outcome::Live(binding) | Outcome::Waiting(binding)) => {
                let Slot::Installed(installed) = slot else {
                    return Ok(false);
                };
                let active = matches!(result.outcome, Some(Outcome::Live(_)));
                if let Some(admission) = &installed.admission {
                    if admission.active_since.is_some() == active {
                        return Ok(false);
                    }
                } else if result.revision != 1 {
                    return Ok(false);
                }
                if installed.rtp.kind == pulsebeam_rtc::MediaKind::Data
                    && data_facts(binding).is_none_or(|facts| {
                        facts.clock_rate != installed.rtp.codec.parameters.clock_rate
                    })
                {
                    return Err(InvalidProfile.into());
                }
                let primary = installed.instance.primary;
                if active {
                    self.session.rtc.set_rtp_encoding_active(primary, true)?;
                    self.by_primary.insert(primary, resource);
                } else {
                    self.by_primary.remove(&primary);
                }
                installed.admission = Some(Admission {
                    control: binding.clone(),
                    active_since: active.then_some(now),
                });
                if !active {
                    self.session.rtc.set_rtp_encoding_active(primary, false)?;
                }
                Ok(true)
            }
            outcome
                if matches!(outcome, Some(Outcome::Retired(_) | Outcome::Gone(_)))
                    || matches!(outcome, Some(Outcome::Failure(_)))
                        && !matches!(slot, Slot::Installed(installed) if installed.admission.is_some()) =>
            {
                self.retire(resource)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub fn live(&self, resource: u64) -> Option<LiveBinding<'_>> {
        self.slots.get(&resource)?.live()
    }

    pub fn live_resources(&self) -> impl Iterator<Item = (u64, LiveBinding<'_>)> {
        self.slots
            .iter()
            .filter_map(|(&resource, slot)| Some((resource, slot.live()?)))
    }

    /// Find the currently admitted instance, never an outstanding preparation.
    pub fn live_target(&self, target: &NativeResource) -> Option<(u64, LiveBinding<'_>)> {
        self.live_resources()
            .find(|(_, live)| live.preparation.target() == target)
    }

    /// Each pump output carries the original generation. The same event can
    /// be borrowed by a forwarder and a local stage without a second receive.
    pub fn primary<'a>(&self, event: &'a pump::Event) -> Option<Primary<'a>> {
        self.check_generation(event.generation).ok()?;
        let Event::Rtp {
            mid,
            rid: None,
            packet,
        } = &event.inner
        else {
            return None;
        };
        let (resource, live) =
            self.report_leg(packet.header.ssrc, Direction::EdgeToClient, packet.arrival)?;
        (mid.as_ref() == live.rtp.mid
            && packet.header.payload_type == live.rtp.codec.payload_type
            && has_metadata(
                live.instance,
                data_facts(live.admission),
                &packet.extensions,
            ))
        .then_some(Primary {
            resource,
            scope: live.scope,
            packet,
        })
    }

    fn report_leg(
        &self,
        ssrc: u32,
        direction: Direction,
        arrival: Instant,
    ) -> Option<(u64, LiveBinding<'_>)> {
        let resource = *self.by_primary.get(&ssrc)?;
        let live = self.live(resource)?;
        (live.preparation.direction() == direction && arrival >= live.admitted_at)
            .then_some((resource, live))
    }

    pub fn feedback<'a>(&self, event: &'a pump::Event) -> Option<Feedback<'a>> {
        self.check_generation(event.generation).ok()?;
        match &event.inner {
            Event::SenderReport(report) => {
                let (_, live) =
                    self.report_leg(report.ssrc, Direction::EdgeToClient, report.arrival)?;
                Some(Feedback::Sender(live.scope, report))
            }
            Event::ReceiverReport(report) => {
                let (_, live) =
                    self.report_leg(report.ssrc, Direction::ClientToEdge, report.arrival)?;
                (report.mid.as_ref() == live.rtp.mid)
                    .then_some(Feedback::Receiver(live.scope, report))
            }
            // Before the first write RTC has no committed output scope. The primary
            // is reserved for this generation even after its installation retires.
            Event::KeyframeRequested { ssrc, .. } => {
                let live = self.live(*self.by_primary.get(ssrc)?)?;
                live.publication_refresh().map(Feedback::Refresh)
            }
            Event::ScopedKeyframeRequested { scope, .. } => self
                .live(resource_id(*scope)?)?
                .publication_refresh()
                .filter(|live| live == scope)
                .map(Feedback::Refresh),
            Event::BandwidthEstimate(rate) => Some(Feedback::Budget(*rate)),
            _ => None,
        }
    }

    /// Request a fresh picture on this exact live receive installation.
    /// The RTC leg checks negotiated PLI support for the primary encoding.
    pub fn request_refresh(&mut self, scope: MediaScope) -> Result<(), WriteError> {
        let primary = resource_id(scope)
            .and_then(|id| self.live(id))
            .filter(|live| {
                live.scope == scope
                    && live.preparation.direction() == Direction::EdgeToClient
                    && live.refreshable()
            })
            .ok_or(WriteError::InvalidState)?
            .instance
            .primary;
        self.session.rtc.request_keyframe(primary)
    }

    /// A stale view returns the caller's packet, even across resource or SSRC reuse.
    pub fn sender(&mut self, scope: MediaScope) -> Sender<'_> {
        let installed = resource_id(scope)
            .and_then(|resource| self.slots.get_mut(&resource))
            .and_then(|slot| match slot {
                Slot::Installed(installed)
                    if installed.scope == scope
                        && installed
                            .admission
                            .as_ref()
                            .is_some_and(|admission| admission.active_since.is_some())
                        && installed.preparation.direction() == Direction::ClientToEdge =>
                {
                    Some(SendLeg {
                        rtp: &installed.rtp,
                        instance: &installed.instance,
                        scope,
                        next: &mut installed.next,
                        facts: data_facts(&installed.admission.as_ref()?.control),
                    })
                }
                _ => None,
            });
        Sender {
            rtc: &mut self.session.rtc,
            installed,
            // A preserved primary must fit the receiving client leg too.
            max_udp_bytes: pulsebeam_core::fabric::MAX_CLIENT_RTP_BYTES,
        }
    }

    /// Check immediately before handoff, including for a held RTC output.
    pub fn authorizes(&self, scope: MediaScope) -> bool {
        authorizes(&self.slots, scope)
    }

    pub fn receive_udp(
        &mut self,
        at: Instant,
        arrival: Instant,
        input: pump::Datagram<'_>,
    ) -> Result<(), pump::ReceiveError> {
        self.session.receive_udp(at, arrival, input)
    }

    /// Recheck scoped authority at the final writer offer.
    pub fn poll_output(&mut self, at: Instant) -> Result<pump::Output<'_>, pump::Error> {
        let output = self
            .session
            .poll_authorized(at, |scope| authorizes(&self.slots, scope))?;
        if matches!(output, pump::Output::Closed(_)) {
            // A terminal RTC cannot accept removal patches during successor fencing.
            self.closed = true;
            self.by_primary.clear();
            self.slots.clear();
        }
        Ok(output)
    }

    /// Fence the whole predecessor before allowing a successor to drive media.
    /// Even if RTC is closing and rejects removal, no app state is retained.
    pub fn disconnect(&mut self) -> Result<(), Error> {
        self.closed = true;
        self.by_primary.clear();
        let mut failure = None;
        for (_, slot) in std::mem::take(&mut self.slots) {
            if let Slot::Installed(installed) = slot
                && let Err(error) = retire(&mut self.session.rtc, installed.instance.primary)
            {
                failure.get_or_insert(error);
            }
        }
        self.session.pending = None;
        self.session.rtc.abort();
        failure.map_or(Ok(()), |error| Err(error.into()))
    }

    fn check_generation(&self, generation: u64) -> Result<(), Error> {
        if self.closed || generation != self.session.generation.get() {
            return Err(Error::Generation);
        }
        Ok(())
    }

    fn retire(&mut self, resource: u64) -> Result<(), Error> {
        if let Some(Slot::Installed(installed)) = self.slots.remove(&resource) {
            self.by_primary.remove(&installed.instance.primary);
            retire(&mut self.session.rtc, installed.instance.primary)?;
        }
        Ok(())
    }
}

impl Slot {
    fn live(&self) -> Option<LiveBinding<'_>> {
        let Self::Installed(installed) = self else {
            return None;
        };
        let admission = installed.admission.as_ref()?;
        Some(LiveBinding {
            preparation: &installed.preparation,
            instance: &installed.instance,
            rtp: &installed.rtp,
            admission: &admission.control,
            admitted_at: admission.active_since?,
            scope: installed.scope,
        })
    }
}

fn authorizes(slots: &BTreeMap<u64, Slot>, scope: MediaScope) -> bool {
    resource_id(scope)
        .and_then(|id| slots.get(&id))
        .and_then(Slot::live)
        .is_some_and(|live| live.scope == scope)
}

pub(crate) fn install(
    rtc: &mut RtcConnection,
    direction: Direction,
    rtp: RtpBinding,
) -> Result<(), Error> {
    // An addressed RTC patch would otherwise replace the entire direction/MID group.
    if rtp
        .encodings
        .iter()
        .flat_map(|encoding| std::iter::once(encoding.primary).chain(encoding.repair))
        .any(|ssrc| rtc.rtp_ssrc_reserved(ssrc))
        || rtc.rtp_configuration().is_some_and(|config| {
            match direction {
                Direction::ClientToEdge => config.outbound,
                Direction::EdgeToClient => config.inbound,
            }
            .iter()
            .any(|binding| binding.mid == rtp.mid)
        })
    {
        return Err(Error::Collision);
    }
    let mut patch = RtpConfigurationPatch::default();
    match direction {
        Direction::ClientToEdge => patch.outbound.push(rtp),
        Direction::EdgeToClient => patch.inbound.push(rtp),
    }
    Ok(rtc.update_rtp(patch)?)
}

pub(crate) fn retire(rtc: &mut RtcConnection, primary: u32) -> Result<(), RtpConfigurationError> {
    rtc.update_rtp(RtpConfigurationPatch {
        remove_encodings: [primary].into(),
        ..Default::default()
    })
}

#[cfg(test)]
mod protected;
#[cfg(test)]
mod tests;
