//! One installed ByteRecord direction per adapter. The host owns control admission,
//! association routing, clock and wakeups. RTC owns authentication, RTX, pacing
//! and socket handoff; agent-core owns fragmentation, ordering and assembly.

use std::time::{Duration, Instant};

pub use pulsebeam_agent_core::{TopicMode, rtp_data::Step as ReceiveStep};
use pulsebeam_agent_core::{jitter::ClockWentBackwards, rtp_data};
use pulsebeam_core::{
    fabric::{MAX_UDP_PAYLOAD_BYTES, MAX_WAN_RTP_BYTES},
    rtp_wire::{PacketLayout, RTP_HEADER_BYTES},
};
use pulsebeam_proto::{
    native_lite::{Direction, ExtensionForm, InvalidProfile, PayloadFormat},
    state::LiteRtpInstance,
};
use pulsebeam_rtc::{
    BoundedRtp, Event, MID_EXTENSION, MediaScope, RtcConnection, RtpBinding, RtpConfigurationError,
    RtpConfigurationPatch, RtpExtensionForm, RtpWrite, WriteError,
};
use thiserror::Error;

use crate::NegotiatedProfiles;

const CANONICAL_PAYLOAD_BYTES: usize = MAX_WAN_RTP_BYTES - RTP_HEADER_BYTES;
const MAX_SRTP_TAG_BYTES: usize = 16;
const RTX_OSN_BYTES: usize = 2;

/// Host-selected authority and monotonic time origin for a single binding.
/// Use a fresh scope for each lifetime, even across physical connections.
#[derive(Clone, Copy, Debug)]
pub struct Lifetime {
    pub scope: MediaScope,
    pub clock_origin: Instant,
}

