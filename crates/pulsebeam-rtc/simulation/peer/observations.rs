//! Owned observation cursors used by the simulator.
use agent_core::ffi as core_ffi;
use std::sync::Arc;
mod media;
pub use media::*;
mod collection;
mod frames;
pub use collection::*;
pub use frames::*;
mod resource_state;
pub use resource_state::*;

use crate::{
    Agent as RuntimeAgent, EncodingLimits, EncodingState, Error as RuntimeError, InputFrame,
    MediaStreamUpdate, ObservationStream, ProducerFeedback, Publication as RuntimePublication,
    ReceiveMode, RemoteMedia, StreamUpdate, Subscription as RuntimeSubscription, WebRtcStatistics,
};
#[derive(Debug, thiserror::Error)]
pub enum WebRtcError {
    #[error("WebRTC operation failed: {info:?}")]
    Operation { info: core_ffi::ErrorInfo },
}

impl From<RuntimeError> for WebRtcError {
    fn from(error: RuntimeError) -> Self {
        Self::Operation {
            info: error.error_info(),
        }
    }
}

impl WebRtcError {
    fn operation(code: core_ffi::ErrorCode, message: &str) -> Self {
        Self::Operation {
            info: core_ffi::ErrorInfo::new(code, message),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum FeedbackUpdate {
    Feedback { feedback: ProducerFeedback },
    Lagged { skipped: u64 },
    Closed,
}

pub struct Agent(RuntimeAgent);

impl Agent {
    pub fn from_runtime(runtime: RuntimeAgent) -> Arc<Self> {
        Arc::new(Self(runtime))
    }
    pub fn renew(&self, token: String) -> Result<(), WebRtcError> {
        self.0.renew(token).map_err(Into::into)
    }
    pub fn state(&self) -> core_ffi::AgentState {
        self.0.state()
    }
    pub fn support_report(&self) -> core_ffi::SupportReport {
        core_ffi::SupportReport {
            connection_id: self.state().connection_id,
        }
    }
    pub fn updates(&self) -> Result<Arc<AgentUpdates>, WebRtcError> {
        let updates = self.0.updates()?;
        Ok(Arc::new(AgentUpdates { updates }))
    }
    pub fn data(&self, track_id: String) -> Result<Arc<LocalDataTrack>, WebRtcError> {
        Ok(Arc::new(LocalDataTrack {
            runtime: self.0.data(track_id, agent_core::DataDelivery::Reliable)?,
        }))
    }
    pub fn room(&self, name: String) -> Result<Arc<RoomRef>, WebRtcError> {
        Ok(Arc::new(RoomRef {
            runtime: self.0.room(name)?,
        }))
    }
    pub fn statistics(&self) -> Option<WebRtcStatistics> {
        self.0.statistics().borrow().clone()
    }
    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }
    pub fn join(&self, room: String) -> Result<(), WebRtcError> {
        self.0.join(room).map_err(Into::into)
    }
    pub fn leave(&self) -> Result<(), WebRtcError> {
        self.0.leave_room().map_err(Into::into)
    }

    pub async fn close(&self) -> Result<(), WebRtcError> {
        self.0.close().await.map_err(Into::into)
    }
}
impl Agent {
    pub fn snapshot(&self) -> Result<agent_core::Snapshot, WebRtcError> {
        Ok(self.0.snapshot())
    }
    pub fn snapshot_events(
        &self,
    ) -> Result<
        (
            agent_core::Snapshot,
            ObservationStream<agent_core::Snapshot>,
        ),
        WebRtcError,
    > {
        Ok(self.0.snapshot_events())
    }
}
pub struct AgentUpdates {
    updates: agent_core::observer::AgentUpdates,
}

impl AgentUpdates {
    pub async fn next(&self) -> Result<Option<core_ffi::AgentState>, WebRtcError> {
        Ok(self.updates.next()?.await)
    }

    pub fn close(&self) {
        self.updates.close();
    }
}

pub struct LocalDataTrack {
    runtime: crate::LocalDataTrack,
}

impl LocalDataTrack {
    pub fn publish_packets(
        &self,
        options: Option<core_ffi::PacketPublishOptions>,
    ) -> Result<Arc<PacketPublication>, WebRtcError> {
        Ok(Arc::new(PacketPublication(
            self.runtime.publish_packets(options.unwrap_or_default())?,
        )))
    }

    pub fn publish(
        &self,
        options: Option<core_ffi::DataPublishOptions>,
    ) -> Result<Arc<DataPublication>, WebRtcError> {
        let options = options.unwrap_or_default();
        Ok(Arc::new(DataPublication {
            runtime: self
                .runtime
                .publish_with_delivery(options.delivery.unwrap_or_default())?,
        }))
    }
}

pub struct DataPublication {
    runtime: crate::DataPublication,
}

impl DataPublication {
    pub fn state(&self) -> core_ffi::DataPublicationState {
        self.runtime.state()
    }
    pub fn updates(&self) -> Result<Arc<DataPublicationUpdates>, WebRtcError> {
        Ok(Arc::new(DataPublicationUpdates {
            runtime: self.runtime.updates()?,
        }))
    }
    pub async fn send(&self, data: Vec<u8>) -> Result<(), WebRtcError> {
        self.runtime.send(data).await.map_err(Into::into)
    }
    pub async fn close(&self) -> Result<(), WebRtcError> {
        self.runtime.close().map_err(Into::into)
    }
}

pub struct RoomRef {
    runtime: crate::RoomRef,
}

impl RoomRef {
    pub fn watch(&self, config: Option<core_ffi::WatchConfig>) -> Result<Arc<Watch>, WebRtcError> {
        Ok(Arc::new(Watch {
            runtime: self.runtime.watch(config.unwrap_or_default())?,
        }))
    }

    pub fn name(&self) -> String {
        self.runtime.name().into()
    }

    pub fn participant(&self, id: String) -> Result<Arc<Participant>, WebRtcError> {
        Ok(Arc::new(Participant {
            runtime: self.runtime.participant(id)?,
        }))
    }
}

impl RoomRef {
    pub fn data(&self, filter: Option<agent_core::TrackFilter>) -> Arc<DataSetRef> {
        Arc::new(DataSetRef {
            room: self.runtime.clone(),
            filter: filter.unwrap_or_default(),
        })
    }
}

pub struct DataSetRef {
    room: crate::RoomRef,
    filter: agent_core::TrackFilter,
}

impl DataSetRef {
    pub fn subscribe(&self) -> Result<Arc<DataSubscription>, WebRtcError> {
        Ok(Arc::new(DataSubscription {
            runtime: self.room.subscribe_data(self.filter.clone())?,
        }))
    }
}

pub struct Watch {
    runtime: crate::Watch,
}

impl Watch {
    pub fn state(&self) -> core_ffi::WatchState {
        self.runtime.state()
    }
    pub fn updates(&self) -> Result<Arc<WatchUpdates>, WebRtcError> {
        Ok(Arc::new(WatchUpdates {
            runtime: self.runtime.updates()?,
        }))
    }
    pub async fn close(&self) {
        self.runtime.close();
    }
}

pub struct Participant {
    runtime: crate::Participant,
}

impl Participant {
    pub fn id(&self) -> String {
        self.runtime.id().into()
    }
    pub fn data(&self, track_id: String) -> Result<Arc<RemoteDataTrack>, WebRtcError> {
        Ok(Arc::new(RemoteDataTrack {
            runtime: self.runtime.data(track_id)?,
        }))
    }
}

pub struct RemoteDataTrack {
    runtime: crate::RemoteDataTrack,
}

impl RemoteDataTrack {
    pub fn subscribe_packets(
        &self,
        decode_target: Option<u32>,
    ) -> Result<Arc<PacketSubscription>, WebRtcError> {
        Ok(Arc::new(PacketSubscription(
            self.runtime.subscribe_packets(decode_target)?,
        )))
    }

    pub fn subscribe(&self) -> Result<Arc<DataSubscription>, WebRtcError> {
        Ok(Arc::new(DataSubscription {
            runtime: self.runtime.subscribe()?,
        }))
    }
}

pub struct PacketPublication(crate::PacketPublication);

impl PacketPublication {
    pub fn submit(
        &self,
        packet: agent_core::PacketPayload,
    ) -> Result<Option<core_ffi::RejectedPacket>, WebRtcError> {
        self.0.submit(packet).map_err(Into::into)
    }
    pub async fn next(&self) -> Result<Option<agent_core::PacketEvent>, WebRtcError> {
        self.0.next().await.map_err(Into::into)
    }
    pub async fn close(&self) -> Result<(), WebRtcError> {
        self.0.close().map_err(Into::into)
    }
}

pub struct PacketSubscription(crate::PacketSubscription);

impl PacketSubscription {
    pub fn request_refresh(&self) -> Result<(), WebRtcError> {
        self.0.request_refresh().map_err(Into::into)
    }
    pub async fn next(&self) -> Result<Option<agent_core::PacketEvent>, WebRtcError> {
        self.0.next().await.map_err(Into::into)
    }
    pub async fn close(&self) -> Result<(), WebRtcError> {
        self.0.close().map_err(Into::into)
    }
}

pub struct DataSubscription {
    runtime: crate::DataReceiver,
}

impl DataSubscription {
    pub fn state(&self) -> core_ffi::DataSubscriptionState {
        self.runtime.state()
    }
    pub fn updates(&self) -> Result<Arc<DataSubscriptionUpdates>, WebRtcError> {
        Ok(Arc::new(DataSubscriptionUpdates {
            runtime: self.runtime.updates()?,
        }))
    }
    pub fn is_closed(&self) -> bool {
        self.runtime.is_closed()
    }
    pub async fn next(&self) -> Result<Option<agent_core::DataEvent>, WebRtcError> {
        match self.runtime.next().await? {
            agent_core::DataUpdate::Event { event } => Ok(Some(event)),
            agent_core::DataUpdate::Closed => Ok(None),
        }
    }
    pub async fn close(&self) -> Result<(), WebRtcError> {
        self.runtime.close().await.map_err(Into::into)
    }
}

pub struct RemoteMediaReceiver {
    runtime: RemoteMedia,
}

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
    pub async fn request_keyframe(&self) -> Result<(), WebRtcError> {
        self.runtime.request_keyframe().await.map_err(Into::into)
    }
}

pub struct FeedbackStream {
    updates: ObservationStream<ProducerFeedback>,
}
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
