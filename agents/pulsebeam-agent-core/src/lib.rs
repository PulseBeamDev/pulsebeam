#![cfg_attr(
    test,
    allow(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used,
    )
)]
extern crate alloc;

mod agent;
mod catalog;
mod effect;
mod event;
mod http;
mod id;
mod identity;
mod logging;
mod model;
mod rtc_preparation;
mod session_effect;
mod signaling;
mod topic;
mod track;
mod webrtc_state;

pub mod assembly;
pub mod client_sdp;
pub mod ffi;
pub mod jitter;
mod native_transport;
pub mod resource_control;
pub use native_transport::{MAX_NATIVE_ANSWER_BYTES, NativeEffect, NativeEvent};
pub mod media;
pub mod message;
pub mod observer;

pub use ffi::DataDelivery;
#[cfg(feature = "bindings")]
pub use ffi::UniFfiTag;

pub use agent::{
    AdmittedMedia, AdmittedMediaSnapshot, Agent, AgentCommand, AgentError, CollectionStatus,
    DataSendReceipt, NativeResource, PacketEvent, PacketIntent, PacketPayload, SelectorMatch,
    SelectorState, SelectorStatus, SelectorTrackKind, SourcePreparation, SourceReadiness,
    SubscriptionSelector, TrackFilter,
};
pub use effect::{
    BootstrapCapabilities, DataChannelBinding, DataChannelEffect, DataChannelReliability,
    DataChannelSpec, Effect, HttpEffect, OfferResources, PreparedDataChannel, RtcEffect,
    TimerEffect, negotiated_slot_bindings,
};
pub use event::{DataChannelEvent, HostEvent, HttpEvent, RtcEvent, TimerEvent};
pub use http::{HttpHeader, HttpMethod, HttpRequest, HttpResponse};
pub use id::{ChannelId, Generation, OperationId, TimerId};
pub use identity::{ConnectionId, ParticipantId, TrackId};
pub use logging::DeferredLog;
pub(crate) use model::MAX_MID_BYTES;
pub use model::{
    AgentConfig, AudioSubscription, ConnectionRecovery, ConnectionState, CredentialOutcome,
    CredentialStatus, DesiredState, Failure, FailureClass, LogLevel, MediaDirection, MediaKind,
    MediaSlot, Notification, OpaquePublication, OpaqueSubscription, Publication, PublicationIntent,
    RetryPolicy, RtpSource, RtpSourceParameter, SlotBinding, Snapshot, TrackSelector,
    ValidationError, VideoSubscription, validate_participant_id, validate_room_name,
};
pub use signaling::SignalingError;
pub use topic::{
    DataSendFailure, MAX_TOPIC_CHANNELS, MAX_TOPIC_PAYLOAD_BYTES, TOPIC_SEND_QUEUE_CAPACITY,
    TopicError, TopicPublisher, TopicPublisherStatus, TopicRegistrations, TopicSnapshot,
    TopicSubscriber, TopicSubscriberStatus,
};
pub(crate) use track::TrackResources;
pub use track::{
    DataEvent, DataUpdate, MediaObservationControl, MediaObservationId, MediaObservationTarget,
    MediaPublishOptions, PublicationInputControl, PublicationInputId, PublicationInputIntent,
    PublicationInputOperation, PublicationInputState, PublicationInputTarget, ResourceCommand,
    ResourceResult, TrackOwner, TrackResourceError, TrackSpec, VideoCodecRequirement,
    VideoObservation,
};

#[cfg(test)]
mod tests;
