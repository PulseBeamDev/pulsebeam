//! Generated-language boundary for the shared native actor and owned media.
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use agent_core::{ffi as core_ffi, observer::AgentStateObserver};
#[cfg(any(test, feature = "sim"))]
use tokio::sync::Mutex;

mod media;
pub use media::*;
mod collection;
mod frames;
pub use collection::*;
pub use frames::*;
mod resource_state;
pub use resource_state::*;

#[cfg(any(test, feature = "sim"))]
use crate::{AgentEvent as RuntimeEvent, SourceIdentity};

use crate::{
    Agent as RuntimeAgent, Config, EncodingLimits, EncodingState, Error as RuntimeError, Host,
    InputFrame, MediaConfig, MediaStreamUpdate, NativeStatistics, ObservationStream,
    ProducerFeedback, Publication as RuntimePublication, ReceiveMode, RemoteMedia, StreamUpdate,
    Subscription as RuntimeSubscription,
};

#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct NativeAgentConfig {
    pub session: core_ffi::AgentConfig,
    pub media: MediaConfig,
}

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum NativeError {
    #[error("SDK operation failed: {info:?}")]
    Operation { info: core_ffi::ErrorInfo },
}

impl From<RuntimeError> for NativeError {
    fn from(error: RuntimeError) -> Self {
        Self::Operation {
            info: error.error_info(),
        }
    }
}

impl NativeError {
    fn operation(code: core_ffi::ErrorCode, message: &str) -> Self {
        Self::Operation {
            info: core_ffi::ErrorInfo::new(code, message),
        }
    }
}

#[cfg(any(test, feature = "sim"))]
#[derive(Clone, Debug, PartialEq)]
pub enum NativeEvent {
    Core {
        notification: core_ffi::Notification,
    },
    ProducerFeedback {
        slot: String,
        source: SourceIdentity,
        feedback: ProducerFeedback,
    },
    ChannelMessagesDropped {
        generation: u64,
        channel: u64,
        messages: u64,
        bytes: u64,
    },
    RuntimeFailed {
        message: String,
    },
}

#[cfg(any(test, feature = "sim"))]
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(
    clippy::large_enum_variant,
    reason = "Simulation diagnostic outcomes carry snapshots by value"
)]
pub enum SnapshotUpdate {
    Snapshot { snapshot: core_ffi::Snapshot },
    Lagged { skipped: u64 },
    Closed,
}

#[cfg(any(test, feature = "sim"))]
#[derive(Clone, Debug, PartialEq)]
pub enum EventUpdate {
    Event { event: NativeEvent },
    Lagged { skipped: u64 },
    Closed,
}

#[derive(Clone, Debug, PartialEq, uniffi::Enum)]
pub enum FeedbackUpdate {
    Feedback { feedback: ProducerFeedback },
    Lagged { skipped: u64 },
    Closed,
}

#[derive(uniffi::Object)]
pub struct Agent {
    backing: AgentBacking,
}

enum AgentBacking {
    Runtime(RuntimeAgent),
    StartupFailed(AgentStateObserver),
}

fn startup_failure() -> core_ffi::ErrorInfo {
    core_ffi::ErrorInfo::new(
        core_ffi::ErrorCode::InitializationFailed,
        "Native Agent startup failed",
    )
}

fn invalid_agent_config_error() -> NativeError {
    NativeError::operation(
        core_ffi::ErrorCode::InvalidArgument,
        "Invalid Agent configuration",
    )
}

fn native_host_runtime() -> Result<Arc<tokio::runtime::Runtime>, ()> {
    static RUNTIME: OnceLock<StdMutex<Option<Arc<tokio::runtime::Runtime>>>> = OnceLock::new();
    let runtime = RUNTIME.get_or_init(|| StdMutex::new(None));
    let mut runtime = runtime.lock().map_err(|_| ())?;
    if let Some(runtime) = runtime.as_ref() {
        return Ok(Arc::clone(runtime));
    }
    let created = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|_| ())?;
    let created = Arc::new(created);
    *runtime = Some(Arc::clone(&created));
    Ok(created)
}

fn start_host() -> Result<(Arc<tokio::runtime::Runtime>, Host), ()> {
    let runtime = native_host_runtime()?;
    let client = {
        let _entered = runtime.handle().enter();
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| ())?
    };
    Ok((runtime, Host::new(Box::new(client))))
}

