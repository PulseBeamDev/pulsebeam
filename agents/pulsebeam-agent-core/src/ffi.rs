use alloc::string::String;
use core::time::Duration;

use crate::{self as model, Failure, FailureClass};
pub use crate::{LogLevel, MediaKind, TrackSelector, VideoObservation};

mod catalog;
mod pipe;
mod publication;
mod subscription;
pub use catalog::*;
pub use pipe::*;
pub use publication::*;
pub use subscription::*;

uniffi::setup_scaffolding!();

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct RetryPolicy {
    pub initial_delay_ms: u64,
    pub maximum_delay_ms: u64,
    pub maximum_attempts: u8,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            initial_delay_ms: 500,
            maximum_delay_ms: 5_000,
            maximum_attempts: 10,
        }
    }
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct AgentConfig {
    pub endpoint: String,
    pub token: String,
    pub retry: RetryPolicy,
    pub log_level: LogLevel,
}

impl core::fmt::Debug for AgentConfig {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("AgentConfig")
            .field("endpoint", &self.endpoint)
            .field("token", &"[REDACTED]")
            .field("retry", &self.retry)
            .field("log_level", &self.log_level)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct PublicationConfig {
    pub enabled: bool,
}

impl Default for PublicationConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct PacketPublishOptions {
    #[uniffi(default = None)]
    pub clock_rate: Option<u32>,
    #[uniffi(default = false)]
    pub low_delay: bool,
    #[uniffi(default = false)]
    pub require_descriptor: bool,
    #[uniffi(default = false)]
    pub require_capture_time: bool,
    #[uniffi(default = false)]
    pub refreshable: bool,
}

impl PacketPublishOptions {
    pub fn publication(self, label: String) -> Result<crate::PacketIntent, ErrorInfo> {
        use pulsebeam_proto::native_lite::{OpaqueForwarding, OpaqueRequirements, OpaqueService};
        let clock = self.clock_rate.unwrap_or(90_000).try_into().map_err(|_| {
            ErrorInfo::new(ErrorCode::InvalidArgument, "Unsupported packet clock rate")
        })?;
        Ok(crate::PacketIntent::Publish(crate::OpaquePublication {
            label,
            clock,
            requirements: OpaqueRequirements {
                portable_bytes: None,
                service: if self.low_delay {
                    OpaqueService::LowDelay
                } else {
                    OpaqueService::Normal
                },
                forwarding: if self.require_descriptor {
                    OpaqueForwarding::Described
                } else {
                    OpaqueForwarding::Whole
                },
                capture_time: self.require_capture_time,
                refreshable: self.refreshable,
            },
        }))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct RejectedPacket {
    pub packet: crate::PacketPayload,
    pub reason: ErrorCode,
}

impl RejectedPacket {
    pub fn from_submission(result: crate::ResourceResult) -> Result<Option<Self>, ErrorInfo> {
        match result {
            crate::ResourceResult::Updated => Ok(None),
            crate::ResourceResult::PacketRejected { packet, reason } => {
                Ok(Some(Self { packet, reason }))
            }
            _ => Err(ErrorInfo::new(
                ErrorCode::Internal,
                "Unexpected packet submission result",
            )),
        }
    }
}

/// Message continuity policy for a topic.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, uniffi::Enum)]
pub enum DataDelivery {
    #[default]
    Reliable,
    Unreliable,
    Latest,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct DataPublishOptions {
    /// Omission selects Reliable.
    #[uniffi(default = None)]
    pub delivery: Option<DataDelivery>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum ErrorCode {
    InvalidArgument,
    Conflict,
    NotReady,
    PermissionDenied,
    CapacityExceeded,
    Replaced,
    ContinuityLost,
    Unsupported,
    Closed,
    ConnectionFailed,
    Internal,
    InitializationFailed,
    Cancelled,
    Superseded,
    TimedOut,
    DeviceNotFound,
    DeviceBusy,
    DeviceLost,
    ConstraintUnsatisfied,
    CaptureFailed,
    PlaybackBlocked,
    PlaybackFailed,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct ErrorInfo {
    pub code: ErrorCode,
    pub message: String,
}

impl ErrorInfo {
    /// Construct from trusted contextual text. Untrusted failure details must use `From<&Failure>`.
    pub fn new(code: ErrorCode, message: &str) -> Self {
        let mut bounded = String::new();
        for character in message.chars() {
            if bounded.len().saturating_add(character.len_utf8()) > 256 {
                break;
            }
            bounded.push(character);
        }
        Self {
            code,
            message: bounded,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum AgentStatus {
    Idle,
    Joining,
    Joined,
    Recovering,
    Failed,
    Closed,
}

/// Name-free correlation data for the current confirmed connection.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SupportReport {
    pub connection_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct AgentState {
    pub observation_revision: u64,
    pub desired_join_revision: u64,
    pub evaluated_join_revision: u64,
    pub desired_credential_revision: u64,
    pub evaluated_credential_revision: u64,
    pub room: Option<String>,
    pub participant_id: Option<String>,
    pub desired_room: Option<String>,
    pub connection_id: Option<String>,
    pub status: AgentStatus,
    pub error: Option<ErrorInfo>,
}

impl From<&model::Snapshot> for AgentState {
    fn from(value: &model::Snapshot) -> Self {
        let status = match value.connection {
            model::ConnectionState::Disconnected => AgentStatus::Idle,
            model::ConnectionState::Connected => AgentStatus::Joined,
            model::ConnectionState::TerminalFailure => AgentStatus::Failed,
            model::ConnectionState::Reconnecting | model::ConnectionState::RetryWaiting { .. } => {
                AgentStatus::Recovering
            }
            _ => AgentStatus::Joining,
        };
        let credential = value
            .credential_outcome
            .as_ref()
            .filter(|outcome| outcome.join_revision == value.join_revision);
        let error = value
            .terminal_failure
            .as_ref()
            .or_else(|| {
                value
                    .connection_recovery
                    .as_ref()
                    .filter(|recovery| recovery.join_revision == value.join_revision)
                    .map(|recovery| &recovery.failure)
            })
            .map(ErrorInfo::from)
            .or_else(|| {
                credential
                    .filter(|outcome| outcome.revision == value.credential_revision)
                    .and_then(|outcome| outcome.error.as_ref())
                    .map(|failure| match failure.class {
                        model::FailureClass::Transient => ErrorInfo::new(
                            ErrorCode::ConnectionFailed,
                            "Authorization renewal is not yet confirmed",
                        ),
                        model::FailureClass::RetryExhausted => ErrorInfo::new(
                            ErrorCode::ConnectionFailed,
                            "Authorization renewal did not complete within the retry limit",
                        ),
                        _ => ErrorInfo::from(failure),
                    })
            });
        Self {
            observation_revision: 0,
            desired_join_revision: value.join_revision,
            evaluated_join_revision: value.evaluated_join_revision,
            desired_credential_revision: value.credential_revision,
            evaluated_credential_revision: credential.map_or(0, |outcome| outcome.revision),
            room: value.room_id.clone(),
            participant_id: value.participant_id.clone(),
            desired_room: value.desired_room.clone(),
            connection_id: value.connection_id.as_ref().map(|id| id.as_str().into()),
            status,
            error,
        }
    }
}

impl From<&crate::DataSendFailure> for ErrorInfo {
    fn from(failure: &crate::DataSendFailure) -> Self {
        use crate::DataSendFailure;
        let (code, message) = match failure {
            DataSendFailure::Disconnected => (ErrorCode::NotReady, "Data send is disconnected"),
            DataSendFailure::TimedOut => (ErrorCode::NotReady, "Data send admission timed out"),
            DataSendFailure::TransportReplaced => {
                (ErrorCode::NotReady, "Data send target was replaced")
            }
            DataSendFailure::Superseded => (ErrorCode::NotReady, "Data send was superseded"),
            DataSendFailure::TerminalFailure { error } => return error.clone(),
            DataSendFailure::ChannelFailed => {
                (ErrorCode::ConnectionFailed, "Data send channel failed")
            }
            DataSendFailure::HostRejected => (
                ErrorCode::ConnectionFailed,
                "Data send was rejected by the host",
            ),
            DataSendFailure::QueueFull => (ErrorCode::CapacityExceeded, "Data send queue is full"),
            DataSendFailure::SequenceExhausted => (
                ErrorCode::CapacityExceeded,
                "Data send sequence space is exhausted",
            ),
        };
        Self::new(code, message)
    }
}

impl From<&model::AgentError> for ErrorInfo {
    fn from(error: &model::AgentError) -> Self {
        let (code, message) = match error {
            model::AgentError::OperationFailed(info) => return info.clone(),
            model::AgentError::Replaced => (ErrorCode::Replaced, "Agent was replaced"),
            model::AgentError::CredentialRevisionExhausted => {
                (ErrorCode::CapacityExceeded, "Revision space exhausted")
            }
            model::AgentError::RenewalBusy => {
                (ErrorCode::Conflict, "Credential evaluation is in progress")
            }
            model::AgentError::RenewalNotReady => (ErrorCode::NotReady, "Connection is not ready"),
            model::AgentError::RequestIdentityUnavailable => (
                ErrorCode::Internal,
                "Could not initialize request identities",
            ),
            model::AgentError::StaleDesiredRevision { .. }
            | model::AgentError::ConflictingDesiredRevision(_) => {
                (ErrorCode::Conflict, "Intent revision conflicts")
            }
            model::AgentError::InvalidResource(
                model::TrackResourceError::AlreadyOwned | model::TrackResourceError::OwnerInUse,
            ) => (ErrorCode::Conflict, "Resource ownership conflicts"),
            model::AgentError::InvalidResource(model::TrackResourceError::Released) => {
                (ErrorCode::Closed, "Resource is closed")
            }
            model::AgentError::InvalidResource(model::TrackResourceError::ReceiveFailed(info)) => {
                return info.clone();
            }
            model::AgentError::InvalidResource(model::TrackResourceError::NotConnected) => {
                (ErrorCode::NotReady, "Connection is not ready")
            }
            model::AgentError::InvalidResource(
                model::TrackResourceError::PublicationConfigurationSpaceExhausted
                | model::TrackResourceError::InputOperationSpaceExhausted
                | model::TrackResourceError::OwnerSpaceExhausted
                | model::TrackResourceError::PublicationCapacityExceeded
                | model::TrackResourceError::SelectorObservationCapacityExceeded
                | model::TrackResourceError::SlotSpaceExhausted { .. },
            ) => (ErrorCode::CapacityExceeded, "Resource capacity exceeded"),
            model::AgentError::InvalidTopic(
                model::TopicError::SendQueueFull(_) | model::TopicError::SequenceExhausted(_),
            ) => (ErrorCode::CapacityExceeded, "Data send capacity exceeded"),
            model::AgentError::InvalidTopic(model::TopicError::PublisherUnavailable(_)) => {
                (ErrorCode::NotReady, "Data publisher is not ready")
            }
            model::AgentError::InvalidConfiguration(_)
            | model::AgentError::InvalidAuthorizationToken
            | model::AgentError::InvalidOffer(_)
            | model::AgentError::InvalidSignaling(_)
            | model::AgentError::InvalidTopic(_)
            | model::AgentError::InvalidResource(_) => {
                (ErrorCode::InvalidArgument, "Invalid operation argument")
            }
        };
        Self::new(code, message)
    }
}

impl From<&Failure> for ErrorInfo {
    fn from(failure: &Failure) -> Self {
        failure.class.error_info()
    }
}

impl FailureClass {
    fn error_info(self) -> ErrorInfo {
        let (code, message) = match self {
            Self::InvalidConfiguration => (ErrorCode::InvalidArgument, "Invalid configuration"),
            Self::Authorization => (ErrorCode::PermissionDenied, "Authorization failed"),
            Self::ParticipantSuperseded => (ErrorCode::Replaced, "Agent was replaced"),
            Self::Protocol => (ErrorCode::Internal, "Protocol operation failed"),
            Self::Transient => (ErrorCode::ConnectionFailed, "Connection interrupted"),
            Self::ResourceExpired => (
                ErrorCode::ConnectionFailed,
                "Resource is no longer available",
            ),
            Self::RetryExhausted => (
                ErrorCode::ConnectionFailed,
                "Could not establish a connection within the retry limit",
            ),
            Self::Unsupported => (
                ErrorCode::Unsupported,
                "This environment does not support the required WebRTC features",
            ),
            Self::Initialization => (
                ErrorCode::InitializationFailed,
                "Could not initialize the WebRTC connection",
            ),
        };
        ErrorInfo::new(code, message)
    }
}

impl AgentConfig {
    pub fn into_core(self) -> Result<model::AgentConfig, model::ValidationError> {
        let mut config = model::AgentConfig {
            endpoint: self.endpoint,
            token: self.token,
            retry: self.retry.into(),
            log_level: self.log_level,
        };
        config.validate()?;
        Ok(config)
    }
}

impl From<RetryPolicy> for model::RetryPolicy {
    fn from(value: RetryPolicy) -> Self {
        Self {
            initial_delay: Duration::from_millis(value.initial_delay_ms),
            maximum_delay: Duration::from_millis(value.maximum_delay_ms),
            maximum_attempts: value.maximum_attempts,
        }
    }
}

impl From<model::RetryPolicy> for RetryPolicy {
    fn from(value: model::RetryPolicy) -> Self {
        Self {
            initial_delay_ms: duration_ms(value.initial_delay),
            maximum_delay_ms: duration_ms(value.maximum_delay),
            maximum_attempts: value.maximum_attempts,
        }
    }
}

impl From<model::AgentConfig> for AgentConfig {
    fn from(value: model::AgentConfig) -> Self {
        Self {
            endpoint: value.endpoint,
            token: value.token,
            retry: value.retry.into(),
            log_level: value.log_level,
        }
    }
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use alloc::{string::ToString, vec};
    use core::fmt::Debug;

    use super::*;
    use crate::{CredentialStatus, PublicationIntent};

    fn config() -> AgentConfig {
        AgentConfig {
            endpoint: "https://sfu.example.com/".to_string(),
            token: "private".to_string(),
            retry: RetryPolicy::default(),
            log_level: LogLevel::default(),
        }
    }

    #[test]
    fn config_round_trip_preserves_the_portable_contract() {
        let original = config();
        let debug = alloc::format!("{original:?}");
        assert!(!debug.contains("private"));
        assert!(debug.contains("[REDACTED]"));
        let core = original.clone().into_core().expect("valid boundary config");
        assert_eq!(core.endpoint, "https://sfu.example.com");
        let mut normalized = original;
        normalized.endpoint.pop();
        assert_eq!(AgentConfig::from(core), normalized);
    }

    #[test]
    fn invalid_boundary_values_are_rejected_before_the_runtime() {
        let mut invalid = config();
        invalid.endpoint = "relative".to_string();
        let error = invalid
            .into_core()
            .expect_err("relative endpoint must fail");
        assert_eq!(error, model::ValidationError::Endpoint);
    }

    #[test]
    fn agent_state_owns_identity_and_filters_stale_credentials_and_catalog_details() {
        let mut snapshot = model::Snapshot {
            participant_id: Some("local-user".to_string()),
            room_id: Some("room".to_string()),
            desired_room: Some("会议/next".to_string()),
            join_revision: u64::MAX - 3,
            credential_revision: u64::MAX - 2,
            accepted_credential_revision: Some(u64::MAX - 4),
            credential_outcome: Some(model::CredentialOutcome {
                revision: u64::MAX - 3,
                join_revision: u64::MAX - 3,
                status: model::CredentialStatus::Uncertain,
                error: Some(model::Failure {
                    class: model::FailureClass::Transient,
                    message: "uncertain".into(),
                }),
            }),
            ..model::Snapshot::default()
        };
        for suffix in ["z", "a"] {
            let canonical = format!("canonical-{suffix}");
            snapshot
                .participants
                .insert(canonical.clone(), model::Participant { id: canonical });
        }
        for (id, owner) in [("video", "canonical-a"), ("orphan", "absent-canonical")] {
            snapshot.publications.insert(
                id.to_string(),
                model::Publication {
                    id: id.to_string(),
                    participant_id: owner.to_string(),
                    kind: model::MediaKind::Video,
                    track_id: "camera".to_string(),
                },
            );
        }
        let projected = AgentState::from(&snapshot);
        assert_eq!(projected.participant_id.as_deref(), Some("local-user"));
        assert_eq!(projected.room.as_deref(), Some("room"));
        snapshot.desired_room = Some("later".into());
        assert_eq!(projected.desired_room.as_deref(), Some("会议/next"));
        assert_eq!(projected.desired_join_revision, u64::MAX - 3);
        assert_eq!(projected.desired_credential_revision, u64::MAX - 2);
        assert_eq!(projected.evaluated_credential_revision, u64::MAX - 3);
        assert!(projected.error.is_none());
        assert_ffi_round_trip(projected);
        snapshot.credential_revision -= 1;
        let current = AgentState::from(&snapshot);
        assert_eq!(current.error.unwrap().code, ErrorCode::ConnectionFailed);
        snapshot.join_revision += 1;
        let before_reconnect = AgentState::from(&snapshot);
        assert!(before_reconnect.error.is_none());
        assert_eq!(before_reconnect.evaluated_credential_revision, 0);
        let mut participant = snapshot.participants.remove("canonical-a").unwrap();
        participant.id = "replacement-canonical-a".to_string();
        snapshot
            .participants
            .insert(participant.id.clone(), participant);
        let mut publication = snapshot.publications.remove("video").unwrap();
        publication.id = "replacement-video".to_string();
        publication.participant_id = "replacement-canonical-a".to_string();
        snapshot
            .publications
            .insert(publication.id.clone(), publication.clone());
        snapshot.catalog_revision += 1;
        snapshot.accepted_intent_revision += 1;
        snapshot.video_mapping.insert(0, publication);
        assert_eq!(AgentState::from(&snapshot), before_reconnect);
        snapshot.participants.clear();
        snapshot.publications.clear();
        snapshot.remote_tracks.clear();
        snapshot.video_mapping.clear();
        assert_eq!(AgentState::from(&snapshot), before_reconnect);
    }

    #[test]
    fn every_portable_record_survives_uniffi_serialization() {
        let failure = Failure {
            class: FailureClass::Protocol,
            message: "invalid response".to_string(),
        };
        assert_ffi_round_trip(RetryPolicy::default());
        assert_ffi_round_trip(config());
        assert_ffi_round_trip(PublicationIntent {
            slot: "v0".to_string(),
            kind: MediaKind::Video,
            track_id: "camera".to_string(),
            active: true,
        });
        let observation = VideoObservation {
            visible: true,
            height: 720,
            min_height: 180,
            min_fps: 15,
            priority: 2,
        };
        assert_ffi_round_trip(observation);
        let selector = TrackSelector {
            room: "room".into(),
            participant_id: "web-sender".to_string(),
            track_id: "camera".to_string(),
        };
        assert_ffi_round_trip(selector);
        assert_ffi_round_trip(failure);
        for status in [
            CredentialStatus::Accepted,
            CredentialStatus::Rejected,
            CredentialStatus::Uncertain,
        ] {
            assert_ffi_round_trip(status);
        }
    }

    #[test]
    fn every_portable_enum_variant_survives_uniffi_serialization() {
        for value in [
            LogLevel::Off,
            LogLevel::Error,
            LogLevel::Warn,
            LogLevel::Info,
            LogLevel::Debug,
            LogLevel::Trace,
        ] {
            assert_ffi_round_trip(value);
        }
        for value in [
            DataDelivery::Latest,
            DataDelivery::Unreliable,
            DataDelivery::Reliable,
        ] {
            assert_ffi_round_trip(value);
        }
        for value in [MediaKind::Video, MediaKind::Audio] {
            assert_ffi_round_trip(value);
        }
        for value in [
            FailureClass::InvalidConfiguration,
            FailureClass::Authorization,
            FailureClass::ParticipantSuperseded,
            FailureClass::Protocol,
            FailureClass::Transient,
            FailureClass::ResourceExpired,
            FailureClass::RetryExhausted,
            FailureClass::Unsupported,
            FailureClass::Initialization,
        ] {
            assert_ffi_round_trip(value);
        }
        for code in [
            ErrorCode::InvalidArgument,
            ErrorCode::Conflict,
            ErrorCode::NotReady,
            ErrorCode::PermissionDenied,
            ErrorCode::CapacityExceeded,
            ErrorCode::Replaced,
            ErrorCode::ContinuityLost,
            ErrorCode::Unsupported,
            ErrorCode::Closed,
            ErrorCode::ConnectionFailed,
            ErrorCode::Internal,
        ] {
            assert_ffi_round_trip(code);
            assert_ffi_round_trip(ErrorInfo::new(code, "Context"));
        }
        for status in [
            AgentStatus::Idle,
            AgentStatus::Joining,
            AgentStatus::Joined,
            AgentStatus::Recovering,
            AgentStatus::Failed,
            AgentStatus::Closed,
        ] {
            assert_ffi_round_trip(status);
        }
        for (resource, code) in [
            (model::TrackResourceError::AlreadyOwned, ErrorCode::Conflict),
            (model::TrackResourceError::OwnerInUse, ErrorCode::Conflict),
            (model::TrackResourceError::Released, ErrorCode::Closed),
            (model::TrackResourceError::NotConnected, ErrorCode::NotReady),
            (
                model::TrackResourceError::InputOperationSpaceExhausted,
                ErrorCode::CapacityExceeded,
            ),
            (
                model::TrackResourceError::OwnerSpaceExhausted,
                ErrorCode::CapacityExceeded,
            ),
            (
                model::TrackResourceError::PublicationCapacityExceeded,
                ErrorCode::CapacityExceeded,
            ),
            (
                model::TrackResourceError::SlotSpaceExhausted {
                    kind: model::MediaKind::Video,
                },
                ErrorCode::CapacityExceeded,
            ),
            (
                model::TrackResourceError::PublicationConfigurationSpaceExhausted,
                ErrorCode::CapacityExceeded,
            ),
        ] {
            let info = ErrorInfo::from(&model::AgentError::InvalidResource(resource));
            assert_eq!(info.code, code);
            assert_ffi_round_trip(info);
        }
        for (failure, code) in [
            (crate::DataSendFailure::Disconnected, ErrorCode::NotReady),
            (crate::DataSendFailure::TimedOut, ErrorCode::NotReady),
            (
                crate::DataSendFailure::TransportReplaced,
                ErrorCode::NotReady,
            ),
            (crate::DataSendFailure::Superseded, ErrorCode::NotReady),
            (
                crate::DataSendFailure::TerminalFailure {
                    error: ErrorInfo::new(ErrorCode::ConnectionFailed, "Connection interrupted"),
                },
                ErrorCode::ConnectionFailed,
            ),
            (
                crate::DataSendFailure::TerminalFailure {
                    error: ErrorInfo::new(ErrorCode::PermissionDenied, "Authorization failed"),
                },
                ErrorCode::PermissionDenied,
            ),
            (
                crate::DataSendFailure::TerminalFailure {
                    error: ErrorInfo::new(ErrorCode::Replaced, "Agent was replaced"),
                },
                ErrorCode::Replaced,
            ),
            (
                crate::DataSendFailure::ChannelFailed,
                ErrorCode::ConnectionFailed,
            ),
            (
                crate::DataSendFailure::HostRejected,
                ErrorCode::ConnectionFailed,
            ),
            (
                crate::DataSendFailure::QueueFull,
                ErrorCode::CapacityExceeded,
            ),
            (
                crate::DataSendFailure::SequenceExhausted,
                ErrorCode::CapacityExceeded,
            ),
        ] {
            let info = ErrorInfo::from(&failure);
            assert_eq!(info.code, code);
            assert!(info.message.len() <= 256);
            assert_eq!(
                ErrorInfo::from(&model::AgentError::OperationFailed(info.clone())),
                info,
            );
            assert_ffi_round_trip(info);
            assert_ffi_round_trip(failure);
        }
        for (error, code) in [
            (
                model::TopicError::SendQueueFull("private-topic".into()),
                ErrorCode::CapacityExceeded,
            ),
            (
                model::TopicError::SequenceExhausted("private-topic".into()),
                ErrorCode::CapacityExceeded,
            ),
            (
                model::TopicError::PublisherUnavailable("private-topic".into()),
                ErrorCode::NotReady,
            ),
        ] {
            let info = ErrorInfo::from(&model::AgentError::InvalidTopic(error));
            assert_eq!(info.code, code);
            assert!(!info.message.contains("private-topic"));
            assert_ffi_round_trip(info);
        }
        let expired = ErrorInfo::from(&Failure {
            class: FailureClass::ResourceExpired,
            message: "untrusted credential or proof details".into(),
        });
        assert_eq!(expired.code, ErrorCode::ConnectionFailed);
        assert_eq!(expired.message, "Resource is no longer available");
        for mode in [
            DataDelivery::Latest,
            DataDelivery::Unreliable,
            DataDelivery::Reliable,
        ] {
            assert_ffi_round_trip(crate::DataEvent::Message {
                participant_id: "participant".into(),
                track_id: "chat".into(),
                publication_id: "data-track".into(),
                delivery: mode,
                sequence: u64::MAX.saturating_sub(1),
                data: vec![0, 255],
            });
        }
    }

    fn assert_ffi_round_trip<T>(value: T)
    where
        T: Clone + Debug + PartialEq + uniffi::Lift<UniFfiTag> + uniffi::Lower<UniFfiTag>,
    {
        let buffer = <T as uniffi::Lower<UniFfiTag>>::lower_into_rust_buffer(value.clone());
        let lifted = <T as uniffi::Lift<UniFfiTag>>::try_lift_from_rust_buffer(buffer)
            .expect("valid UniFFI serialization");
        assert_eq!(lifted, value);
    }
}