#[derive(Clone, Copy, Debug)]
pub struct SendConfig {
    /// Initial primary sequence on this fresh SSRC, with initial SRTP ROC zero.
    pub first_sequence: u16,
    /// Known protected UDP payload budget, capped at Fabric's managed ceiling.
    pub max_udp_bytes: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct ReceiveConfig {
    pub mode: TopicMode,
    pub reorder_delay: Duration,
    pub reorder_distance: u16,
    pub buffered_packets: usize,
    pub buffered_bytes: usize,
    pub assembly_lifetime: Duration,
}

#[derive(Debug, Error)]
pub enum InstallError {
    #[error("not an applicable negotiated ByteRecord profile or instance")]
    Profile(#[from] InvalidProfile),
    #[error("RTP instance collides with an issued identity or live MID")]
    Collision,
    #[error("protected UDP budget cannot fit a ByteRecord fragment")]
    Budget,
    #[error("invalid receive stage limits")]
    ReceiveLimits,
    #[error(transparent)]
    Rtc(#[from] RtpConfigurationError),
}

impl NegotiatedProfiles {
    /// Install an outbound client ByteRecord binding after exact control admission.
    /// Use this handle only with the RTC connection on which it was installed.
    pub fn install_byte_record_sender(
        &self,
        rtc: &mut RtcConnection,
        profile_id: u32,
        instance: &LiteRtpInstance,
        lifetime: Lifetime,
        config: SendConfig,
    ) -> Result<Sender, InstallError> {
        let direction = Direction::ClientToEdge;
        let binding = byte_binding(self, direction, profile_id, instance)?;
        let max_udp_bytes = config.max_udp_bytes.min(usize::from(MAX_UDP_PAYLOAD_BYTES));
        let payload_budget = send_budget(&binding, max_udp_bytes)?;
        let key = BindingKey::new(&binding, lifetime)?;
        let shared = rtp_data::Sender::new(key.stream(payload_budget)?, config.first_sequence);
        key.install(rtc, direction, binding)?;
        Ok(Sender {
            key,
            max_udp_bytes,
            stage: Some(SendStage {
                shared,
                pending: None,
                expires: None,
            }),
        })
    }

    /// Install an inbound client ByteRecord binding after exact control admission.
    /// Only feed events routed from this same connection and resource lifetime.
    pub fn install_byte_record_receiver(
        &self,
        rtc: &mut RtcConnection,
        profile_id: u32,
        instance: &LiteRtpInstance,
        lifetime: Lifetime,
        config: ReceiveConfig,
    ) -> Result<Receiver, InstallError> {
        let direction = Direction::EdgeToClient;
        let binding = byte_binding(self, direction, profile_id, instance)?;
        Receiver::install(rtc, direction, binding, lifetime, config)
    }
}

fn byte_binding(
    profiles: &NegotiatedProfiles,
    direction: Direction,
    profile_id: u32,
    instance: &LiteRtpInstance,
) -> Result<RtpBinding, InvalidProfile> {
    let profile = profiles
        .table()
        .get(profile_id, direction)
        .ok_or(InvalidProfile)?;
    if !matches!(profile.format, PayloadFormat::ByteRecord { .. }) {
        return Err(InvalidProfile);
    }
    let binding = profiles.binding(direction, profile_id, instance)?;
    // A fixed one-byte MID has to fit its RFC 8285 element before installation.
    if profile.extension_form == ExtensionForm::OneByte && !(1..=16).contains(&binding.mid.len()) {
        return Err(InvalidProfile);
    }
    Ok(binding)
}

fn send_budget(binding: &RtpBinding, max_udp_bytes: usize) -> Result<usize, InstallError> {
    let (mid, len) = binding
        .extensions
        .iter()
        .find(|mapping| mapping.uri == MID_EXTENSION)
        .map(|mapping| (mapping.id, binding.mid.len()))
        .ok_or(InvalidProfile)?;
    // No caller metadata is emitted. Allow the larger RFC 8285 element form:
    // the typed RTC API selects fixed layout from all installed mappings.
    let repair = if binding.codec.repair_payload_type.is_some() {
        RTX_OSN_BYTES
    } else {
        0
    };
    let overhead = PacketLayout::new(repair, [(mid, len)].into_iter(), RtpExtensionForm::TwoByte)
        .and_then(|layout| layout.wire_bytes().checked_add(MAX_SRTP_TAG_BYTES))
        .ok_or(InstallError::Budget)?;
    max_udp_bytes
        .checked_sub(overhead)
        .map(|budget| budget.min(CANONICAL_PAYLOAD_BYTES))
        .ok_or(InstallError::Budget)
}

struct BindingKey {
    mid: String,
    primary: u32,
    repair: Option<u32>,
    payload_type: u8,
    lifetime: Lifetime,
}

impl BindingKey {
    fn new(binding: &RtpBinding, lifetime: Lifetime) -> Result<Self, InvalidProfile> {
        let [encoding] = binding.encodings.as_slice() else {
            return Err(InvalidProfile);
        };
        Ok(Self {
            mid: binding.mid.clone(),
            primary: encoding.primary,
            repair: encoding.repair,
            payload_type: binding.codec.payload_type,
            lifetime,
        })
    }

    fn stream(&self, budget: usize) -> Result<rtp_data::ByteStream, InstallError> {
        rtp_data::ByteStream::from_payload_budget(self.primary, self.payload_type, budget)
            .ok_or(InstallError::Budget)
    }

    fn install(
        &self,
        rtc: &mut RtcConnection,
        direction: Direction,
        binding: RtpBinding,
    ) -> Result<(), InstallError> {
        if std::iter::once(self.primary)
            .chain(self.repair)
            .any(|ssrc| rtc.rtp_ssrc_reserved(ssrc))
            || rtc.rtp_configuration().is_some_and(|config| {
                match direction {
                    Direction::ClientToEdge => config.outbound,
                    Direction::EdgeToClient => config.inbound,
                }
                .iter()
                .any(|current| current.mid == self.mid)
            })
        {
            // An addressed RTC patch otherwise replaces the entire direction/MID group.
            return Err(InstallError::Collision);
        }
        let mut patch = RtpConfigurationPatch::default();
        match direction {
            Direction::ClientToEdge => patch.outbound.push(binding),
            Direction::EdgeToClient => patch.inbound.push(binding),
        }
        rtc.update_rtp(patch)?;
        Ok(())
    }

    fn retire(&self, rtc: &mut RtcConnection) -> Result<(), RtpConfigurationError> {
        rtc.update_rtp(RtpConfigurationPatch {
            remove_encodings: [self.primary].into(),
            ..Default::default()
        })
    }
}

/// The next fragment's local RTC admission status, never a socket or remote receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendStep {
    Idle,
    Blocked,
    Admitted { end_of_record: bool },
    Expired,
}

#[derive(Debug, Error)]
pub enum SendError {
    #[error("binding is retired")]
    Retired,
    #[error("invalid record sample, expiry or execution time")]
    Time,
    #[error("local packetizer refused the record: {0:?}")]
    Refused(rtp_data::SendRefused),
    #[error(transparent)]
    Write(#[from] WriteError),
}

pub struct Sender {
    key: BindingKey,
    max_udp_bytes: usize,
    stage: Option<SendStage>,
}

struct SendStage {
    shared: rtp_data::Sender,
    pending: Option<RtpWrite>,
    expires: Option<Instant>,
}

impl Sender {
    /// Hold one bounded record. `sampled_at` is sampling time, not a record ID
    /// or a claim about wall time. No application metadata is carried.
    pub fn enqueue(
        &mut self,
        bytes: Vec<u8>,
        sampled_at: Instant,
        expires: Instant,
    ) -> Result<(), SendError> {
        let stage = self.stage.as_mut().ok_or(SendError::Retired)?;
        if stage.expires.is_some() {
            return Err(SendError::Refused(rtp_data::SendRefused::Busy));
        }
        let origin = self.key.lifetime.clock_origin;
        if sampled_at < origin || expires <= sampled_at {
            return Err(SendError::Time);
        }
        stage
            .shared
            .enqueue(
                bytes,
                sampled_at.duration_since(origin),
                expires.duration_since(origin),
            )
            .map_err(SendError::Refused)?;
        stage.expires = Some(expires);
        Ok(())
    }

