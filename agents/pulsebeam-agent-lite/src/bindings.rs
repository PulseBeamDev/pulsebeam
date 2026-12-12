//! Own the actual RTP instances of one physical Native Lite connection.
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
    Generation, LiteResource, jitter,
    resource_control::{self, BindingChange, MAX_RESOURCES, Preparation, ResourceControl, Update},
};
use pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES;
use pulsebeam_proto::{
    native_lite::{Direction, ExtensionForm, InvalidProfile, PayloadFormat},
    state::{
        ControlLive, ControlResult, LiteRtpInstance, control_result::Outcome,
        datagram::MAX_CONTROL_BYTES,
    },
};
use pulsebeam_rtc::{
    BoundedRtp, Event, RtcConnection, RtpBinding, RtpConfigurationError, RtpConfigurationPatch,
};
use thiserror::Error;

use crate::{ClientSession, byte_record, pump};

pub struct Bindings {
    pub(crate) session: Box<ClientSession>,
    closed: bool,
    last_resource: u64,
    slots: BTreeMap<u64, Slot>,
    by_primary: BTreeMap<u32, u64>,
}

#[derive(Clone, Copy, Debug)]
pub enum AdapterConfig {
    ByteSender(byte_record::SendConfig),
    /// The negotiated receive mode comes from the preparation, not the limits.
    ByteReceiver(byte_record::ReceiveConfig),
}

/// Evidence of an actual local install, not permission to use the binding.
#[derive(Debug)]
pub struct Prepared {
    preparation: Preparation,
    instance: LiteRtpInstance,
}

impl Prepared {
    pub fn into_parts(self) -> (Preparation, LiteRtpInstance) {
        (self.preparation, self.instance)
    }
}

