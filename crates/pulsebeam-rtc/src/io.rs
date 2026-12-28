#![allow(
    clippy::disallowed_types,
    reason = "owned network and RTP values use immutable Bytes and negotiated URI strings"
)]

use crate::{
    DataChannelConfig, DataChannelId, MediaKind, MediaPayloadBitrate, RtpPacket, RtpWrite,
    SenderReport,
};
use std::{sync::Arc, time::Instant};
use thiserror::Error;

pub use pulsebeam_transport::dtls_srtp::{
    AuthenticatedPath, EcnCodepoint, NetworkInput, NetworkProtocol, Transmit, TransmitKind,
    TransmitTarget,
};

/// Authenticated SR/RR reception progress for a negotiated primary sender.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReceiverReport {
    pub mid: Arc<str>,
    pub ssrc: u32,
    pub arrival: Instant,
    /// RFC 3550 extended highest sequence, modulo 2^32. Not a local send counter.
    pub extended_highest_sequence: u32,
}

#[derive(Debug, Error)]
#[error("{reason}")]
pub struct RejectedRtp<P = RtpWrite> {
    pub reason: WriteError,
    pub packet: P,
}

#[derive(Debug, Error)]
#[error("{reason}")]
pub struct RejectedData {
    pub reason: WriteError,
    pub message: bytes::Bytes,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum Output {
    Transmit(Transmit),
    /// A protected media datagram whose send must be resolved by the caller.
    Handoff {
        id: u64,
        scope: Option<crate::MediaScope>,
        transmit: Transmit,
    },
    Event(Event),
    Idle {
        next_wakeup: Option<Instant>,
    },
    Closed(CloseReason),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CloseReason {
    Graceful,
    Aborted,
    TransportFailure,
    Timeout,
}

/// The transport terminates FIR sequence numbers. A new upstream command
/// must use the reporter and sequencing of its own association.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PictureRequest {
    Pli,
    Fir,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum Event {
    Connected,
    AuthenticatedPath(AuthenticatedPath),
    ReceiverReport(ReceiverReport),
    Rtp {
        mid: Arc<str>,
        rid: Option<Arc<str>>,
        packet: RtpPacket,
    },
    SenderReport(SenderReport),
    EncodingDiscovered(EncodingInfo),
    EncodingRetired {
        ssrc: u32,
        reason: EncodingRetireReason,
    },
    KeyframeRequested {
        ssrc: u32,
        kind: PictureRequest,
    },
    /// Snapshot the committed primary when accepting the request, not the
    /// sender's potentially newer scope when the adapter drains events.
    ScopedKeyframeRequested {
        scope: crate::MediaScope,
        last_primary: u64,
        kind: PictureRequest,
    },
    /// A local path or writer refused a primary. The adapter decides whether
    /// later units in this output depend on the abandoned one.
    ScopedPrimaryLost {
        scope: crate::MediaScope,
        /// Extended primary index only for a submitted continuation refused
        /// by the current writer, not an expired or withdrawn offer.
        refused_continuation: Option<u64>,
    },
    /// A scoped original is still eligible for RTX but its payload was evicted.
    RepairMiss(crate::RepairMiss),
    BandwidthEstimate(MediaPayloadBitrate),
    DataChannel(DataChannelEvent),
    Warning(ConnectionWarning),
}

/// A primary payload type and RTP clock at encoding discovery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RtpPayloadInfo {
    pub payload_type: u8,
    pub clock_rate: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncodingInfo {
    pub mid: Arc<str>,
    pub ssrc: u32,
    pub kind: MediaKind,
    pub rid: Option<Arc<str>>,
    pub payloads: Box<[RtpPayloadInfo]>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum EncodingRetireReason {
    RemoteBye,
    Retired,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DataChannelEvent {
    Opened {
        installation: crate::DataChannelInstallation,
        config: DataChannelConfig,
    },
    Message {
        /// Exact owner of this authenticated message, even if retained across a reset.
        installation: crate::DataChannelInstallation,
        message: bytes::Bytes,
    },
    /// A managed request failed before physical admission. This exact-token fact
    /// is independent of an older lifetime still resetting on the same SID.
    InstallationFailed {
        installation: crate::DataChannelInstallation,
    },
    /// Local delivery is fenced. This alone does not permit stream-ID reuse.
    Closed {
        installation: crate::DataChannelInstallation,
    },
    /// Both reset directions completed and the native receive queue was drained.
    /// The token, when present, names the retired installation even if its SID
    /// already belongs to a successor. Unknown-stream resets carry no token.
    ResetComplete {
        channel: DataChannelId,
        installation: Option<crate::DataChannelInstallation>,
    },
    /// Reset failed. The stream remains unavailable until association teardown.
    ResetFailed {
        channel: DataChannelId,
        installation: Option<crate::DataChannelInstallation>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ConnectionWarning {
    ClockRegression,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum AcceptError {
    #[error("invalid SDP offer")]
    InvalidOffer,
    #[error("unsupported session profile")]
    UnsupportedSessionProfile,
    #[error("session does not negotiate packet feedback")]
    MissingPacketFeedback,
    #[error("no offered codec matches the application selection")]
    NoMatchingCodec,
    #[error("session capabilities conflict")]
    CapabilityConflict,
    #[error("session exceeds a configured limit")]
    SessionLimitExceeded,
    #[error("invalid connection configuration")]
    InvalidConfiguration,
    #[error("connection cryptography initialization failed")]
    CryptographicFailure,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum ReceiveError {
    #[error("packet arrival is later than execution")]
    InvalidObservation,
    #[error("connection is closed")]
    Closed,
    #[error("invalid network envelope")]
    InvalidNetworkEnvelope,
    #[error("network input exceeds a configured limit")]
    InputLimitExceeded,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum WriteError {
    #[error("connection is closed")]
    Closed,
    #[error("unknown negotiated RTP stream")]
    UnknownStream,
    #[error("unknown RTP encoding")]
    UnknownEncoding,
    #[error("invalid RTP write or extension value")]
    InvalidRtp,
    #[error("protected primary or negotiated RTX exceeds the RTP leg size limit")]
    RtpTooLarge,
    #[error("RTP index exceeds the SRTP key lifetime")]
    IndexExhausted,
    #[error("operation is invalid in the current state")]
    InvalidState,
    #[error("data channel message is too large")]
    MessageTooLarge,
    #[error("connection has reached a configured buffer limit")]
    WouldBlock,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum ConnectionState {
    #[default]
    Open,
    Closing,
    Closed,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StatsSnapshot {
    pub connection: ConnectionStats,
    pub senders: Vec<SenderStats>,
    pub encodings: Vec<EncodingStats>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConnectionStats {
    pub state: ConnectionState,
    pub feedback: Option<crate::PacketFeedbackKind>,
    pub close_reason: Option<CloseReason>,
    pub clock_regressions: u64,
    pub rtp_bytes_in_flight: u64,
    pub bandwidth_estimate: MediaPayloadBitrate,
    pub pacing_bitrate: u64,
    pub queued_media_bytes: usize,
    pub buffered_data_bytes: usize,
    pub transmitted_rtp_bytes: u64,
    pub transmitted_rtcp_bytes: u64,
    pub transmitted_sctp_bytes: u64,
    /// Local SCTP messages that expired before all chunks were sent.
    pub incomplete_sctp_messages: u64,
    /// Fully sent messages abandoned without conclusive delivery evidence.
    /// Do not count these as known receiver loss.
    pub unconfirmed_sctp_messages: u64,
    pub transmitted_protocol_bytes: u64,
    pub transmitted_padding_bytes: u64,
    pub dropped_network_inputs: u64,
    pub unknown_feedback: u64,
    pub duplicate_feedback: u64,
    pub stale_feedback: u64,
    pub wrong_path_feedback: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SenderStats {
    pub mid: Arc<str>,
    pub ssrc: u32,
    pub queued_packets: usize,
    pub queued_payload_bytes: usize,
    pub transmitted_packets: u64,
    pub transmitted_payload_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncodingStats {
    pub mid: Arc<str>,
    pub ssrc: Option<u32>,
    pub kind: MediaKind,
    pub received_packets: u64,
    pub retired: bool,
}