fn construct_agent(config: NativeAgentConfig) -> Result<Arc<Agent>, NativeError> {
    construct_agent_with(config, start_host)
}

fn construct_agent_with(
    config: NativeAgentConfig,
    start_host: impl FnOnce() -> Result<(Arc<tokio::runtime::Runtime>, Host), ()>,
) -> Result<Arc<Agent>, NativeError> {
    let session = config
        .session
        .into_core()
        .map_err(|_| invalid_agent_config_error())?;
    config.media.validate()?;
    let Ok((native_runtime, host)) = start_host() else {
        let mut state = core_ffi::AgentState::from(&agent_core::Snapshot::default());
        state.status = core_ffi::AgentStatus::Failed;
        state.error = Some(startup_failure());
        return Ok(Arc::new(Agent {
            backing: AgentBacking::StartupFailed(AgentStateObserver::new(state)),
        }));
    };
    let _entered = native_runtime.handle().enter();
    let runtime = RuntimeAgent::spawn_on_handle(
        Config {
            session,
            media: config.media,
            decoded_video_observer: None,
            encoded_video_observer: None,
        },
        host,
        native_runtime.handle(),
    )?;
    Ok(Agent::from_runtime(runtime))
}

#[uniffi::export(async_runtime = "tokio")]
impl Agent {
    #[uniffi::constructor]
    pub fn new(config: core_ffi::AgentConfig) -> Result<Arc<Self>, NativeError> {
        construct_agent(NativeAgentConfig {
            session: config,
            media: MediaConfig::default(),
        })
    }

    #[uniffi::constructor]
    pub fn create_with_media(config: NativeAgentConfig) -> Result<Arc<Self>, NativeError> {
        construct_agent(config)
    }

    pub fn renew(&self, token: String) -> Result<(), NativeError> {
        self.runtime()?.renew(token).map_err(Into::into)
    }
    pub fn state(&self) -> core_ffi::AgentState {
        match &self.backing {
            AgentBacking::Runtime(runtime) => runtime.state(),
            AgentBacking::StartupFailed(observer) => observer.state(),
        }
    }
    pub fn support_report(&self) -> core_ffi::SupportReport {
        core_ffi::SupportReport {
            connection_id: self.state().connection_id,
        }
    }

    pub fn updates(&self) -> Result<Arc<AgentUpdates>, NativeError> {
        let updates = match &self.backing {
            AgentBacking::Runtime(runtime) => runtime.updates(),
            AgentBacking::StartupFailed(observer) => observer.updates(),
        }?;
        Ok(Arc::new(AgentUpdates { updates }))
    }
    pub fn data(&self, track_id: String) -> Result<Arc<LocalDataTrack>, NativeError> {
        Ok(Arc::new(LocalDataTrack {
            runtime: self
                .runtime()?
                .data(track_id, agent_core::DataDelivery::Reliable)?,
        }))
    }
    pub fn room(&self, name: String) -> Result<Arc<RoomRef>, NativeError> {
        Ok(Arc::new(RoomRef {
            runtime: self.runtime()?.room(name)?,
        }))
    }
    pub fn statistics(&self) -> Option<NativeStatistics> {
        self.runtime().ok()?.statistics().borrow().clone()
    }
    pub fn is_closed(&self) -> bool {
        match &self.backing {
            AgentBacking::Runtime(runtime) => runtime.is_closed(),
            AgentBacking::StartupFailed(observer) => {
                observer.state().status == core_ffi::AgentStatus::Closed
            }
        }
    }
    pub fn join(&self, room: String) -> Result<(), NativeError> {
        self.runtime()?.join(room).map_err(Into::into)
    }
    pub fn leave(&self) -> Result<(), NativeError> {
        self.runtime()?.leave_room().map_err(Into::into)
    }

    pub async fn close(&self) -> Result<(), NativeError> {
        match &self.backing {
            AgentBacking::Runtime(runtime) => runtime.close().await.map_err(Into::into),
            AgentBacking::StartupFailed(observer) => {
                // This observer only advances once, from its initial failure to Closed.
                observer.close(observer.state()).map_err(|_| {
                    NativeError::operation(core_ffi::ErrorCode::Internal, "Agent close failed")
                })?;
                Ok(())
            }
        }
    }
}