/// The committed carrier facts for an admitted resource, not a new resource
/// description. Directions, formats, PT and extensions come from bootstrap.
#[derive(Clone, Copy, Debug)]
pub struct LiveBinding<'a> {
    pub preparation: &'a Preparation,
    pub instance: &'a LiteRtpInstance,
    pub rtp: &'a RtpBinding,
    pub admission: &'a ControlLive,
    pub admitted_at: Instant,
    pub scope: MediaScope,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("not the active Native Lite connection generation")]
    Generation,
    #[error("not an outstanding exact RTP preparation")]
    Preparation,
    #[error("Native Lite binding capacity exhausted")]
    Capacity,
    #[error("could not allocate a fresh Lite SSRC")]
    Ssrc,
    #[error(transparent)]
    Profile(#[from] InvalidProfile),
    #[error(transparent)]
    Install(#[from] byte_record::InstallError),
    #[error(transparent)]
    Rtc(#[from] RtpConfigurationError),
    #[error("RTP instance collides with an issued identity or live MID")]
    Collision,
    #[error("not a live binding for this operation")]
    NotLive,
    #[error(transparent)]
    Send(#[from] byte_record::SendError),
    #[error(transparent)]
    Receive(#[from] byte_record::ReceiveError),
    #[error("RTP receive time went backwards")]
    ReceiveTime,
    #[error(transparent)]
    Control(#[from] resource_control::Error),
    #[error("could not offer protected Lite control: {0:?}")]
    ControlWrite(WriteError),
}

enum Slot {
    Pending(Preparation),
    Installed(Box<Installed>),
}

struct Installed {
    preparation: Preparation,
    instance: LiteRtpInstance,
    rtp: RtpBinding,
    scope: MediaScope,
    adapter: Adapter,
    live: Option<Admission>,
}

struct Admission {
    control: ControlLive,
    at: Instant,
}

enum Adapter {
    ByteSender(byte_record::Sender),
    ByteReceiver(byte_record::Receiver),
    RawSender { next: u64 },
    RawReceiver,
}

pub use pulsebeam_rtc::{
    MediaPayloadBitrate, MediaScope, ReceiverReport, RejectedRtp, RtpExtension, RtpPacket,
    RtpPayload, SenderReport, WriteError,
};

/// One normalized primary. The immutable bytes can be shared with independent consumers.
pub struct Primary<'a> {
    pub scope: MediaScope,
    pub resource: u64,
    pub packet: &'a RtpPacket,
}

impl Primary<'_> {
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
    installed: Option<&'a mut Installed>,
    max_udp_bytes: usize,
}

impl<'a> Sender<'a> {
    /// Apply a smaller known path limit to both primary and repair.
    pub fn with_udp_limit(mut self, bytes: usize) -> Self {
        self.max_udp_bytes = self.max_udp_bytes.min(bytes);
        self
    }

    pub fn payload_budget(&self, extensions: &[RtpExtension]) -> Option<usize> {
        let installed = self.installed.as_deref()?;
        installed
            .rtp
            .udp_payload_budget(installed.instance.primary, extensions, self.max_udp_bytes)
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
        let Some(Installed {
            instance,
            scope,
            adapter: Adapter::RawSender { next },
            live: Some(_),
            ..
        }) = self.installed
        else {
            return Err(RejectedRtp {
                reason: WriteError::InvalidState,
                packet,
            });
        };
        let prepared = self
            .rtc
            .prepare_rtp_bounded(
                at,
                &instance.mid,
                Some(instance.primary),
                packet.positioned(*next),
                BoundedRtp {
                    max_wire_bytes: self.max_udp_bytes,
                    max_primary_wire_bytes: None,
                    clock: None,
                    scope: Some(*scope),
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
        let changes = agent.reconcile_lite(
            control,
            generation.get(),
            room,
            participant,
            self.session.profiles.table(),
            elapsed,
        )?;
        agent.retire_lite_data_publications(control, generation);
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

    /// Install a raw binding with no adapter, or compose an optional stage.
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
        mut entropy: impl FnMut() -> Option<u32>,
        clock_origin: Instant,
        config: Option<AdapterConfig>,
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
        let instance = LiteRtpInstance {
            // This is a monotonic physical lifetime, not a logical SDK slot.
            mid: format!("{resource:x}"),
            primary,
            repair,
            cname: cname.into(),
        };
        let initial = if config.is_none() && preparation.direction() == Direction::ClientToEdge {
            let [a, b, ..] = entropy().ok_or(Error::Ssrc)?.to_be_bytes();
            u16::from_be_bytes([a, b]) & 0x7fff
        } else {
            0
        };
        self.prepare(
            generation,
            resource,
            instance,
            clock_origin,
            initial,
            config,
        )
    }

    pub fn prepare(
        &mut self,
        generation: u64,
        resource: u64,
        instance: LiteRtpInstance,
        clock_origin: Instant,
        initial: u16,
        config: Option<AdapterConfig>,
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
        let lifetime = byte_record::Lifetime {
            scope,
            clock_origin,
        };
        let rtc = &mut self.session.rtc;
        let adapter = match (config, &profile.format, direction) {
            (
                Some(AdapterConfig::ByteSender(config)),
                PayloadFormat::ByteRecord { .. },
                Direction::ClientToEdge,
            ) => Adapter::ByteSender(byte_record::Sender::new(&rtp, lifetime, config)?),
            (
                Some(AdapterConfig::ByteReceiver(mut config)),
                PayloadFormat::ByteRecord { .. },
                Direction::EdgeToClient,
            ) => {
                config.mode = preparation.receive_mode().ok_or(InvalidProfile)?;
                Adapter::ByteReceiver(byte_record::Receiver::new(&rtp, lifetime, config)?)
            }
            (None, PayloadFormat::Media { .. }, Direction::ClientToEdge) => Adapter::RawSender {
                next: initial.into(),
            },
            (None, PayloadFormat::Media { .. }, Direction::EdgeToClient) => Adapter::RawReceiver,
            _ => return Err(InvalidProfile.into()),
        };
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
                adapter,
                live: None,
            })),
        );
        Ok(prepared)
    }

    /// Apply a resource result returned by ResourceControl::receive on this
    /// generation, in the same turn. Do not pass unvalidated wire results.
    /// Returns whether local admission or cutoff changed.
    pub fn observe_result(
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
            Some(Outcome::Live(live)) => {
                let Slot::Installed(installed) = slot else {
                    return Ok(false);
                };
                // The first managed submission is revision 1. Warm revisions
                // cannot create a local binding or change its edge identity.
                if installed.live.is_some() || result.revision != 1 {
                    return Ok(false);
                }
                self.session
                    .rtc
                    .set_rtp_encoding_active(installed.instance.primary, true)?;
                installed.live = Some(Admission {
                    control: live.clone(),
                    at: now,
                });
                self.by_primary.insert(installed.instance.primary, resource);
                Ok(true)
            }
            outcome
                if matches!(outcome, Some(Outcome::Retired(_) | Outcome::Gone(_)))
                    || slot.live().is_none() && matches!(outcome, Some(Outcome::Failure(_))) =>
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
    pub fn live_target(&self, target: &LiteResource) -> Option<(u64, LiveBinding<'_>)> {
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
        (mid.as_ref() == live.rtp.mid && packet.header.payload_type == live.rtp.codec.payload_type)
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
            Event::ScopedKeyframeRequested { scope } if self.authorizes(*scope) => {
                Some(Feedback::Refresh(*scope))
            }
            Event::BandwidthEstimate(rate) => Some(Feedback::Budget(*rate)),
            _ => None,
        }
    }

    pub fn enqueue_record(
        &mut self,
        resource: u64,
        bytes: Vec<u8>,
        sampled_at: Instant,
        expires: Instant,
    ) -> Result<(), Error> {
        let Some(Adapter::ByteSender(sender)) =
            self.slots.get_mut(&resource).and_then(Slot::live_adapter)
        else {
            return Err(Error::NotLive);
        };
        Ok(sender.enqueue(bytes, sampled_at, expires)?)
    }

    pub fn poll_record_send(
        &mut self,
        resource: u64,
        now: Instant,
    ) -> Result<byte_record::SendStep, Error> {
        let Some(Adapter::ByteSender(sender)) =
            self.slots.get_mut(&resource).and_then(Slot::live_adapter)
        else {
            return Err(Error::NotLive);
        };
        Ok(sender.poll_send(&mut self.session.rtc, now)?)
    }

    /// Route a ByteRecord event without consuming unrelated media or control.
    /// Return the resource whose assembly the host can now poll.
    pub fn push_record_event(
        &mut self,
        now: Instant,
        event: &pump::Event,
    ) -> Result<Option<u64>, Error> {
        let Some(Primary {
            resource, scope, ..
        }) = self.primary(event)
        else {
            return Ok(None);
        };
        let Some(Adapter::ByteReceiver(receiver)) =
            self.slots.get_mut(&resource).and_then(Slot::live_adapter)
        else {
            return Ok(None);
        };
        Ok(receiver
            .push_event(scope, now, &event.inner)?
            .then_some(resource))
    }

    pub fn poll_record_receive(
        &mut self,
        resource: u64,
        now: Instant,
    ) -> Result<byte_record::ReceiveStep, Error> {
        let Some(Adapter::ByteReceiver(receiver)) =
            self.slots.get_mut(&resource).and_then(Slot::live_adapter)
        else {
            return Err(Error::NotLive);
        };
        receiver.poll(now).map_err(|_| Error::ReceiveTime)
    }

    /// Host timer input, separate from RTC's transport wakeup.
    pub fn record_deadline(&self, resource: u64) -> Option<Instant> {
        let Slot::Installed(installed) = self.slots.get(&resource)? else {
            return None;
        };
        installed.live.as_ref()?;
        match &installed.adapter {
            Adapter::ByteSender(sender) => sender.deadline(),
            Adapter::ByteReceiver(receiver) => receiver.deadline(),
            Adapter::RawSender { .. } | Adapter::RawReceiver => None,
        }
    }

    /// A stale view returns the caller's packet, even across resource or SSRC reuse.
    pub fn sender(&mut self, scope: MediaScope) -> Sender<'_> {
        let installed = resource_id(scope)
            .and_then(|resource| self.slots.get_mut(&resource))
            .and_then(|slot| match slot {
                Slot::Installed(installed)
                    if installed.scope == scope
                        && installed.live.is_some()
                        && matches!(installed.adapter, Adapter::RawSender { .. }) =>
                {
                    Some(installed.as_mut())
                }
                _ => None,
            });
        Sender {
            rtc: &mut self.session.rtc,
            installed,
            max_udp_bytes: MAX_UDP_PAYLOAD_BYTES.into(),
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
        self.session
            .poll_authorized(at, |scope| authorizes(&self.slots, scope))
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
        let admission = installed.live.as_ref()?;
        Some(LiveBinding {
            preparation: &installed.preparation,
            instance: &installed.instance,
            rtp: &installed.rtp,
            admission: &admission.control,
            admitted_at: admission.at,
            scope: installed.scope,
        })
    }

    fn live_adapter(&mut self) -> Option<&mut Adapter> {
        let Self::Installed(installed) = self else {
            return None;
        };
        installed.live.as_ref()?;
        Some(&mut installed.adapter)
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
mod tests;