    /// Deadline for the not-yet-admitted remainder. RTC does not take a
    /// per-record expiry on admitted fragments.
    pub fn deadline(&self) -> Option<Instant> {
        self.stage.as_ref()?.expires
    }

    /// Attempt one write. After `Blocked`, drive RTC and retry the same packet
    /// on a later host turn, not in a busy loop. A permanent writer error
    /// abandons the unadmitted remainder. Successful writes can yield
    /// `Output::Handoff` with this binding's scope; resolve them using RTC's
    /// normal handoff API after checking host authority.
    pub fn poll_send(
        &mut self,
        rtc: &mut RtcConnection,
        now: Instant,
    ) -> Result<SendStep, SendError> {
        let stage = self.stage.as_mut().ok_or(SendError::Retired)?;
        let elapsed = now
            .checked_duration_since(self.key.lifetime.clock_origin)
            .ok_or(SendError::Time)?;
        let Some(expires) = stage.expires else {
            return Ok(SendStep::Idle);
        };
        if now >= expires {
            stage.clear();
            return Ok(SendStep::Expired);
        }
        let packet = stage
            .pending
            .take()
            .or_else(|| {
                let packet = stage.shared.next_payload(elapsed)?;
                Some(RtpWrite {
                    sequence: packet.sequence,
                    timestamp: packet.timestamp,
                    marker: packet.marker,
                    payload: packet.payload.to_vec().into(),
                    extensions: Vec::new(),
                })
            })
            .ok_or(SendError::Refused(rtp_data::SendRefused::Exhausted))?;
        let end_of_record = packet.marker;
        match rtc.write_rtp_bounded(
            now,
            &self.key.mid,
            Some(self.key.primary),
            packet,
            BoundedRtp {
                max_wire_bytes: self.max_udp_bytes,
                max_primary_wire_bytes: None,
                clock: None,
                scope: Some(self.key.lifetime.scope),
                replace_queued: false,
            },
        ) {
            Ok(()) => {
                if end_of_record {
                    stage.expires = None;
                }
                Ok(SendStep::Admitted { end_of_record })
            }
            Err(rejected) if rejected.reason == WriteError::WouldBlock => {
                stage.pending = Some(rejected.packet);
                Ok(SendStep::Blocked)
            }
            Err(rejected) => {
                stage.clear();
                Err(rejected.reason.into())
            }
        }
    }