#[cfg(any(test, feature = "sim"))]
impl Agent {
    pub fn snapshot(&self) -> core_ffi::Snapshot {
        (&self
            .runtime()
            .map_or_else(|_| agent_core::Snapshot::default(), RuntimeAgent::snapshot))
            .into()
    }
    pub fn snapshots(&self) -> Arc<SnapshotStream> {
        let (initial, updates) = self
            .runtime()
            .map(RuntimeAgent::snapshot_events)
            .ok()
            .unzip();
        Arc::new(SnapshotStream {
            initial: Mutex::new(initial),
            updates,
        })
    }
    pub fn events(&self) -> Arc<EventStream> {
        Arc::new(EventStream {
            updates: self.runtime().ok().map(RuntimeAgent::events),
        })
    }
}

impl Agent {
    pub fn from_runtime(runtime: RuntimeAgent) -> Arc<Self> {
        Arc::new(Self {
            backing: AgentBacking::Runtime(runtime),
        })
    }

    fn runtime(&self) -> Result<&RuntimeAgent, NativeError> {
        match &self.backing {
            AgentBacking::Runtime(runtime) => Ok(runtime),
            AgentBacking::StartupFailed(observer) => {
                let state = observer.state();
                if state.status != core_ffi::AgentStatus::Closed
                    && let Some(info) = state.error
                {
                    return Err(NativeError::Operation { info });
                }
                Err(RuntimeError::Closed.into())
            }
        }
    }
}

#[derive(uniffi::Object)]
pub struct AgentUpdates {
    updates: agent_core::observer::AgentUpdates,
}

#[uniffi::export(async_runtime = "tokio")]
impl AgentUpdates {
    pub async fn next(&self) -> Result<Option<core_ffi::AgentState>, NativeError> {
        Ok(self.updates.next()?.await)
    }

    pub fn close(&self) {
        self.updates.close();
    }
}

#[derive(uniffi::Object)]
pub struct LocalDataTrack {
    runtime: crate::LocalDataTrack,
}

#[uniffi::export]
impl LocalDataTrack {
    #[uniffi::method(default(options = None))]
    pub fn publish_packets(
        &self,
        options: Option<core_ffi::PacketPublishOptions>,
    ) -> Result<Arc<PacketPublication>, NativeError> {
        Ok(Arc::new(PacketPublication(
            self.runtime.publish_packets(options.unwrap_or_default())?,
        )))
    }

    #[uniffi::method(default(options = None))]
    pub fn publish(
        &self,
        options: Option<core_ffi::DataPublishOptions>,
    ) -> Result<Arc<DataPublication>, NativeError> {
        let options = options.unwrap_or_default();
        Ok(Arc::new(DataPublication {
            runtime: self
                .runtime
                .publish_with_delivery(options.delivery.unwrap_or_default())?,
        }))
    }
}

#[derive(uniffi::Object)]
pub struct DataPublication {
    runtime: crate::DataPublication,
}

#[uniffi::export(async_runtime = "tokio")]
impl DataPublication {
    pub fn state(&self) -> core_ffi::DataPublicationState {
        self.runtime.state()
    }
    pub fn updates(&self) -> Result<Arc<DataPublicationUpdates>, NativeError> {
        Ok(Arc::new(DataPublicationUpdates {
            runtime: self.runtime.updates()?,
        }))
    }
    pub async fn send(&self, data: Vec<u8>) -> Result<(), NativeError> {
        self.runtime.send(data).await.map_err(Into::into)
    }
    pub async fn close(&self) -> Result<(), NativeError> {
        self.runtime.close().map_err(Into::into)
    }
}

#[derive(uniffi::Object)]
pub struct RoomRef {
    runtime: crate::RoomRef,
}

#[uniffi::export]
impl RoomRef {
    #[uniffi::method(default(config = None))]
    pub fn watch(&self, config: Option<core_ffi::WatchConfig>) -> Result<Arc<Watch>, NativeError> {
        Ok(Arc::new(Watch {
            room: self.runtime.clone(),
            runtime: self.runtime.watch(config.unwrap_or_default())?,
        }))
    }

    pub fn name(&self) -> String {
        self.runtime.name().into()
    }

