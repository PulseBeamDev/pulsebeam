//! ICE-selected DTLS-SRTP protection with bounded, explicitly committed outputs.
//! No SDP, SCTP association, media routing or congestion-control policy lives here.

mod dtls;
mod ice;
mod output;
mod pending_dtls;
mod srtp;
use output::{OutputQueue, SlotReservation};
use pending_dtls::PendingDtls;

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use is::{Candidate, IceConnectionState, IceCreds};
use str0m::crypto::Fingerprint;
use str0m::crypto::dtls::DtlsCert;

mod buffer;
mod io;
pub mod packet;
pub use buffer::Reservation;
pub use io::*;

pub const DEFAULT_MAX_TRANSPORT_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_MAX_RTP_REPLAY_STATE_BYTES: usize = 1024 * 1024;
pub const DEFAULT_MAX_RTCP_REPLAY_STATE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DtlsRole {
    Active,
    Passive,
}

pub use srtp::{ReplayLimits, RtpMetadata, SrtpError, wan};
use srtp::{outbound_rtp_metadata, outbound_twcc_sequence};

const MAX_EVENTS: usize = 256;
const MAX_CANDIDATE_PAIRS: usize = 128;
// Preselection replay is synchronous and bounded independently of packet bytes.
const MAX_PENDING_DTLS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportState {
    Checking,
    Connecting,
    Connected,
    Draining,
    Closed,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatagramKind {
    Stun,
    Dtls,
    Rtp,
    Rtcp,
    Sctp,
    TerminalSctp { deadline: Instant },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct PathEpoch(u64);

impl PathEpoch {
    pub const fn from_value(value: u64) -> Self {
        Self(value)
    }

    pub const fn value(self) -> u64 {
        self.0
    }

    fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreparedRtpIdentity {
    pub ssrc: u32,
    pub sequence: u16,
    pub index: u64,
    pub twcc_sequence: Option<u16>,
    pub service: RtpService,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RtpService {
    Original,
    Repair,
    Padding,
}

impl TransmitKind {
    pub const fn rtp_service(self) -> Option<RtpService> {
        match self {
            Self::Original { .. } => Some(RtpService::Original),
            Self::Repair { .. } => Some(RtpService::Repair),
            Self::Padding { .. } => Some(RtpService::Padding),
            Self::Control => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum TransportEvent {
    StateChanged(TransportState),
    IceStateChanged(IceConnectionState),
    AuthenticatedPath(AuthenticatedPath),
    Rtp {
        arrival: Instant,
        path_epoch: PathEpoch,
        bytes: Vec<u8>,
        protected_bytes: usize,
        metadata: RtpMetadata,
        ecn: Option<EcnCodepoint>,
    },
    Rtcp {
        arrival: Instant,
        path_epoch: PathEpoch,
        bytes: Vec<u8>,
    },
    SelectedPathChanged {
        previous: Option<NetworkEnvelope>,
        current: Option<NetworkEnvelope>,
        epoch: PathEpoch,
    },
    Data(Vec<u8>),
    Closed,
}

#[derive(Debug, PartialEq, Eq)]
#[cfg(test)]
pub struct TransportTransmit {
    pub source: SocketAddr,
    pub destination: SocketAddr,
    pub bytes: Vec<u8>,
    pub kind: DatagramKind,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PreparedTransmit {
    pub target: TransmitTarget,
    pub classification: TransmitKind,
    pub bytes: Vec<u8>,
    pub kind: DatagramKind,
    pub wire_len: usize,
    pub path_epoch: Option<PathEpoch>,
    pub rtp: Option<PreparedRtpIdentity>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TransportError {
    Closed,
    InvalidInput,
    NotDue,
    QueueFull,
    Configuration,
    Protocol,
    Admission,
    Crypto,
    Timeout,
}

pub type RtpAdmission<'a> =
    dyn FnMut(PreparedRtpIdentity, PathEpoch, usize) -> Result<(), TransportError> + 'a;

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Closed => "transport is closed",
            Self::InvalidInput => "invalid transport input",
            Self::NotDue => "transport deadline is not due",
            Self::QueueFull => "transport queue is full",
            Self::Configuration => "invalid transport configuration",
            Self::Protocol => "transport protocol error",
            Self::Admission => "RTP commit admission failed",
            Self::Crypto => "transport cryptographic failure",
            Self::Timeout => "transport timed out",
        })
    }
}

impl std::error::Error for TransportError {}

pub struct TransportConfig {
    pub local_ice: IceCreds,
    pub local_candidates: Box<[Candidate]>,
    pub remote_ice: IceCreds,
    pub remote_candidates: Box<[Candidate]>,
    pub certificate: DtlsCert,
    pub remote_fingerprint: Fingerprint,
    pub dtls_role: DtlsRole,
    pub ice_controlling: bool,
    pub ice_tie_breaker: u64,
    pub max_candidate_pairs: usize,
    pub max_events: usize,
    pub max_output_bytes: usize,
    inbound_payload_types: Box<[u8]>,
    outbound_payload_types: Box<[u8]>,
    pub replay_limits: srtp::ReplayLimits,
}

impl TransportConfig {
    pub fn new(
        local_ice: IceCreds,
        local_candidate: Candidate,
        remote_ice: IceCreds,
        remote_candidates: Box<[Candidate]>,
        certificate: DtlsCert,
        remote_fingerprint: Fingerprint,
        dtls_role: DtlsRole,
    ) -> Self {
        Self::from_candidates(
            local_ice,
            vec![local_candidate].into_boxed_slice(),
            remote_ice,
            remote_candidates,
            certificate,
            remote_fingerprint,
            dtls_role,
        )
    }

    pub fn from_candidates(
        local_ice: IceCreds,
        local_candidates: Box<[Candidate]>,
        remote_ice: IceCreds,
        remote_candidates: Box<[Candidate]>,
        certificate: DtlsCert,
        remote_fingerprint: Fingerprint,
        dtls_role: DtlsRole,
    ) -> Self {
        Self {
            local_ice,
            local_candidates,
            remote_ice,
            remote_candidates,
            certificate,
            remote_fingerprint,
            dtls_role,
            ice_controlling: false,
            ice_tie_breaker: 1,
            max_candidate_pairs: MAX_CANDIDATE_PAIRS,
            max_events: MAX_EVENTS,
            max_output_bytes: DEFAULT_MAX_TRANSPORT_OUTPUT_BYTES,
            inbound_payload_types: (0..=127)
                .filter(|payload| !(64..=95).contains(payload))
                .collect(),
            outbound_payload_types: Box::new([]),
            replay_limits: srtp::ReplayLimits::default(),
        }
    }

    pub fn with_ice_role(mut self, controlling: bool, tie_breaker: u64) -> Self {
        self.ice_controlling = controlling;
        self.ice_tie_breaker = tie_breaker;
        self
    }

    pub fn with_rtp_payload_types(mut self, inbound: Box<[u8]>, outbound: Box<[u8]>) -> Self {
        self.inbound_payload_types = inbound;
        self.outbound_payload_types = outbound;
        self
    }

    pub fn validate(&self) -> Result<(), TransportError> {
        if self.max_candidate_pairs == 0
            || self.max_events == 0
            || self.max_candidate_pairs > MAX_CANDIDATE_PAIRS
            || self.max_events > MAX_EVENTS
            || self.ice_tie_breaker == 0
            || self.ice_controlling && self.remote_candidates.is_empty()
            || self.remote_candidates.len() > self.max_candidate_pairs
            || self.local_candidates.is_empty()
            || self.remote_fingerprint.hash_func != "sha-256"
            || self.remote_fingerprint.bytes.len() != 32
            || Self::validate_rtp_payload_types(&self.inbound_payload_types).is_err()
            || Self::validate_rtp_payload_types(&self.outbound_payload_types).is_err()
        {
            return Err(TransportError::Configuration);
        }
        Ok(())
    }

    pub fn validate_rtp_payload_types(payload_types: &[u8]) -> Result<(), TransportError> {
        if payload_types.len() > 128
            || payload_types
                .iter()
                .any(|payload_type| *payload_type > 127 || (64..=95).contains(payload_type))
        {
            return Err(TransportError::Configuration);
        }
        Ok(())
    }
}

pub struct Transport {
    selected: Option<SelectedPath>,
    next_path_epoch: PathEpoch,
    state: TransportState,
    last_now: Option<Instant>,
    ice: ice::IceLayer,
    dtls: Option<dtls::DtlsLayer>,
    srtp: Option<srtp::SrtpLayer>,
    allowed_inbound_ssrcs: Option<BTreeSet<u32>>,
    retired_inbound_ssrcs: BTreeSet<u32>,
    reserved_inbound_ssrcs: usize,
    replay_limits: srtp::ReplayLimits,
    certificate: Option<DtlsCert>,
    local_fingerprint: Fingerprint,
    remote_fingerprint: Fingerprint,
    dtls_role: DtlsRole,
    inbound_payload_types: Box<[u8]>,
    outbound_payload_types: Box<[u8]>,
    events: VecDeque<TransportEvent>,
    transmissions: OutputQueue,
    pending_dtls: PendingDtls,
    next_deadline: Option<Instant>,
    max_events: usize,
    dropped_inputs: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NetworkEnvelope {
    Udp {
        local: SocketAddr,
        remote: SocketAddr,
    },
    IceTcp {
        local: SocketAddr,
        remote: SocketAddr,
    },
}

impl NetworkEnvelope {
    fn secure_body_limit(&self) -> Option<usize> {
        match self {
            Self::Udp { .. } => Some(pulsebeam_dtls::IPV6_MIN_MTU_UDP_PAYLOAD_BYTES),
            Self::IceTcp { .. } => Some(usize::from(u16::MAX)),
        }
    }

    fn source(&self) -> SocketAddr {
        match self {
            Self::Udp { remote, .. } | Self::IceTcp { remote, .. } => *remote,
        }
    }

    fn destination(&self) -> SocketAddr {
        match self {
            Self::Udp { local, .. } | Self::IceTcp { local, .. } => *local,
        }
    }

    fn protocol(&self) -> is::Protocol {
        match self {
            Self::Udp { .. } => is::Protocol::Udp,
            Self::IceTcp { .. } => is::Protocol::Tcp,
        }
    }
    fn target(&self) -> TransmitTarget {
        match self {
            Self::Udp { local, remote } => TransmitTarget::Udp {
                local: *local,
                remote: *remote,
                ecn: None,
            },
            Self::IceTcp { local, remote } => TransmitTarget::IceTcp {
                local: *local,
                remote: *remote,
            },
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectedPath {
    envelope: NetworkEnvelope,
    epoch: Option<PathEpoch>,
}

impl SelectedPath {
    fn unselected(envelope: NetworkEnvelope) -> Self {
        Self {
            envelope,
            epoch: None,
        }
    }
    fn source(&self) -> SocketAddr {
        self.envelope.source()
    }
    fn destination(&self) -> SocketAddr {
        self.envelope.destination()
    }
    fn protocol(&self) -> is::Protocol {
        self.envelope.protocol()
    }
    fn target(&self) -> TransmitTarget {
        self.envelope.target()
    }
}

impl Transport {
    pub fn new(config: TransportConfig, now: Instant) -> Result<Self, TransportError> {
        config.validate()?;
        let provider = str0m::crypto::from_feature_flags();
        let remote_fingerprint = config.remote_fingerprint;
        let local_fingerprint = Fingerprint {
            hash_func: "sha-256".to_owned(),
            bytes: provider
                .sha256_provider
                .sha256(&config.certificate.certificate)
                .to_vec(),
        };
        let ice = ice::IceLayer::new(
            config.local_ice,
            &config.local_candidates,
            config.remote_ice,
            &config.remote_candidates,
            config.ice_controlling,
            config.max_candidate_pairs,
            config.ice_tie_breaker,
        );
        let mut transport = Self {
            selected: None,
            next_path_epoch: PathEpoch(0),
            state: TransportState::Checking,
            last_now: Some(now),
            ice,
            dtls: None,
            srtp: None,
            certificate: Some(config.certificate),
            local_fingerprint,
            remote_fingerprint,
            dtls_role: config.dtls_role,
            allowed_inbound_ssrcs: None,
            retired_inbound_ssrcs: BTreeSet::new(),
            reserved_inbound_ssrcs: 0,
            replay_limits: config.replay_limits,
            inbound_payload_types: config.inbound_payload_types,
            outbound_payload_types: config.outbound_payload_types,

            events: VecDeque::new(),
            transmissions: OutputQueue::new(config.max_output_bytes),
            pending_dtls: PendingDtls::new(config.max_output_bytes),
            next_deadline: None,
            max_events: config.max_events,
            dropped_inputs: 0,
        };
        transport.push_event(TransportEvent::StateChanged(TransportState::Checking))?;
        transport
            .ice
            .handle_timeout(now)
            .map_err(|_| TransportError::Protocol)?;
        transport.drain_ice(now, &provider)?;
        Ok(transport)
    }

    pub fn state(&self) -> TransportState {
        self.state
    }

    pub fn local_fingerprint(&self) -> &Fingerprint {
        &self.local_fingerprint
    }

    #[cfg(test)]
    fn negotiated_security(
        &self,
    ) -> Option<(
        str0m::crypto::dtls::ProtocolVersion,
        str0m::crypto::dtls::SrtpProfile,
    )> {
        let dtls = self.dtls.as_ref()?;
        Some((dtls.protocol_version()?, dtls.negotiated_profile()?))
    }

    fn is_terminal(&self) -> bool {
        matches!(self.state, TransportState::Closed | TransportState::Failed)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        if self.is_terminal() {
            None
        } else {
            self.next_deadline
        }
    }

    pub fn has_pending_output(&self) -> bool {
        self.has_pending_events() || !self.transmissions.is_empty()
    }

    pub fn has_pending_events(&self) -> bool {
        !self.events.is_empty()
    }

    pub fn poll_event(&mut self) -> Option<TransportEvent> {
        if let Some(index) = self
            .events
            .iter()
            .rposition(|event| matches!(event, TransportEvent::SelectedPathChanged { .. }))
        {
            let latest = self.events.remove(index);
            // The next commit uses the current path, never an intermediate queued epoch.
            self.events
                .retain(|event| !matches!(event, TransportEvent::SelectedPathChanged { .. }));
            return latest;
        }
        self.events.pop_front()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn reselect_path_for_test(&mut self) -> Result<(), TransportError> {
        let selected = self.selected.clone().ok_or(TransportError::Protocol)?;
        self.select_path(SelectedPath::unselected(selected.envelope))
    }

    pub fn can_send_user_data(&self) -> bool {
        self.state == TransportState::Connected && self.selected.is_some()
    }

    /// Check the selected path before submitting already protected media.
    pub fn prepared_path_is_current(&self, prepared: &PreparedTransmit) -> bool {
        self.can_send_user_data()
            && prepared.path_epoch.is_some_and(|epoch| {
                self.selected.as_ref().and_then(|path| path.epoch) == Some(epoch)
            })
    }

    /// Identity of the selected path for authenticated RTP; not a size qualification.
    pub fn authenticated_rtp_epoch(&self) -> Option<PathEpoch> {
        if !self.can_send_user_data() || self.srtp.is_none() {
            return None;
        }
        self.selected.as_ref()?.epoch
    }

    /// The current authenticated RTP path, if it is direct UDP. This epoch
    /// describes identity only; it is not a socket or PMTU qualification.
    pub fn direct_udp_rtp_epoch(&self) -> Option<PathEpoch> {
        let path = self.selected.as_ref()?;
        if self.state != TransportState::Connected
            || self.srtp.is_none()
            || !matches!(path.envelope, NetworkEnvelope::Udp { .. })
        {
            return None;
        }
        path.epoch
    }

    pub fn smoothed_rtt(&self) -> Option<Duration> {
        self.ice.smoothed_rtt()
    }

    pub const fn dropped_inputs(&self) -> u64 {
        self.dropped_inputs
    }

    #[cfg(test)]
    pub fn poll_transmit(&mut self) -> Option<TransportTransmit> {
        let item = self.poll_prepared()?;
        let TransmitTarget::Udp { local, remote, .. } = item.target else {
            return None;
        };
        Some(TransportTransmit {
            source: local,
            destination: remote,
            bytes: item.bytes,
            kind: item.kind,
        })
    }

    pub fn poll_prepared(&mut self) -> Option<PreparedTransmit> {
        self.transmissions.pop_front()
    }

    pub fn classify(bytes: &[u8]) -> Option<DatagramKind> {
        let first = *bytes.first()?;
        if bytes.len() >= 20
            && first & 0xc0 == 0
            && bytes.get(4..8) == Some(&[0x21, 0x12, 0xa4, 0x42])
        {
            return Some(DatagramKind::Stun);
        }
        if (20..=64).contains(&first) {
            return Some(DatagramKind::Dtls);
        }
        if first & 0xc0 != 0x80 {
            return None;
        }
        if bytes.len() < 4 {
            return None;
        }
        let second = *bytes.get(1)?;
        if (192..=223).contains(&second) {
            let length = usize::from(u16::from_be_bytes([*bytes.get(2)?, *bytes.get(3)?]))
                .checked_add(1)?
                .checked_mul(4)?;
            if length >= 8 && length <= bytes.len() {
                return Some(DatagramKind::Rtcp);
            }
            return None;
        }
        (bytes.len() >= 12).then_some(DatagramKind::Rtp)
    }

    #[cfg(test)]
    pub fn handle_datagram(
        &mut self,
        now: Instant,
        source: SocketAddr,
        destination: SocketAddr,
        bytes: Vec<u8>,
    ) -> Result<(), TransportError> {
        self.handle_envelope(
            now,
            now,
            SelectedPath::unselected(NetworkEnvelope::Udp {
                local: destination,
                remote: source,
            }),
            &bytes,
            None,
        )
    }

    fn handle_envelope(
        &mut self,
        now: Instant,
        arrival: Instant,
        path: SelectedPath,
        bytes: &[u8],
        ecn: Option<EcnCodepoint>,
    ) -> Result<(), TransportError> {
        self.observe(now)?;
        if bytes.is_empty() {
            self.drop_input();
            return Ok(());
        }
        let Some(kind) = Self::classify(bytes) else {
            self.drop_input();
            return Ok(());
        };
        let source = path.source();
        let destination = path.destination();
        let proto = path.protocol();
        match kind {
            DatagramKind::Stun => {
                if !self.local_candidates_contains(destination, proto) {
                    self.drop_input();
                    return Ok(());
                }
                match self
                    .ice
                    .handle_packet(now, source, destination, proto, bytes)
                {
                    Ok(authenticated) => {
                        if authenticated {
                            self.push_event(TransportEvent::AuthenticatedPath(
                                AuthenticatedPath {
                                    protocol: match path.envelope {
                                        NetworkEnvelope::Udp { .. } => NetworkProtocol::Udp,
                                        NetworkEnvelope::IceTcp { .. } => NetworkProtocol::IceTcp,
                                    },
                                    local: destination,
                                    remote: source,
                                    arrival,
                                },
                            ))?;
                        }
                        let provider = str0m::crypto::from_feature_flags();
                        self.drain_ice(now, &provider)?;
                        // ICE nomination is tuple-based and may not repeat on a new stream.
                        if authenticated
                            && !self.is_terminal()
                            && matches!(path.envelope, NetworkEnvelope::IceTcp { .. })
                            && self.selected.is_none()
                            && self.ice.accepts_tuple(source, destination, proto)
                        {
                            self.select_path(path)?;
                        }
                    }
                    Err(_) => self.drop_input(),
                }
            }
            DatagramKind::Dtls => {
                let provider = str0m::crypto::from_feature_flags();
                self.drain_ice(now, &provider)?;
                if self.is_terminal() {
                    return Ok(());
                }
                if !self.accepts_path(&path) {
                    if self.state == TransportState::Connecting && self.can_queue_path(&path) {
                        self.select_path(path.clone())?;
                    } else if self.can_queue_path(&path)
                        && self.pending_dtls.len() < MAX_PENDING_DTLS
                        && self.pending_dtls.try_push(path, bytes)
                    {
                        return Ok(());
                    } else {
                        self.drop_input();
                        return Ok(());
                    }
                }
                self.handle_dtls_packet(now, path, bytes, &provider)?;
            }
            DatagramKind::Rtp | DatagramKind::Rtcp => {
                if self.state != TransportState::Connected || !self.accepts_path(&path) {
                    self.drop_input();
                    return Ok(());
                }
                if kind == DatagramKind::Rtp
                    && bytes
                        .get(8..12)
                        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
                        .map(u32::from_be_bytes)
                        .is_none_or(|ssrc| !self.allows_inbound_ssrc(ssrc))
                {
                    self.drop_input();
                    return Ok(());
                }
                let Some(srtp) = self.srtp.as_mut() else {
                    return Ok(());
                };
                match kind {
                    DatagramKind::Rtp => {
                        let protected_bytes = bytes.len();
                        match srtp.unprotect_rtp(bytes, self.allowed_inbound_ssrcs.is_some()) {
                            Ok((bytes, metadata)) => {
                                if self.inbound_payload_types.contains(&metadata.payload_type) {
                                    let path_epoch = self
                                        .selected
                                        .as_ref()
                                        .and_then(|selected| selected.epoch)
                                        .ok_or(TransportError::Protocol)?;
                                    self.push_event(TransportEvent::Rtp {
                                        arrival,
                                        path_epoch,
                                        bytes,
                                        protected_bytes,
                                        metadata,
                                        ecn,
                                    })?;
                                }
                            }
                            Err(
                                SrtpError::Replay
                                | SrtpError::InvalidPacket
                                | SrtpError::OutputFull
                                | SrtpError::OutputTooLarge,
                            ) => self.drop_input(),
                            Err(SrtpError::Crypto) => self.fail(TransportError::Crypto)?,
                            Err(SrtpError::UnsupportedProfile) => {
                                self.fail(TransportError::Protocol)?;
                            }
                        }
                    }
                    DatagramKind::Rtcp => match srtp.unprotect_rtcp(bytes) {
                        Ok(bytes) => {
                            let path_epoch = self
                                .selected
                                .as_ref()
                                .and_then(|selected| selected.epoch)
                                .ok_or(TransportError::Protocol)?;
                            self.push_event(TransportEvent::Rtcp {
                                arrival,
                                path_epoch,
                                bytes,
                            })?;
                        }
                        Err(
                            SrtpError::Replay
                            | SrtpError::InvalidPacket
                            | SrtpError::OutputFull
                            | SrtpError::OutputTooLarge,
                        ) => self.drop_input(),
                        Err(SrtpError::Crypto) => self.fail(TransportError::Crypto)?,
                        Err(SrtpError::UnsupportedProfile) => {
                            self.fail(TransportError::Protocol)?;
                        }
                    },
                    _ => {}
                }
            }
            DatagramKind::Sctp | DatagramKind::TerminalSctp { .. } => self.drop_input(),
        }
        Ok(())
    }

    pub fn receive(
        &mut self,
        now: Instant,
        arrival: Instant,
        input: NetworkInput,
    ) -> Result<(), TransportError> {
        match input {
            NetworkInput::Udp {
                local,
                remote,
                payload,
                ecn,
            } => self.handle_envelope(
                now,
                arrival,
                SelectedPath::unselected(NetworkEnvelope::Udp { local, remote }),
                &payload,
                ecn,
            ),
            NetworkInput::IceTcp {
                local,
                remote,
                frame,
            } => {
                let Ok(payload) = validate_rfc4571(&frame) else {
                    self.drop_input();
                    return Ok(());
                };
                if !self.local_candidates_contains(local, is::Protocol::Tcp) {
                    self.drop_input();
                    return Ok(());
                }
                self.handle_envelope(
                    now,
                    arrival,
                    SelectedPath::unselected(NetworkEnvelope::IceTcp { local, remote }),
                    payload,
                    None,
                )
            }
        }
    }

    fn local_candidates_contains(&self, address: SocketAddr, proto: is::Protocol) -> bool {
        self.ice.has_local_candidate(address, proto)
    }

    pub fn handle_timeout(&mut self, now: Instant) -> Result<(), TransportError> {
        self.observe(now)?;
        let Some(deadline) = self.next_deadline else {
            return Err(TransportError::NotDue);
        };
        if now < deadline {
            return Err(TransportError::NotDue);
        }
        self.ice
            .handle_timeout(now)
            .map_err(|_| TransportError::Protocol)?;
        if let Some(dtls) = self.dtls.as_mut()
            && dtls.next_deadline().is_some_and(|value| now >= value)
            && let Err(error) = dtls.handle_timeout(now)
        {
            self.fail(error_to_transport(error))?;
        }
        let provider = str0m::crypto::from_feature_flags();
        self.drain_ice(now, &provider)?;
        self.drain_dtls(DatagramKind::Dtls)
    }

    /// Protected RTP bytes at the selected transport handoff, including the
    /// RFC 4571 prefix on TCP. Does not reserve or consume an SRTP index.
    pub fn rtp_wire_bytes(&self, plaintext: usize) -> Result<usize, SrtpError> {
        let path = self.selected.as_ref().ok_or(SrtpError::InvalidPacket)?;
        let srtp = self.srtp.as_ref().ok_or(SrtpError::InvalidPacket)?;
        let layout = srtp
            .rtp_layout(plaintext)?
            .check_limit(path.envelope.secure_body_limit())?;
        let prefix = match path.envelope {
            NetworkEnvelope::Udp { .. } => 0,
            NetworkEnvelope::IceTcp { .. } => 2,
        };
        layout
            .wire_bytes
            .checked_add(prefix)
            .ok_or(SrtpError::OutputTooLarge)
    }

    pub fn send_rtp_with_info(
        &mut self,
        packet: &[u8],
        index: u64,
        classification: TransmitKind,
        twcc_extension_id: Option<u8>,
        admission: &mut RtpAdmission<'_>,
    ) -> Result<(), TransportError> {
        self.send_secure(
            packet,
            Some(index),
            DatagramKind::Rtp,
            classification,
            twcc_extension_id,
            Some(admission),
        )
    }

    pub fn send_rtcp(&mut self, packet: &[u8]) -> Result<(), TransportError> {
        self.send_secure(
            packet,
            None,
            DatagramKind::Rtcp,
            TransmitKind::Control,
            None,
            None,
        )
    }

    pub fn send_sctp(&mut self, packet: &[u8], now: Instant) -> Result<(), TransportError> {
        self.send_sctp_as(packet, now, DatagramKind::Sctp)
    }

    pub fn send_terminal_sctp(
        &mut self,
        packet: &[u8],
        now: Instant,
        deadline: Instant,
    ) -> Result<(), TransportError> {
        self.send_sctp_as(packet, now, DatagramKind::TerminalSctp { deadline })
    }

    fn send_sctp_as(
        &mut self,
        packet: &[u8],
        now: Instant,
        packet_kind: DatagramKind,
    ) -> Result<(), TransportError> {
        if !self.can_send_user_data() {
            return Err(TransportError::Protocol);
        }
        self.dtls
            .as_mut()
            .ok_or(TransportError::InvalidInput)?
            .tick(now)
            .map_err(error_to_transport)?;
        if matches!(packet_kind, DatagramKind::TerminalSctp { .. }) {
            // Timer work must not inherit the application datagram's class.
            self.drain_dtls(DatagramKind::Dtls)?;
        }
        self.dtls
            .as_mut()
            .ok_or(TransportError::InvalidInput)?
            .send_application_data(packet)
            .map_err(error_to_transport)?;
        self.drain_dtls(packet_kind)
    }

    pub fn close(&mut self, now: Instant) -> Result<(), TransportError> {
        if self.is_terminal() {
            return Err(TransportError::Closed);
        }
        let dtls = self.dtls.take();
        self.clear_dtls_epoch();
        if let Some(mut dtls) = dtls {
            if let Err(error) = dtls.close(now) {
                return self.fail(error_to_transport(error));
            }
            self.queue_dtls_packets(&mut dtls, DatagramKind::Dtls)?;
        }
        self.state = TransportState::Closed;
        self.push_event(TransportEvent::Closed)
    }

    pub fn abort(&mut self) {
        self.state = TransportState::Closed;
        self.clear_dtls_epoch();
        self.allowed_inbound_ssrcs = None;
        self.retired_inbound_ssrcs.clear();
    }

    fn send_secure(
        &mut self,
        packet: &[u8],
        index: Option<u64>,
        kind: DatagramKind,
        classification: TransmitKind,
        twcc_extension_id: Option<u8>,
        admission: Option<&mut RtpAdmission<'_>>,
    ) -> Result<(), TransportError> {
        if self.state != TransportState::Connected {
            return Err(
                if matches!(self.state, TransportState::Closed | TransportState::Failed) {
                    TransportError::Closed
                } else {
                    TransportError::Protocol
                },
            );
        }
        let Some(path) = self.selected.clone() else {
            return Err(TransportError::Protocol);
        };
        if kind == DatagramKind::Rtp {
            let payload_type = packet.get(1).ok_or(TransportError::InvalidInput)? & 0x7f;
            if !self.accepts_payload_type(payload_type) {
                return Err(TransportError::InvalidInput);
            }
        }
        let rtp = if kind == DatagramKind::Rtp {
            let metadata =
                outbound_rtp_metadata(packet).map_err(|_| TransportError::InvalidInput)?;
            let twcc_sequence = outbound_twcc_sequence(packet, twcc_extension_id)
                .map_err(|_| TransportError::InvalidInput)?;
            if twcc_extension_id.is_some() && twcc_sequence.is_none() {
                return Err(TransportError::InvalidInput);
            }
            Some(PreparedRtpIdentity {
                ssrc: metadata.ssrc,
                sequence: metadata.sequence,
                index: index.ok_or(TransportError::InvalidInput)?,
                twcc_sequence,
                service: classification
                    .rtp_service()
                    .ok_or(TransportError::InvalidInput)?,
            })
        } else {
            None
        };
        let Some(srtp) = self.srtp.as_mut() else {
            return Err(TransportError::Protocol);
        };
        let wire_limit = path.envelope.secure_body_limit();
        let layout = match kind {
            DatagramKind::Rtp => srtp.rtp_layout(packet.len()),
            DatagramKind::Rtcp => srtp.rtcp_layout(packet.len()),
            _ => Err(SrtpError::InvalidPacket),
        }
        .and_then(|layout| layout.check_limit(wire_limit))
        .map_err(|error| match error {
            SrtpError::OutputTooLarge => TransportError::Protocol,
            _ => TransportError::Crypto,
        })?;
        let prefix = match path.envelope {
            NetworkEnvelope::Udp { .. } => None,
            NetworkEnvelope::IceTcp { .. } => Some(
                u16::try_from(layout.wire_bytes)
                    .map_err(|_| TransportError::Protocol)?
                    .to_be_bytes(),
            ),
        };
        let prefix_len = prefix.map_or(0, |bytes| bytes.len());
        let wire_len = prefix_len
            .checked_add(layout.wire_bytes)
            .ok_or(TransportError::Protocol)?;
        let mut bytes = self.transmissions.secure_packet(layout, prefix)?;
        let reservation = self.transmissions.reserve_slot(bytes.capacity())?;
        if let Some(identity) = rtp {
            let epoch = path.epoch.ok_or(TransportError::Protocol)?;
            let admit = admission.ok_or(TransportError::Admission)?;
            admit(identity, epoch, wire_len)?;
        }
        let output = bytes
            .as_mut_slice()
            .get_mut(prefix_len..)
            .ok_or(TransportError::Protocol)?;
        let written = match kind {
            DatagramKind::Rtp => srtp.protect_rtp_into(
                packet,
                index.ok_or(TransportError::InvalidInput)?,
                wire_limit,
                output,
            ),
            DatagramKind::Rtcp => srtp.protect_rtcp_into(packet, wire_limit, output),
            _ => Err(SrtpError::InvalidPacket),
        }
        .map_err(|_| TransportError::Crypto)?;
        if written != layout.wire_bytes {
            return Err(TransportError::Crypto);
        }
        bytes.truncate(wire_len);
        self.enqueue_transmit(path, bytes, kind, rtp, classification, reservation)
    }

    fn drain_ice(
        &mut self,
        now: Instant,
        provider: &str0m::crypto::CryptoProvider,
    ) -> Result<(), TransportError> {
        while let Some((proto, source, destination, bytes)) = self.ice.poll_transmit() {
            let Some(path) = self.path_for_tuple(proto, source, destination) else {
                self.drop_input();
                continue;
            };
            self.prepare_transmit(path, bytes, DatagramKind::Stun, None, TransmitKind::Control)?;
        }
        while let Some(event) = self.ice.poll_event() {
            match event {
                ice::IceEvent::StateChanged(state) => {
                    self.push_event(TransportEvent::IceStateChanged(state))?;
                    if state == IceConnectionState::Disconnected {
                        self.fail(TransportError::Timeout)?;
                    }
                }
                ice::IceEvent::Nominated {
                    proto,
                    source,
                    destination,
                } => {
                    let Some(path) = self.path_for_tuple(proto, source, destination) else {
                        self.drop_input();
                        continue;
                    };
                    self.nominate_dtls_path(now, path, provider)?;
                }
                ice::IceEvent::Restart => {
                    if self.dtls.is_some() {
                        self.fail(TransportError::Protocol)?;
                    }
                    self.clear_selected_path()?;
                    self.srtp = None;
                    self.pending_dtls.clear();
                    self.state = TransportState::Checking;
                    self.push_event(TransportEvent::StateChanged(TransportState::Checking))?;
                }
            }
        }
        self.drain_pending_dtls(now, provider)?;
        if self.is_terminal() {
            return Ok(());
        }
        let ice_deadline = self.ice.next_deadline();
        let dtls_deadline = self.dtls.as_ref().and_then(dtls::DtlsLayer::next_deadline);
        self.next_deadline = match (ice_deadline, dtls_deadline) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (left, None) | (None, left) => left,
        };
        Ok(())
    }

    fn nominate_dtls_path(
        &mut self,
        now: Instant,
        path: SelectedPath,
        provider: &str0m::crypto::CryptoProvider,
    ) -> Result<(), TransportError> {
        if self.is_terminal() {
            return Err(TransportError::Closed);
        }
        self.select_path(path)?;
        if self.dtls.is_none() {
            self.state = TransportState::Connecting;
            self.push_event(TransportEvent::StateChanged(TransportState::Connecting))?;
            self.start_dtls(now, provider)?;
        }
        Ok(())
    }

    fn associate_admitted_dtls(
        &mut self,
        now: Instant,
        path: SelectedPath,
        provider: &str0m::crypto::CryptoProvider,
    ) -> Result<(), TransportError> {
        if self.is_terminal() {
            return Err(TransportError::Closed);
        }
        if self.dtls.is_none() {
            self.select_path(path)?;
            self.state = TransportState::Connecting;
            self.start_dtls(now, provider)?;
        }
        Ok(())
    }

    fn start_dtls(
        &mut self,
        now: Instant,
        provider: &str0m::crypto::CryptoProvider,
    ) -> Result<(), TransportError> {
        let Some(certificate) = self.certificate.take() else {
            return self.fail(TransportError::Configuration);
        };
        let dtls = dtls::DtlsLayer::new(
            certificate,
            self.remote_fingerprint.clone(),
            self.dtls_role == DtlsRole::Active,
            now,
            provider,
        );
        match dtls {
            Ok(dtls) => self.dtls = Some(dtls),
            Err(error) => return self.fail(error_to_transport(error)),
        }
        self.drain_dtls(DatagramKind::Dtls)
    }

    fn queue_dtls_packets(
        &mut self,
        dtls: &mut dtls::DtlsLayer,
        packet_kind: DatagramKind,
    ) -> Result<(), TransportError> {
        // Records produced without a live path are discarded with the drain.
        if let Some(path) = self.selected.clone() {
            while let Some(bytes) = dtls.poll_packet() {
                if let Err(error) = self.prepare_transmit(
                    path.clone(),
                    bytes,
                    packet_kind,
                    None,
                    TransmitKind::Control,
                ) {
                    return self.fail(error);
                }
            }
        } else {
            while dtls.poll_packet().is_some() {}
        }
        Ok(())
    }

    fn drain_dtls(&mut self, packet_kind: DatagramKind) -> Result<(), TransportError> {
        let Some(mut dtls) = self.dtls.take() else {
            return Ok(());
        };
        if dtls.closed() {
            self.clear_dtls_epoch();
            self.state = TransportState::Closed;
            return self.push_event(TransportEvent::Closed);
        }
        self.queue_dtls_packets(&mut dtls, packet_kind)?;
        while let Some(event) = dtls.poll_event() {
            match event {
                dtls::DtlsEvent::KeyingMaterial(material, profile) => {
                    if !dtls.connected() || self.state != TransportState::Connecting {
                        return self.fail(TransportError::Protocol);
                    }
                    let provider = str0m::crypto::from_feature_flags();
                    let Ok(srtp) = srtp::SrtpLayer::new(
                        material,
                        profile,
                        self.dtls_role == DtlsRole::Active,
                        &provider,
                        self.replay_limits,
                        self.reserved_inbound_ssrcs,
                    ) else {
                        return self.fail(TransportError::Crypto);
                    };
                    self.srtp = Some(srtp);
                    self.state = TransportState::Connected;
                    self.push_event(TransportEvent::StateChanged(TransportState::Connected))?;
                }
                dtls::DtlsEvent::ApplicationData(data) => {
                    if self.state != TransportState::Connected {
                        return self.fail(TransportError::Protocol);
                    }
                    self.push_event(TransportEvent::Data(data))?;
                }
            }
        }
        let ice_deadline = self.ice.next_deadline();
        self.next_deadline = match (ice_deadline, dtls.next_deadline()) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (left, None) | (None, left) => left,
        };
        self.dtls = Some(dtls);
        Ok(())
    }

    fn handle_dtls_packet(
        &mut self,
        now: Instant,
        path: SelectedPath,
        bytes: &[u8],
        provider: &str0m::crypto::CryptoProvider,
    ) -> Result<(), TransportError> {
        self.associate_admitted_dtls(now, path, provider)?;
        let Some(dtls) = self.dtls.as_mut() else {
            return Ok(());
        };
        if let Err(error) = dtls.handle_packet(bytes, now) {
            return self.fail(error_to_transport(error));
        }
        self.drain_dtls(DatagramKind::Dtls)
    }

    fn drain_pending_dtls(
        &mut self,
        now: Instant,
        provider: &str0m::crypto::CryptoProvider,
    ) -> Result<(), TransportError> {
        let Some(selected) = self.selected.clone() else {
            return Ok(());
        };
        let mut pending = self.pending_dtls.take();
        while let Some((path, bytes)) = pending.pop_front() {
            if path.envelope == selected.envelope
                && self
                    .ice
                    .accepts_tuple(path.source(), path.destination(), path.protocol())
            {
                self.handle_dtls_packet(now, path, &bytes, provider)?;
                if self.is_terminal() {
                    break;
                }
            }
        }
        Ok(())
    }

    fn observe(&mut self, now: Instant) -> Result<(), TransportError> {
        if self.is_terminal() {
            return Err(TransportError::Closed);
        }
        if self.last_now.is_some_and(|previous| now < previous) {
            return Err(TransportError::InvalidInput);
        }
        self.last_now = Some(now);
        Ok(())
    }

    fn prepare_transmit(
        &mut self,
        path: SelectedPath,
        mut bytes: Vec<u8>,
        kind: DatagramKind,
        rtp: Option<PreparedRtpIdentity>,
        classification: TransmitKind,
    ) -> Result<(), TransportError> {
        if path
            .envelope
            .secure_body_limit()
            .is_some_and(|limit| bytes.len() > limit)
        {
            return Err(TransportError::Protocol);
        }
        if matches!(path.envelope, NetworkEnvelope::IceTcp { .. }) {
            let length = u16::try_from(bytes.len()).map_err(|_| TransportError::Protocol)?;
            let mut frame = length.to_be_bytes().to_vec();
            frame.extend_from_slice(&bytes);
            bytes = frame;
        }
        let reservation = match self.transmissions.reserve_slot(bytes.capacity()) {
            Ok(reservation) => reservation,
            Err(error) => return self.fail(error),
        };
        self.enqueue_transmit(path, bytes, kind, rtp, classification, reservation)
    }

    fn enqueue_transmit(
        &mut self,
        path: SelectedPath,
        bytes: Vec<u8>,
        kind: DatagramKind,
        rtp: Option<PreparedRtpIdentity>,
        classification: TransmitKind,
        reservation: SlotReservation,
    ) -> Result<(), TransportError> {
        if classification.rtp_service() != rtp.map(|identity| identity.service)
            || (kind == DatagramKind::Rtp) != rtp.is_some()
            || (kind == DatagramKind::Rtp && path.epoch.is_none())
        {
            return Err(TransportError::Protocol);
        }
        let transmission = PreparedTransmit {
            target: path.target(),
            classification,
            wire_len: bytes.len(),
            bytes,
            kind,
            path_epoch: path.epoch,
            rtp,
        };
        if transmission.bytes.is_empty() {
            let _ = self.fail(TransportError::QueueFull);
            return Err(TransportError::QueueFull);
        }
        self.transmissions.push_reserved(transmission, reservation);
        Ok(())
    }

    fn path_for_tuple(
        &self,
        proto: is::Protocol,
        local: SocketAddr,
        remote: SocketAddr,
    ) -> Option<SelectedPath> {
        if !self.local_candidates_contains(local, proto) {
            return None;
        }
        let envelope = match proto {
            is::Protocol::Udp => NetworkEnvelope::Udp { local, remote },
            is::Protocol::Tcp => NetworkEnvelope::IceTcp { local, remote },
            _ => return None,
        };
        Some(SelectedPath::unselected(envelope))
    }

    fn accepts_path(&self, path: &SelectedPath) -> bool {
        let selected_after_validated_dtls = self.state == TransportState::Connected
            && self
                .selected
                .as_ref()
                .is_some_and(|selected| selected.envelope == path.envelope);
        if !selected_after_validated_dtls
            && !self
                .ice
                .accepts_tuple(path.source(), path.destination(), path.protocol())
        {
            return false;
        }
        true
    }

    fn select_path(&mut self, mut path: SelectedPath) -> Result<(), TransportError> {
        let previous = self
            .selected
            .as_ref()
            .map(|selected| selected.envelope.clone());
        let epoch = self.advance_path_epoch()?;
        path.epoch = Some(epoch);
        self.selected = Some(path);
        self.transmissions.retain(|prepared| {
            prepared.kind != DatagramKind::Rtp || prepared.path_epoch == Some(epoch)
        });
        self.push_event(TransportEvent::SelectedPathChanged {
            previous,
            current: self
                .selected
                .as_ref()
                .map(|selected| selected.envelope.clone()),
            epoch,
        })
    }

    fn clear_selected_path(&mut self) -> Result<(), TransportError> {
        let Some(previous) = self.selected.take() else {
            return Ok(());
        };
        let epoch = self.advance_path_epoch()?;
        self.transmissions
            .retain(|prepared| prepared.kind != DatagramKind::Rtp);
        self.push_event(TransportEvent::SelectedPathChanged {
            previous: Some(previous.envelope),
            current: None,
            epoch,
        })
    }

    fn advance_path_epoch(&mut self) -> Result<PathEpoch, TransportError> {
        let Some(epoch) = self.next_path_epoch.next() else {
            return self.fail(TransportError::Protocol).map(|()| PathEpoch(0));
        };
        self.next_path_epoch = epoch;
        Ok(epoch)
    }

    fn can_queue_path(&self, path: &SelectedPath) -> bool {
        self.ice
            .can_queue_tuple(path.source(), path.destination(), path.protocol())
    }

    fn drop_input(&mut self) {
        self.dropped_inputs = self.dropped_inputs.saturating_add(1);
    }

    fn push_event(&mut self, event: TransportEvent) -> Result<(), TransportError> {
        if self.events.len() >= self.max_events {
            let _ = self.fail(TransportError::QueueFull);
            return Err(TransportError::QueueFull);
        }
        self.events.push_back(event);
        debug_assert!(self.events.len() <= self.max_events);
        Ok(())
    }

    fn clear_dtls_epoch(&mut self) {
        self.next_deadline = None;
        self.transmissions.clear();
        self.events.clear();
        self.pending_dtls.clear();
        self.dtls = None;
        self.srtp = None;
        self.certificate = None;
    }

    fn fail(&mut self, error: TransportError) -> Result<(), TransportError> {
        self.state = TransportState::Failed;
        self.clear_dtls_epoch();
        self.events
            .push_back(TransportEvent::StateChanged(TransportState::Failed));
        Err(error)
    }

    pub fn can_admit_ssrcs(
        &self,
        reserved: usize,
        new: &BTreeSet<u32>,
        retiring: &BTreeSet<u32>,
    ) -> bool {
        self.replay_limits.fits_rtp(reserved)
            && self
                .srtp
                .as_ref()
                .is_none_or(|srtp| srtp.can_admit_ssrcs(reserved, new, retiring))
    }

    pub fn reserve_inbound_ssrcs(&mut self, reserved: usize, identities: &BTreeSet<u32>) {
        self.reserved_inbound_ssrcs = reserved;
        if let Some(srtp) = self.srtp.as_mut() {
            srtp.reserve_ssrcs(reserved, identities);
        }
    }

    pub fn configure_rtp_mappings(
        &mut self,
        inbound: Box<[u8]>,
        outbound: Box<[u8]>,
        identities: impl IntoIterator<Item = (u32, bool)>,
    ) {
        self.inbound_payload_types = inbound;
        self.outbound_payload_types = outbound;
        let allowed = self.allowed_inbound_ssrcs.get_or_insert_with(BTreeSet::new);
        for (ssrc, active) in identities {
            if active && !self.retired_inbound_ssrcs.contains(&ssrc) {
                allowed.insert(ssrc);
            } else {
                allowed.remove(&ssrc);
            }
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[allow(
        clippy::expect_used,
        reason = "test-only accounting asserts that retained collection bytes are addressable"
    )]
    pub fn test_retired_guard_bytes(&self) -> usize {
        self.retired_inbound_ssrcs
            .len()
            .checked_mul(std::mem::size_of::<u32>())
            .expect("retained SSRC payload bytes fit addressable memory")
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn test_unprotect_unretired_rtp(&mut self, packet: &[u8]) -> Result<(), SrtpError> {
        let ssrc = u32::from_be_bytes(
            packet
                .get(8..12)
                .ok_or(SrtpError::InvalidPacket)?
                .try_into()
                .map_err(|_| SrtpError::InvalidPacket)?,
        );
        if self.retired_inbound_ssrcs.contains(&ssrc) {
            return Err(SrtpError::Replay);
        }
        self.srtp
            .as_mut()
            .ok_or(SrtpError::Crypto)?
            .unprotect_rtp(packet, false)
            .map(|_| ())
    }

    pub fn retire_inbound_ssrcs(&mut self, identities: impl IntoIterator<Item = u32>) {
        for ssrc in identities {
            self.retired_inbound_ssrcs.insert(ssrc);
            if let Some(srtp) = self.srtp.as_mut() {
                srtp.retire_ssrc(ssrc);
            }
            if let Some(allowed) = self.allowed_inbound_ssrcs.as_mut() {
                allowed.remove(&ssrc);
            }
        }
    }

    fn allows_inbound_ssrc(&self, ssrc: u32) -> bool {
        !self.retired_inbound_ssrcs.contains(&ssrc)
            && self
                .allowed_inbound_ssrcs
                .as_ref()
                .is_none_or(|allowed| allowed.contains(&ssrc))
    }

    fn accepts_payload_type(&self, payload_type: u8) -> bool {
        self.outbound_payload_types.is_empty()
            || self.outbound_payload_types.contains(&payload_type)
    }
}

fn validate_rfc4571(frame: &[u8]) -> Result<&[u8], TransportError> {
    let length: [u8; 2] = frame
        .get(..2)
        .ok_or(TransportError::InvalidInput)?
        .try_into()
        .map_err(|_| TransportError::InvalidInput)?;
    let declared = usize::from(u16::from_be_bytes(length));
    if declared == 0
        || frame.len()
            != declared
                .checked_add(2)
                .ok_or(TransportError::InvalidInput)?
    {
        return Err(TransportError::InvalidInput);
    }
    frame.get(2..).ok_or(TransportError::InvalidInput)
}

fn error_to_transport(error: dtls::DtlsError) -> TransportError {
    match error {
        dtls::DtlsError::FingerprintMismatch | dtls::DtlsError::Crypto => TransportError::Crypto,
        dtls::DtlsError::BufferTooSmall | dtls::DtlsError::OutputFull => TransportError::QueueFull,
        dtls::DtlsError::InvalidState => TransportError::Protocol,
    }
}

fn secure_output_buffer(
    layout: srtp::ProtectionLayout,
    prefix: Option<[u8; 2]>,
) -> Result<Vec<u8>, TransportError> {
    let prefix_len = prefix.map_or(0, |bytes| bytes.len());
    let required = prefix_len
        .checked_add(layout.initialized_bytes)
        .ok_or(TransportError::QueueFull)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(required)
        .map_err(|_| TransportError::QueueFull)?;
    bytes.resize(required, 0);
    if let Some(prefix) = prefix {
        bytes
            .get_mut(..prefix.len())
            .ok_or(TransportError::Protocol)?
            .copy_from_slice(&prefix);
    }
    Ok(bytes)
}

#[cfg(test)]
#[path = "../../qa/association_transport_transitions.rs"]
mod association_transport_transitions;

#[cfg(test)]
mod tests {
    use super::*;
    #[allow(
        clippy::disallowed_types,
        reason = "NetworkInput is intentionally Bytes-backed"
    )]
    use bytes::Bytes;
    use is::Sha1HmacProvider;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::time::Duration;

    pub(super) fn address(port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
    }

    pub(super) fn certificate() -> DtlsCert {
        let provider = str0m::crypto::from_feature_flags();
        provider
            .dtls_provider
            .generate_certificate()
            .expect("test crypto provider generates certificates")
    }

    fn fingerprint(certificate: &DtlsCert) -> Fingerprint {
        let provider = str0m::crypto::from_feature_flags();
        Fingerprint {
            hash_func: "sha-256".to_owned(),
            bytes: provider
                .sha256_provider
                .sha256(&certificate.certificate)
                .to_vec(),
        }
    }

    pub(super) fn config(
        local: SocketAddr,
        remote: SocketAddr,
        local_certificate: DtlsCert,
        remote_certificate: &DtlsCert,
        active: bool,
    ) -> TransportConfig {
        TransportConfig::new(
            IceCreds {
                ufrag: if active { "left" } else { "right" }.to_owned(),
                pass: if active {
                    "leftpasswordabcdefghijklmnop"
                } else {
                    "rightpasswordabcdefghijklmnop"
                }
                .to_owned(),
            },
            Candidate::host(local, is::Protocol::Udp).expect("local candidate"),
            IceCreds {
                ufrag: if active { "right" } else { "left" }.to_owned(),
                pass: if active {
                    "rightpasswordabcdefghijklmnop"
                } else {
                    "leftpasswordabcdefghijklmnop"
                }
                .to_owned(),
            },
            vec![Candidate::host(remote, is::Protocol::Udp).expect("remote candidate")]
                .into_boxed_slice(),
            local_certificate,
            fingerprint(remote_certificate),
            if active {
                DtlsRole::Active
            } else {
                DtlsRole::Passive
            },
        )
        .with_ice_role(active, if active { 2 } else { 1 })
    }

    #[allow(
        clippy::disallowed_types,
        reason = "NetworkInput is intentionally Bytes-backed"
    )]
    fn connect(left: &mut Transport, right: &mut Transport, now: &mut Instant) {
        for _ in 0..400 {
            let mut progress = false;
            while let Some(transmit) = left.poll_prepared() {
                progress = true;
                let TransmitTarget::Udp { local, remote, .. } = transmit.target else {
                    panic!("UDP fixture only routes UDP transmissions");
                };
                right
                    .receive(
                        *now,
                        *now,
                        NetworkInput::Udp {
                            local: remote,
                            remote: local,
                            ecn: None,
                            payload: Bytes::from(transmit.bytes),
                        },
                    )
                    .expect("right accepts deterministic datagram");
            }
            while let Some(transmit) = right.poll_prepared() {
                progress = true;
                let TransmitTarget::Udp { local, remote, .. } = transmit.target else {
                    panic!("UDP fixture only routes UDP transmissions");
                };
                left.receive(
                    *now,
                    *now,
                    NetworkInput::Udp {
                        local: remote,
                        remote: local,
                        ecn: None,
                        payload: Bytes::from(transmit.bytes),
                    },
                )
                .expect("left accepts deterministic datagram");
            }
            if left.state() == TransportState::Connected
                && right.state() == TransportState::Connected
            {
                return;
            }
            if !progress {
                *now = now
                    .checked_add(Duration::from_millis(50))
                    .expect("deterministic test clock does not overflow");
                if left
                    .next_deadline()
                    .is_some_and(|deadline| deadline <= *now)
                {
                    left.handle_timeout(*now).expect("left timeout is due");
                }
                if right
                    .next_deadline()
                    .is_some_and(|deadline| deadline <= *now)
                {
                    right.handle_timeout(*now).expect("right timeout is due");
                }
            }
        }
        panic!("deterministic peers did not connect");
    }

    #[test]
    fn secure_transport_preserves_caller_indices_arrivals_and_crypto_boundaries() {
        let left_certificate = certificate();
        let right_certificate = certificate();
        let mut now = Instant::now();
        let mut left_config = config(
            address(4000),
            address(4001),
            left_certificate.clone(),
            &right_certificate,
            true,
        );
        left_config.max_output_bytes = 128 * 1024;
        let output_byte_limit = left_config.max_output_bytes;
        let mut left = Transport::new(left_config, now).unwrap();
        let mut right = Transport::new(
            config(
                address(4001),
                address(4000),
                right_certificate,
                &left_certificate,
                false,
            ),
            now,
        )
        .unwrap();
        right.replay_limits = srtp::ReplayLimits {
            rtp_bytes: srtp::RTP_REPLAY_STATE_BYTES.saturating_mul(2),
            rtcp_bytes: srtp::RTCP_REPLAY_STATE_BYTES,
        };
        let capacity = right.replay_limits.rtp_bytes / srtp::RTP_REPLAY_STATE_BYTES;
        connect(&mut left, &mut right, &mut now);
        assert_eq!(left.negotiated_security(), right.negotiated_security());
        assert!(left.negotiated_security().is_some());
        assert_eq!(
            left.selected.as_ref().unwrap().envelope.secure_body_limit(),
            Some(1_232)
        );
        let tag_bytes = left.rtp_wire_bytes(12).unwrap() - 12;
        assert_eq!(left.rtp_wire_bytes(1_232 - tag_bytes), Ok(1_232));
        assert!(matches!(
            left.rtp_wire_bytes(1_233 - tag_bytes),
            Err(SrtpError::OutputTooLarge)
        ));
        assert_eq!(
            NetworkEnvelope::IceTcp {
                local: address(4000),
                remote: address(4001)
            }
            .secure_body_limit(),
            Some(usize::from(u16::MAX))
        );
        assert!(right.can_admit_ssrcs(capacity, &BTreeSet::new(), &BTreeSet::new()));
        let control = [0x80, 201, 0, 1, 0, 0, 0, 7];
        let original = [0x80, 96, 0, 0, 0, 0, 0, 1, 0, 0, 0, 7, 5];
        let mut admitted = 0;
        for _ in 0..=output_byte_limit / size_of::<PreparedTransmit>() {
            match left.send_rtcp(&control) {
                Ok(()) => admitted += 1,
                Err(TransportError::QueueFull) => break,
                Err(error) => panic!("unexpected secure output error: {error:?}"),
            }
        }
        assert!(admitted > 256);
        let pointer = left.transmissions.front().unwrap().bytes.as_ptr();
        let queue_capacity = left.transmissions.capacity();
        let counter = left.srtp.as_ref().unwrap().test_rtcp_packets();
        assert_eq!(left.send_rtcp(&control), Err(TransportError::QueueFull));
        assert_eq!(left.state(), TransportState::Connected);
        assert_eq!(left.srtp.as_ref().unwrap().test_rtcp_packets(), counter);
        assert_eq!(
            left.send_rtp_with_info(
                &original,
                0,
                TransmitKind::Original { ssrc: 7 },
                None,
                &mut |_, _, _| Ok(())
            ),
            Err(TransportError::QueueFull)
        );
        assert_eq!(left.state(), TransportState::Connected);
        assert_eq!(left.transmissions.len(), admitted);
        assert_eq!(left.transmissions.capacity(), queue_capacity);
        assert_eq!(left.transmissions.front().unwrap().bytes.as_ptr(), pointer);
        let funded = left.transmissions.assert_storage();
        let exported = left.poll_prepared().unwrap();
        let exported_capacity = exported.bytes.capacity();
        let exported_pointer = exported.bytes.as_ptr();
        assert_eq!(
            left.transmissions.assert_storage(),
            funded - exported_capacity
        );
        #[allow(
            clippy::disallowed_types,
            reason = "exercise the existing public Bytes handoff, not shared queue state"
        )]
        let caller_owned = Bytes::from(exported.bytes);
        assert_eq!(caller_owned.as_ptr(), exported_pointer);
        let caller_clone = caller_owned.clone();
        while left.poll_prepared().is_some() {}
        left.transmissions.assert_storage();
        let compound_control = control.repeat(60 * 1024 / control.len());
        assert_eq!(
            left.send_rtcp(&compound_control),
            Err(TransportError::Protocol)
        );
        assert!(left.poll_prepared().is_none());
        let udp = std::mem::replace(
            &mut left.selected.as_mut().unwrap().envelope,
            NetworkEnvelope::IceTcp {
                local: address(4000),
                remote: address(4001),
            },
        );
        left.send_rtcp(&compound_control).unwrap();
        assert!(left.transmissions.capacity() < queue_capacity);
        assert!(left.poll_prepared().unwrap().bytes.len() > compound_control.len());
        left.selected.as_mut().unwrap().envelope = udp;
        left.transmissions.assert_storage();
        drop(caller_owned);
        drop(caller_clone);
        for index in [1u64 << 48, 0] {
            assert_eq!(
                left.send_rtp_with_info(
                    &original,
                    index,
                    TransmitKind::Original { ssrc: 7 },
                    None,
                    &mut |_, _, _| Err(TransportError::Admission)
                ),
                Err(TransportError::Admission)
            );
            assert!(left.poll_prepared().is_none());
        }
        let epoch = left.selected.as_ref().unwrap().epoch.unwrap();
        let mut admitted_context = None;
        left.send_rtp_with_info(
            &original,
            0,
            TransmitKind::Original { ssrc: 7 },
            None,
            &mut |rtp, path, bytes| {
                admitted_context = Some((rtp, path, bytes));
                Ok(())
            },
        )
        .unwrap();
        let prepared = left.poll_prepared().unwrap();
        assert_eq!(prepared.rtp.unwrap().index, 0);
        assert_eq!(
            admitted_context,
            Some((prepared.rtp.unwrap(), epoch, prepared.wire_len))
        );
        assert_eq!(prepared.path_epoch, Some(epoch));
        left.send_rtcp(&control).unwrap();
        assert_eq!(
            left.srtp.as_ref().unwrap().test_rtcp_packets(),
            counter.checked_add(2).unwrap()
        );
        left.poll_prepared().unwrap();
        let mut replay = None;
        for index in [65_534_u64, 65_536, 65_535, 65_538, 65_537] {
            let mut packet = vec![0xa0, 96];
            packet.extend_from_slice(&u16::try_from(index & 0xffff).unwrap().to_be_bytes());
            packet.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 7, 9, 8, 7, 0, 0, 3]);
            left.send_rtp_with_info(
                &packet,
                index,
                TransmitKind::Original { ssrc: 7 },
                None,
                &mut |_, _, _| Ok(()),
            )
            .expect("caller-indexed SRTP");
            let prepared = left.poll_prepared().expect("protected packet");
            assert_eq!(prepared.wire_len, prepared.bytes.len());
            assert_eq!(prepared.rtp.unwrap().index, index);
            if replay.is_none() {
                replay = Some(prepared.bytes.clone());
            }
            let TransmitTarget::Udp { local, remote, .. } = prepared.target else {
                panic!("UDP fixture");
            };
            if index == 65_535 {
                right.configure_rtp_mappings(Box::new([96]), Box::new([96]), [(7, false)]);
                right
                    .receive(
                        now,
                        now,
                        NetworkInput::Udp {
                            local: remote,
                            remote: local,
                            ecn: None,
                            payload: prepared.bytes.clone().into(),
                        },
                    )
                    .unwrap();
                assert!(
                    !std::iter::from_fn(|| right.poll_event())
                        .any(|event| matches!(event, TransportEvent::Rtp { .. }))
                );
                right.configure_rtp_mappings(Box::new([96]), Box::new([96]), [(7, true)]);
            }
            right
                .receive(
                    now,
                    now,
                    NetworkInput::Udp {
                        local: remote,
                        remote: local,
                        ecn: None,
                        payload: prepared.bytes.into(),
                    },
                )
                .unwrap();
            let event = std::iter::from_fn(|| right.poll_event())
                .find(|event| matches!(event, TransportEvent::Rtp { .. }))
                .expect("authenticated late/wrapped primary");
            assert!(
                matches!(event, TransportEvent::Rtp { bytes, arrival, .. } if bytes == packet && arrival == now)
            );
            if index == 65_534 {
                let mut bootstrap = None;
                for ssrc in [0u32, 11] {
                    let mut packet = vec![0x80, 96, 0, 1, 0, 0, 0, 1];
                    packet.extend_from_slice(&ssrc.to_be_bytes());
                    packet.push(5);
                    left.send_rtp_with_info(
                        &packet,
                        1,
                        TransmitKind::Original { ssrc },
                        None,
                        &mut |_, _, _| Ok(()),
                    )
                    .unwrap();
                    let packet = left.poll_transmit().unwrap();
                    if ssrc == 0 {
                        bootstrap = Some(packet.bytes.clone());
                    }
                    right
                        .handle_datagram(now, packet.source, packet.destination, packet.bytes)
                        .unwrap();
                    assert_eq!(
                        std::iter::from_fn(|| right.poll_event())
                            .any(|event| matches!(event, TransportEvent::Rtp { .. })),
                        ssrc == 0
                    );
                    assert_eq!(right.state(), TransportState::Connected);
                }
                let new = BTreeSet::from([7, 8]);
                let retiring = BTreeSet::from([0]);
                let empty = BTreeSet::new();
                assert!(!right.can_admit_ssrcs(capacity, &empty, &empty));
                assert!(!right.can_admit_ssrcs(capacity, &new, &empty));
                assert!(right.can_admit_ssrcs(capacity, &new, &retiring));
                right.configure_rtp_mappings(
                    Box::new([96]),
                    Box::new([96]),
                    [(7, true), (8, true)],
                );
                right.configure_rtp_mappings(Box::new([96]), Box::new([96]), [(0, true)]);
                assert_eq!(
                    right.allowed_inbound_ssrcs.as_ref().unwrap(),
                    &BTreeSet::from([0, 7, 8])
                );
                right.retire_inbound_ssrcs([0]);
                right.reserve_inbound_ssrcs(2, &new);
                assert!(right.can_admit_ssrcs(capacity, &empty, &empty));
                right.configure_rtp_mappings(Box::new([96]), Box::new([96]), [(0, true)]);
                assert_eq!(
                    right.allowed_inbound_ssrcs.as_ref().unwrap(),
                    &BTreeSet::from([7, 8])
                );
                assert_eq!(
                    right.test_unprotect_unretired_rtp(&bootstrap.unwrap()),
                    Err(SrtpError::Replay)
                );
            } else {
                assert!(right.can_admit_ssrcs(capacity, &BTreeSet::new(), &BTreeSet::new()));
            }
        }
        right
            .handle_datagram(now, address(4000), address(4001), replay.unwrap())
            .expect("ciphertext replay is dropped");
        assert!(
            !std::iter::from_fn(|| right.poll_event())
                .any(|event| matches!(event, TransportEvent::Rtp { .. }))
        );

        // Authentication preserves the wire header and padding bytes. The
        // RTP consumer, not SRTP, decides whether the payload is usable.
        for (index, flags, tail, expected, extension_profile, padding_len) in [
            (
                65_539_u64,
                0x91,
                &[0xbe, 0xde, 0, 1, 0x10, 42, 0, 0, 5][..],
                Ok(&[5][..]),
                Some(0xbede),
                0,
            ),
            (
                65_540,
                0x91,
                &[0x10, 0x0f, 0, 1, 1, 1, 42, 0, 5][..],
                Ok(&[5][..]),
                Some(0x100f),
                0,
            ),
            (65_541, 0xa1, &[0, 2][..], Ok(&[][..]), None, 2),
            (
                65_542,
                0xa1,
                &[0, 3][..],
                Err(packet::PacketError::InvalidPadding),
                None,
                0,
            ),
        ] {
            let mut plaintext = vec![flags, 96];
            plaintext.extend_from_slice(&u16::try_from(index & 0xffff).unwrap().to_be_bytes());
            plaintext.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 7, 0, 0, 1, 2]);
            plaintext.extend_from_slice(tail);
            let (source, destination, protected) = if expected.is_ok() {
                left.send_rtp_with_info(
                    &plaintext,
                    index,
                    TransmitKind::Original { ssrc: 7 },
                    None,
                    &mut |_, _, _| Ok(()),
                )
                .unwrap();
                let output = left.poll_transmit().unwrap();
                (output.source, output.destination, output.bytes)
            } else {
                // Model a peer that protects invalid RTP without checking padding.
                let bytes = left
                    .srtp
                    .as_mut()
                    .unwrap()
                    .protect_rtp(&plaintext, index, None)
                    .unwrap();
                (address(4000), address(4001), bytes)
            };
            right
                .handle_datagram(now, source, destination, protected)
                .unwrap();
            let bytes = std::iter::from_fn(|| right.poll_event())
                .find_map(|event| match event {
                    TransportEvent::Rtp { bytes, .. } => Some(bytes),
                    _ => None,
                })
                .expect("authenticated RTP plaintext");
            assert_eq!(bytes, plaintext);
            let parsed = packet::RtpPacket::parse(&bytes);
            assert_eq!(
                parsed.as_ref().map(packet::RtpPacket::payload),
                expected.as_ref().copied()
            );
            if let Ok(parsed) = parsed {
                assert_eq!(parsed.first_csrc(), Some(0x0102));
                assert_eq!(parsed.extension_profile(), extension_profile);
                assert_eq!(parsed.padding_len(), padding_len);
            }
        }

        let rtcp = vec![0x80, 201, 0, 1, 0, 0, 0, 7];
        left.send_rtcp(&rtcp).expect("SRTCP");
        let packet = left.poll_transmit().unwrap();
        let arrival = now;
        now += Duration::from_millis(50);
        right
            .receive(
                now,
                arrival,
                NetworkInput::Udp {
                    local: packet.destination,
                    remote: packet.source,
                    ecn: None,
                    payload: packet.bytes.into(),
                },
            )
            .unwrap();
        assert_eq!(right.last_now, Some(now));
        assert!(std::iter::from_fn(|| right.poll_event()).any(|event| matches!(event, TransportEvent::Rtcp { bytes, arrival: at, .. } if bytes == rtcp && at == arrival)));

        for (ssrc, admitted) in [(9u32, false), (7, true)] {
            let mut packet = vec![0x80, 201, 0, 1];
            packet.extend_from_slice(&ssrc.to_be_bytes());
            left.send_rtcp(&packet).unwrap();
            let packet = left.poll_transmit().unwrap();
            right
                .handle_datagram(now, packet.source, packet.destination, packet.bytes)
                .unwrap();
            assert_eq!(right.state(), TransportState::Connected);
            assert_eq!(
                std::iter::from_fn(|| right.poll_event())
                    .any(|event| matches!(event, TransportEvent::Rtcp { .. })),
                admitted
            );
        }

        for (ssrc, extension, expected) in [
            (9_u32, Some(3), Some(99)),
            (10, Some(1), Some(7)),
            (11, None, None),
        ] {
            let mut packet = vec![0x90, 96, 0, 0, 0, 0, 0, 1];
            packet.extend_from_slice(&ssrc.to_be_bytes());
            packet.extend_from_slice(&[0xbe, 0xde, 0, 2, 0x11, 0, 7, 0x31, 0, 99, 0, 0, 5]);
            assert_eq!(
                left.send_rtp_with_info(
                    &packet,
                    0,
                    TransmitKind::Original { ssrc },
                    Some(2),
                    &mut |_, _, _| Ok(())
                ),
                Err(TransportError::InvalidInput)
            );
            assert!(left.poll_prepared().is_none());
            left.send_rtp_with_info(
                &packet,
                0,
                TransmitKind::Original { ssrc },
                extension,
                &mut |_, _, _| Ok(()),
            )
            .unwrap();
            let prepared = left.poll_prepared().unwrap();
            assert_eq!(prepared.rtp.unwrap().twcc_sequence, expected);
        }

        let packet = [0x80, 96, 0, 3, 0, 0, 0, 1, 0, 0, 0, 8, 1];
        left.send_rtp_with_info(
            &packet,
            3,
            TransmitKind::Original { ssrc: 8 },
            None,
            &mut |_, _, _| Ok(()),
        )
        .unwrap();
        let mut encrypted = left.poll_transmit().unwrap();
        *encrypted.bytes.last_mut().unwrap() ^= 1;
        assert_eq!(
            right.handle_datagram(
                now,
                encrypted.source,
                encrypted.destination,
                encrypted.bytes
            ),
            Err(TransportError::Crypto)
        );
        assert_eq!(right.state(), TransportState::Failed);
    }

    #[test]
    #[allow(
        clippy::disallowed_types,
        reason = "NetworkInput is intentionally Bytes-backed"
    )]
    fn pending_dtls_retention_is_byte_bounded_before_path_selection() {
        let now = Instant::now();
        let left_certificate = certificate();
        let right_certificate = certificate();
        let mut right_config = config(
            address(4701),
            address(4700),
            right_certificate,
            &left_certificate,
            false,
        );
        right_config.max_output_bytes = 8 * 1024;
        let mut right = Transport::new(right_config, now).expect("right transport");
        let request = is::stun::StunMessage::binding_request(
            "right:left",
            is::stun::TransId::new(),
            true,
            2,
            1_000,
            false,
        );
        let mut packet = [0; 512];
        let length = request
            .to_bytes(
                Some(b"rightpasswordabcdefghijklmnop"),
                &mut packet,
                |key, payloads| is::DefaultSha1HmacProvider.sha1_hmac(key, payloads),
            )
            .expect("signed non-nominating ICE check");
        right
            .handle_datagram(now, address(4700), address(4701), packet[..length].to_vec())
            .expect("authenticated ICE check");
        assert!(
            right
                .ice
                .can_queue_tuple(address(4700), address(4701), is::Protocol::Udp)
        );
        assert!(right.selected.is_none());
        let dropped = right.dropped_inputs();
        right
            .receive(
                now,
                now,
                NetworkInput::Udp {
                    local: address(4701),
                    remote: address(4700),
                    payload: Bytes::from(vec![22; 8 * 1024 + 1]),
                    ecn: None,
                },
            )
            .expect("oversized preselection packet is scoped rejection");
        assert_eq!(right.pending_dtls.len(), 0);
        assert_eq!(right.dropped_inputs(), dropped + 1);
        assert_eq!(right.state(), TransportState::Checking);
        assert_eq!(right.pending_dtls.retained_bytes(), 0);

        let payload = Bytes::from(vec![22; 8 * 1024 / 3]);
        assert!(payload.len() * 3 <= 8 * 1024);
        for _ in 0..2 {
            right
                .receive(
                    now,
                    now,
                    NetworkInput::Udp {
                        local: address(4701),
                        remote: address(4700),
                        payload: payload.clone(),
                        ecn: None,
                    },
                )
                .expect("fitting preselection input");
        }
        assert_eq!(right.pending_dtls.len(), 2);
        let retained = right.pending_dtls.retained_bytes();
        assert!(retained >= payload.len() * 2 + size_of::<(SelectedPath, Vec<u8>)>() * 2);
        assert!(retained <= 8 * 1024);
        let dropped = right.dropped_inputs();
        right
            .receive(
                now,
                now,
                NetworkInput::Udp {
                    local: address(4701),
                    remote: address(4700),
                    payload: payload.clone(),
                    ecn: None,
                },
            )
            .expect("queue backing exhaustion is scoped rejection");
        assert_eq!(right.pending_dtls.len(), 2);
        assert_eq!(right.pending_dtls.retained_bytes(), retained);
        assert_eq!(right.dropped_inputs(), dropped + 1);
        assert_eq!(right.state(), TransportState::Checking);

        let pending = right.pending_dtls.take();
        assert_eq!(pending.len(), 2);
        assert!(pending.iter().all(|(path, packet)| {
            path.source() == address(4700)
                && path.destination() == address(4701)
                && packet.as_slice() == payload.as_ref()
        }));
        assert_eq!(right.pending_dtls.retained_bytes(), 0);
        drop(pending);
        right
            .receive(
                now,
                now,
                NetworkInput::Udp {
                    local: address(4701),
                    remote: address(4700),
                    payload,
                    ecn: None,
                },
            )
            .expect("released pending allowance is reusable");
        assert_eq!(right.pending_dtls.len(), 1);
        right.close(now).expect("close before path selection");
        assert_eq!(right.pending_dtls.len(), 0);
        assert_eq!(right.pending_dtls.retained_bytes(), 0);
    }

    #[test]
    fn receive_admission_rtp_retirement_fences_reconfigured_mapping() {
        let peer = certificate();
        let local = certificate();
        let mut transport = Transport::new(
            config(address(42000), address(42001), local, &peer, true),
            Instant::now(),
        )
        .expect("configured peer");
        let (retired, retained, unknown) = (7, 8, 9);
        assert!(transport.allows_inbound_ssrc(unknown));
        let mappings = [(retired, true), (retained, true)];
        transport.configure_rtp_mappings(Box::new([]), Box::new([]), mappings);
        assert!(transport.allows_inbound_ssrc(retired));
        assert!(transport.allows_inbound_ssrc(retained));
        assert!(!transport.allows_inbound_ssrc(unknown));

        transport.retire_inbound_ssrcs([retired, retired]);
        transport.configure_rtp_mappings(Box::new([]), Box::new([]), mappings);
        assert!(!transport.allows_inbound_ssrc(retired));
        assert!(transport.allows_inbound_ssrc(retained));
        assert!(!transport.allows_inbound_ssrc(unknown));
    }

    #[test]
    fn ambiguous_rtp_payload_types_are_rejected() {
        let left_certificate = certificate();
        let right_certificate = certificate();
        let valid_config = config(
            address(20000),
            address(20001),
            left_certificate,
            &right_certificate,
            true,
        )
        .with_rtp_payload_types(Box::new([]), vec![63, 96].into_boxed_slice());
        assert!(valid_config.validate().is_ok());

        let invalid_config = config(
            address(20000),
            address(20001),
            certificate(),
            &right_certificate,
            true,
        )
        .with_rtp_payload_types(Box::new([]), vec![64].into_boxed_slice());
        assert_eq!(
            invalid_config.validate(),
            Err(TransportError::Configuration)
        );

        let invalid_config = config(
            address(20000),
            address(20001),
            certificate(),
            &right_certificate,
            true,
        )
        .with_rtp_payload_types(vec![95].into_boxed_slice(), Box::new([]));
        assert_eq!(
            invalid_config.validate(),
            Err(TransportError::Configuration)
        );
        let valid_config = config(
            address(20000),
            address(20001),
            certificate(),
            &right_certificate,
            true,
        )
        .with_rtp_payload_types(vec![96].into_boxed_slice(), vec![96].into_boxed_slice());
        assert!(valid_config.validate().is_ok());
    }

    #[test]
    fn wrong_tuple_and_bad_fingerprint_never_reach_media() {
        let left_certificate = certificate();
        let right_certificate = certificate();
        let mut left = Transport::new(
            config(
                address(4100),
                address(4101),
                left_certificate.clone(),
                &right_certificate,
                true,
            ),
            Instant::now(),
        )
        .expect("left transport");
        let mut right_config = config(
            address(4101),
            address(4100),
            right_certificate,
            &left_certificate,
            false,
        );
        right_config.remote_fingerprint = fingerprint(&certificate());
        let mut right = Transport::new(right_config, Instant::now()).expect("right transport");
        let mut now = Instant::now();
        for _ in 0..100 {
            while let Some(transmit) = left.poll_transmit() {
                let _ = right.handle_datagram(
                    now,
                    transmit.source,
                    transmit.destination,
                    transmit.bytes,
                );
            }
            while let Some(transmit) = right.poll_transmit() {
                left.handle_datagram(now, transmit.source, transmit.destination, transmit.bytes)
                    .expect("left remains safe");
            }
            if left.next_deadline().is_some_and(|deadline| deadline <= now) {
                let _ = left.handle_timeout(now);
            }
            if right
                .next_deadline()
                .is_some_and(|deadline| deadline <= now)
            {
                let _ = right.handle_timeout(now);
            }
            now = now
                .checked_add(Duration::from_millis(50))
                .expect("deterministic test clock does not overflow");
        }
        assert_ne!(right.state(), TransportState::Connected);
        let packet = vec![0x80, 96, 0, 1, 0, 0, 0, 1, 0, 0, 0, 7, 1];
        let _ = right.handle_datagram(now, address(4999), address(4101), packet);
        assert!(
            !std::iter::from_fn(|| right.poll_event())
                .any(|event| matches!(event, TransportEvent::Rtp { .. }))
        );
    }

    #[test]
    fn close_drains_dtls_alert_without_a_timer() {
        let left_certificate = certificate();
        let right_certificate = certificate();
        let mut left = Transport::new(
            config(
                address(5000),
                address(5001),
                left_certificate.clone(),
                &right_certificate,
                true,
            ),
            Instant::now(),
        )
        .expect("left transport");
        let mut right = Transport::new(
            config(
                address(5001),
                address(5000),
                right_certificate,
                &left_certificate,
                false,
            ),
            Instant::now(),
        )
        .expect("right transport");
        let mut now = Instant::now();
        connect(&mut left, &mut right, &mut now);
        for transport in [&mut left, &mut right] {
            assert!(transport.can_send_user_data());
            assert!(transport.authenticated_rtp_epoch().is_some());
            assert_eq!(
                std::iter::from_fn(|| transport.poll_event())
                    .filter(|event| matches!(
                        event,
                        TransportEvent::StateChanged(TransportState::Connected)
                    ))
                    .count(),
                1
            );
        }

        left.close(now).expect("close emits DTLS alert");
        assert_eq!(left.state(), TransportState::Closed);
        assert_eq!(left.next_deadline(), None);
        let packets: Vec<_> = std::iter::from_fn(|| left.poll_transmit()).collect();
        assert!(
            !packets.is_empty(),
            "close emits a record without another timer"
        );
        for packet in packets {
            assert_eq!(packet.kind, DatagramKind::Dtls);
            right
                .handle_datagram(now, packet.source, packet.destination, packet.bytes)
                .expect("peer consumes real shutdown output");
        }
        assert_eq!(right.state(), TransportState::Closed);
        assert!(right.dtls.is_none() && right.srtp.is_none());
        assert_eq!(right.next_deadline(), None);
        assert_eq!(right.authenticated_rtp_epoch(), None);
        assert!(matches!(right.poll_event(), Some(TransportEvent::Closed)));
        assert!(!right.has_pending_output());
    }
}