    /// Immediately fence local use and retire the exact RTC encoding, including
    /// queued writes and repair. Retry on the same connection if RTC rejects it.
    pub fn retire(&mut self, rtc: &mut RtcConnection) -> Result<(), RtpConfigurationError> {
        self.stage = None;
        self.key.retire(rtc)
    }
}

impl SendStage {
    fn clear(&mut self) {
        self.shared.discard();
        self.pending = None;
        self.expires = None;
    }
}

#[derive(Debug, Error)]
pub enum ReceiveError {
    #[error("invalid receive execution or arrival time")]
    Time,
    #[error("shared receive stage refused the primary: {0:?}")]
    Refused(rtp_data::Refused),
}

pub struct Receiver {
    key: BindingKey,
    mode: TopicMode,
    shared: Option<rtp_data::Receiver>,
}

impl Receiver {
    fn install(
        rtc: &mut RtcConnection,
        direction: Direction,
        binding: RtpBinding,
        lifetime: Lifetime,
        config: ReceiveConfig,
    ) -> Result<Self, InstallError> {
        // This is a normalized primary, not a source projection. MID and RTX
        // already consumed their own wire budgets, and the server can omit MID
        // on a qualified leg. Only the canonical codec-byte ceiling applies here.
        let key = BindingKey::new(&binding, lifetime)?;
        let shared = rtp_data::Receiver::new(
            key.stream(CANONICAL_PAYLOAD_BYTES)?,
            config.reorder_delay,
            config.reorder_distance,
            config.buffered_packets,
            config.buffered_bytes,
        )
        .ok_or(InstallError::ReceiveLimits)?
        .with_assembly_lifetime(config.assembly_lifetime);
        key.install(rtc, direction, binding)?;
        Ok(Self {
            key,
            mode: config.mode,
            shared: Some(shared),
        })
    }

    /// Admit only a normalized primary RTC event in the host-routed exact scope.
    /// `Ok(false)` means unrelated or retired. Pass the event's original scope,
    /// not a replacement scope looked up after an asynchronous delay.
    pub fn push_event(
        &mut self,
        scope: MediaScope,
        now: Instant,
        event: &Event,
    ) -> Result<bool, ReceiveError> {
        let Some(shared) = self.shared.as_mut() else {
            return Ok(false);
        };
        let Event::Rtp {
            mid,
            rid: None,
            packet,
        } = event
        else {
            return Ok(false);
        };
        if scope != self.key.lifetime.scope
            || mid.as_ref() != self.key.mid
            || packet.header.ssrc != self.key.primary
            || packet.header.payload_type != self.key.payload_type
        {
            return Ok(false);
        }
        let origin = self.key.lifetime.clock_origin;
        if packet.arrival < origin || packet.arrival > now {
            return Err(ReceiveError::Time);
        }
        shared
            .push_primary(
                now.duration_since(origin),
                packet.arrival.duration_since(origin),
                packet.header,
                &packet.payload,
                self.mode,
            )
            .map_err(ReceiveError::Refused)?;
        Ok(true)
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.key
            .lifetime
            .clock_origin
            .checked_add(self.shared.as_ref()?.deadline()?)
    }

    /// Poll shared assembly, including at its deadline without new input.
    /// The host maps gaps and completed records to the selected SDK policy.
    pub fn poll(&mut self, now: Instant) -> Result<ReceiveStep, ClockWentBackwards> {
        let Some(shared) = self.shared.as_mut() else {
            return Ok(ReceiveStep::Pending);
        };
        shared.poll(
            now.checked_duration_since(self.key.lifetime.clock_origin)
                .ok_or(ClockWentBackwards)?,
        )
    }

    /// Fence held events and discard assembly, then permanently retire the RTC encoding.
    pub fn retire(&mut self, rtc: &mut RtcConnection) -> Result<(), RtpConfigurationError> {
        self.shared = None;
        self.key.retire(rtc)
    }
}

#[cfg(test)]
mod tests;