    pub fn participant(&self, id: String) -> Result<Arc<Participant>, NativeError> {
        Ok(Arc::new(Participant {
            runtime: self.runtime.participant(id)?,
        }))
    }
}

#[uniffi::export]
impl RoomRef {
    #[uniffi::method(default(filter = None))]
    pub fn data(&self, filter: Option<agent_core::TrackFilter>) -> Arc<DataSetRef> {
        Arc::new(DataSetRef {
            room: self.runtime.clone(),
            filter: filter.unwrap_or_default(),
        })
    }
}

#[derive(uniffi::Object)]
pub struct DataSetRef {
    room: crate::RoomRef,
    filter: agent_core::TrackFilter,
}

#[uniffi::export]
impl DataSetRef {
    pub fn subscribe(&self) -> Result<Arc<DataSubscription>, NativeError> {
        Ok(Arc::new(DataSubscription {
            runtime: self.room.subscribe_data(self.filter.clone())?,
        }))
    }
}

#[derive(uniffi::Object)]
pub struct Watch {
    runtime: crate::Watch,
    room: crate::RoomRef,
}

#[uniffi::export(async_runtime = "tokio")]
impl Watch {
    pub fn state(&self) -> CatalogWatchState {
        CatalogWatchState::new(self.runtime.state(), &self.room)
    }
    pub fn updates(&self) -> Result<Arc<WatchUpdates>, NativeError> {
        Ok(Arc::new(WatchUpdates {
            room: self.room.clone(),
            runtime: self.runtime.updates()?,
        }))
    }
    pub async fn close(&self) {
        self.runtime.close();
    }
}

#[derive(uniffi::Record)]
pub struct CatalogWatchState {
    pub observation_revision: u64,
    pub room: String,
    pub limit: u32,
    pub cursor: Vec<u8>,
    pub status: core_ffi::WatchStatus,
    pub participants: Option<Vec<Arc<CatalogParticipant>>>,
    pub has_more: Option<bool>,
    pub next_cursor: Option<Vec<u8>>,
    pub cursor_expires_at_unix_seconds: Option<i64>,
    pub error: Option<core_ffi::ErrorInfo>,
}

impl CatalogWatchState {
    fn new(state: core_ffi::WatchState, room: &crate::RoomRef) -> Self {
        Self {
            observation_revision: state.observation_revision,
            room: state.room,
            limit: state.limit,
            cursor: state.cursor,
            status: state.status,
            participants: state.page.as_ref().map(|page| {
                page.participants()
                    .into_iter()
                    .map(|entry| {
                        Arc::new(CatalogParticipant {
                            entry,
                            room: room.clone(),
                        })
                    })
                    .collect()
            }),
            has_more: state.page.as_ref().map(|page| page.has_more()),
            next_cursor: state.page.as_ref().map(|page| page.next_cursor()),
            cursor_expires_at_unix_seconds: state
                .page
                .as_ref()
                .map(|page| page.cursor_expires_at_unix_seconds()),
            error: state.error,
        }
    }
}

#[derive(uniffi::Object)]
pub struct CatalogParticipant {
    entry: core_ffi::CatalogParticipantInfo,
    room: crate::RoomRef,
}

#[uniffi::export]
impl CatalogParticipant {
    pub fn id(&self) -> String {
        self.entry.id.clone()
    }

    pub fn tracks(&self) -> Vec<core_ffi::CatalogPublicationInfo> {
        self.entry.publications.clone()
    }

    pub fn video(&self, label: String) -> Result<Arc<media::RemoteVideoTrack>, NativeError> {
        Participant {
            runtime: self.room.participant(self.entry.id.clone())?,
        }
        .video(label)
    }

    pub fn audio(&self, label: String) -> Result<Arc<media::RemoteAudioTrack>, NativeError> {
        Participant {
            runtime: self.room.participant(self.entry.id.clone())?,
        }
        .audio(label)
    }

    pub fn data(&self, label: String) -> Result<Arc<RemoteDataTrack>, NativeError> {
        Participant {
            runtime: self.room.participant(self.entry.id.clone())?,
        }
        .data(label)
    }
}

#[derive(uniffi::Object)]
pub struct Participant {
    runtime: crate::Participant,
}

#[uniffi::export]
impl Participant {
    pub fn id(&self) -> String {
        self.runtime.id().into()
    }
    pub fn data(&self, track_id: String) -> Result<Arc<RemoteDataTrack>, NativeError> {
        Ok(Arc::new(RemoteDataTrack {
            runtime: self.runtime.data(track_id)?,
        }))
    }
}

#[derive(uniffi::Object)]
pub struct RemoteDataTrack {
    runtime: crate::RemoteDataTrack,
}

#[uniffi::export]
impl RemoteDataTrack {
    #[uniffi::method(default(decode_target = None))]
    pub fn subscribe_packets(
        &self,
        decode_target: Option<u32>,
    ) -> Result<Arc<PacketSubscription>, NativeError> {
        Ok(Arc::new(PacketSubscription(
            self.runtime.subscribe_packets(decode_target)?,
        )))
    }

    pub fn subscribe(&self) -> Result<Arc<DataSubscription>, NativeError> {
        Ok(Arc::new(DataSubscription {
            runtime: self.runtime.subscribe()?,
        }))
    }
}

#[derive(uniffi::Object)]
pub struct PacketPublication(crate::PacketPublication);

#[uniffi::export(async_runtime = "tokio")]
impl PacketPublication {
    pub fn submit(
        &self,
        packet: agent_core::PacketPayload,
    ) -> Result<Option<core_ffi::RejectedPacket>, NativeError> {
        self.0.submit(packet).map_err(Into::into)
    }
    pub async fn next(&self) -> Result<Option<agent_core::PacketEvent>, NativeError> {
        self.0.next().await.map_err(Into::into)
    }
    pub async fn close(&self) -> Result<(), NativeError> {
        self.0.close().map_err(Into::into)
    }
}

#[derive(uniffi::Object)]
pub struct PacketSubscription(crate::PacketSubscription);

#[uniffi::export(async_runtime = "tokio")]
impl PacketSubscription {
    pub fn request_refresh(&self) -> Result<(), NativeError> {
        self.0.request_refresh().map_err(Into::into)
    }
    pub async fn next(&self) -> Result<Option<agent_core::PacketEvent>, NativeError> {
        self.0.next().await.map_err(Into::into)
    }
    pub async fn close(&self) -> Result<(), NativeError> {
        self.0.close().map_err(Into::into)
    }
}

#[derive(uniffi::Object)]
pub struct DataSubscription {
    runtime: crate::DataReceiver,
}

#[uniffi::export(async_runtime = "tokio")]
impl DataSubscription {
    pub fn state(&self) -> core_ffi::DataSubscriptionState {
        self.runtime.state()
    }
    pub fn updates(&self) -> Result<Arc<DataSubscriptionUpdates>, NativeError> {
        Ok(Arc::new(DataSubscriptionUpdates {
            runtime: self.runtime.updates()?,
        }))
    }
    pub fn is_closed(&self) -> bool {
        self.runtime.is_closed()
    }
    pub async fn next(&self) -> Result<Option<agent_core::DataEvent>, NativeError> {
        match self.runtime.next().await? {
            agent_core::DataUpdate::Event { event } => Ok(Some(event)),
            agent_core::DataUpdate::Closed => Ok(None),
        }
    }
    pub async fn close(&self) -> Result<(), NativeError> {
        self.runtime.close().await.map_err(Into::into)
    }
}

#[derive(uniffi::Object)]
pub struct RemoteMediaReceiver {
    runtime: RemoteMedia,
}

#[uniffi::export(async_runtime = "tokio")]
impl RemoteMediaReceiver {
    pub fn source_track_id(&self) -> Option<String> {
        self.runtime.source_track_id().map(str::to_owned)
    }
    pub fn generation(&self) -> u64 {
        self.runtime.generation()
    }
    pub fn receiver(&self) -> u64 {
        self.runtime.receiver()
    }
    pub async fn next(&self) -> MediaStreamUpdate {
        self.runtime.next().await
    }
    pub async fn close(&self) {
        self.runtime.close().await;
    }
    pub async fn request_keyframe(&self) -> Result<(), NativeError> {
        self.runtime.request_keyframe().await.map_err(Into::into)
    }
}

#[cfg(any(test, feature = "sim"))]
pub struct SnapshotStream {
    initial: Mutex<Option<agent_core::Snapshot>>,
    updates: Option<ObservationStream<agent_core::Snapshot>>,
}
#[cfg(any(test, feature = "sim"))]
impl SnapshotStream {
    pub fn is_closed(&self) -> bool {
        self.updates
            .as_ref()
            .is_none_or(ObservationStream::is_closed)
    }
    pub async fn close(&self) {
        if let Some(updates) = &self.updates {
            updates.close().await;
        }
        self.initial.lock().await.take();
    }
    pub async fn next(&self) -> SnapshotUpdate {
        let initial = self.initial.lock().await.take();
        let Some(updates) = &self.updates else {
            return SnapshotUpdate::Closed;
        };
        if updates.is_closed() {
            return SnapshotUpdate::Closed;
        }
        if let Some(snapshot) = initial {
            return SnapshotUpdate::Snapshot {
                snapshot: (&snapshot).into(),
            };
        }
        match updates.next().await {
            StreamUpdate::Value(snapshot) => SnapshotUpdate::Snapshot {
                snapshot: (&snapshot).into(),
            },
            StreamUpdate::Lagged { skipped } => SnapshotUpdate::Lagged { skipped },
            StreamUpdate::Closed => SnapshotUpdate::Closed,
        }
    }
}

#[cfg(any(test, feature = "sim"))]
pub struct EventStream {
    updates: Option<ObservationStream<RuntimeEvent>>,
}
#[cfg(any(test, feature = "sim"))]
impl EventStream {
    pub fn is_closed(&self) -> bool {
        self.updates
            .as_ref()
            .is_none_or(ObservationStream::is_closed)
    }
    pub async fn close(&self) {
        if let Some(updates) = &self.updates {
            updates.close().await;
        }
    }
    pub async fn next(&self) -> EventUpdate {
        let Some(updates) = &self.updates else {
            return EventUpdate::Closed;
        };
        match updates.next().await {
            StreamUpdate::Value(event) => EventUpdate::Event {
                event: match event {
                    RuntimeEvent::Core(notification) => NativeEvent::Core {
                        notification: notification.into(),
                    },
                    RuntimeEvent::ProducerFeedback {
                        slot,
                        source,
                        feedback,
                    } => NativeEvent::ProducerFeedback {
                        slot: match slot {
                            agent_core::MediaSlot::LocalVideo(slot) => slot,
                            slot => format!("{slot:?}"),
                        },
                        source,
                        feedback,
                    },
                    RuntimeEvent::ChannelMessagesDropped {
                        generation,
                        channel,
                        messages,
                        bytes,
                    } => NativeEvent::ChannelMessagesDropped {
                        generation,
                        channel,
                        messages,
                        bytes,
                    },
                    RuntimeEvent::RuntimeFailed(message) => NativeEvent::RuntimeFailed { message },
                },
            },
            StreamUpdate::Lagged { skipped } => EventUpdate::Lagged { skipped },
            StreamUpdate::Closed => EventUpdate::Closed,
        }
    }
}

#[derive(uniffi::Object)]
pub struct FeedbackStream {
    updates: ObservationStream<ProducerFeedback>,
}
#[uniffi::export(async_runtime = "tokio")]
impl FeedbackStream {
    pub fn is_closed(&self) -> bool {
        self.updates.is_closed()
    }
    pub async fn close(&self) {
        self.updates.close().await;
    }
    pub async fn next(&self) -> FeedbackUpdate {
        match self.updates.next().await {
            StreamUpdate::Value(feedback) => FeedbackUpdate::Feedback { feedback },
            StreamUpdate::Lagged { skipped } => FeedbackUpdate::Lagged { skipped },
            StreamUpdate::Closed => FeedbackUpdate::Closed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use core_ffi::{AgentStatus, ErrorCode};

    fn config() -> NativeAgentConfig {
        NativeAgentConfig {
            session: agent_core::AgentConfig {
                endpoint: "http://pulsebeam.test".into(),
                token: "token".into(),
                retry: agent_core::RetryPolicy::default(),
                log_level: agent_core::LogLevel::default(),
            }
            .into(),
            media: MediaConfig::default(),
        }
    }

    #[tokio::test]
    async fn host_startup_failure_uses_the_agent_observer_without_a_runtime() {
        let agent = construct_agent_with(config(), || Err(())).unwrap();
        let failed = agent.state();
        assert_eq!(failed.status, AgentStatus::Failed);
        assert_eq!(
            failed.error.as_ref().unwrap().code,
            ErrorCode::InitializationFailed
        );
        assert_eq!(failed.desired_room, None);
        assert!(!agent.is_closed());
        assert!(agent.statistics().is_none());
        assert!(agent.support_report().connection_id.is_none());

        let updates = agent.updates().unwrap();
        assert_eq!(updates.next().await.unwrap(), Some(failed.clone()));
        for result in [
            agent.join("room".into()),
            agent.leave(),
            agent.renew("new-token".into()),
            agent.room("room".into()).map(|_| ()),
            agent.create_audio_input().await.map(|_| ()),
        ] {
            assert!(
                matches!(result, Err(NativeError::Operation { info }) if Some(info.clone()) == failed.error)
            );
        }
        assert_eq!(agent.state(), failed);

        agent.close().await.unwrap();
        agent.close().await.unwrap();
        let closed = agent.state();
        assert!(agent.is_closed());
        assert_eq!(closed.status, AgentStatus::Closed);
        assert_eq!(closed.observation_revision, failed.observation_revision + 1);
        assert_eq!(updates.next().await.unwrap(), Some(closed.clone()));
        assert_eq!(updates.next().await.unwrap(), None);
        assert_eq!(agent.updates().unwrap().next().await.unwrap(), Some(closed));
        assert!(
            matches!(agent.leave(), Err(NativeError::Operation { info }) if info.code == ErrorCode::Closed)
        );
    }

    #[test]
    fn invalid_session_and_media_do_not_attempt_host_startup() {
        let mut invalid_session = config();
        invalid_session.session.endpoint = "not an endpoint".into();
        let mut invalid_audio = config();
        invalid_audio.media.audio_input = crate::AudioInput::EncodedOpus { channels: 0 };
        let mut invalid_video = config();
        invalid_video
            .media
            .video_publications
            .push(crate::VideoPublicationConfig {
                slot: "camera".into(),
                source: crate::VideoSourceConfig {
                    encodings: Vec::new(),
                    dependency_descriptor: true,
                },
            });
        for invalid in [invalid_session, invalid_audio, invalid_video] {
            let result =
                construct_agent_with(invalid, || panic!("invalid config reached host startup"));
            assert!(
                matches!(result, Err(NativeError::Operation { info }) if info.code == ErrorCode::InvalidArgument)
            );
        }
    }

    #[tokio::test]
    async fn foreign_control_uses_actor_order_and_failed_desired_does_not_consume_a_revision() {
        // No connect intent: this is a boundary/policy test, not native media proof.
        let agent = Agent::new(config().session).unwrap();
        let runtime = agent.runtime().unwrap();
        let mut desired = core_ffi::DesiredState::from(agent_core::DesiredState::default());
        desired.publications.push(core_ffi::PublicationIntent {
            slot: "publication".into(),
            kind: core_ffi::MediaKind::Video,
            active: true,
            track_id: String::new(),
        });
        assert!(runtime.replace_foreign_desired(desired).await.is_err());
        assert_eq!(agent.snapshot().desired_revision, 0);
        let disconnected = || core_ffi::DesiredState::from(agent_core::DesiredState::default());
        runtime
            .replace_foreign_desired(disconnected())
            .await
            .unwrap();
        assert_eq!(agent.snapshot().desired_revision, 1);
        runtime
            .replace_foreign_desired(disconnected())
            .await
            .unwrap();
        assert_eq!(agent.snapshot().desired_revision, 2);
        let events = agent.events();
        let snapshots = agent.snapshots();
        agent.close().await.unwrap();
        agent.close().await.unwrap();
        assert!(agent.is_closed());
        assert!(matches!(
            agent.join("room".into()),
            Err(NativeError::Operation { info }) if info.code == core_ffi::ErrorCode::Closed
        ));
        assert!(
            runtime
                .replace_foreign_desired(disconnected())
                .await
                .is_err()
        );
        assert!(matches!(events.next().await, EventUpdate::Closed));
        assert!(matches!(snapshots.next().await, SnapshotUpdate::Closed));
        assert!(matches!(
            agent.audio("microphone".into()).unwrap().publish(None),
            Err(NativeError::Operation { info }) if info.code == ErrorCode::Closed
        ));
    }
}
