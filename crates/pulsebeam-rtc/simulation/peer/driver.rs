//! Drive Core effects against a controlled or loopback libwebrtc session.
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use crate::http_client::AsyncHttpClient;
use agent_core::{
    AgentCommand, DesiredState, Effect, HostEvent, HttpEffect, HttpEvent, HttpHeader, HttpMethod,
    MediaSlot, Notification, OperationId, RtcEffect, RtcEvent, Snapshot, SourceReadiness,
    TimerEffect, TimerEvent, TimerId,
};
use pulsebeam_webrtc_sys as rtc;
use tokio::sync::{Mutex, Notify, broadcast, mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::observation_types::*;
use crate::peer::{Observation, WebRtcPeer};

mod catalog;
pub use catalog::Watch;
mod control;
use control::{Control, PublicationControl};
mod data;
pub(crate) use data::MediaCollection;
pub use data::{
    DataPublication, DataReceiver, LocalDataTrack, PacketPublication, PacketSubscription,
    Participant, RemoteDataTrack, RoomRef,
};
mod producer;
pub use producer::ProducerInput;
use producer::ProducerIo;
mod publication;
use publication::{InputTarget, PublicationInput, PublicationLease, RegisteredInput};
pub use publication::{Pipe, Publication, PublicationUpdates};
pub(crate) mod frames;
mod subscription;
pub use subscription::Subscription;
use subscription::{ObservationIo, SubscriptionLease};
mod track;
pub use track::{LocalAudioTrack, LocalVideoTrack, RemoteAudioTrack, RemoteVideoTrack};

const COMMANDS: usize = 64;
const MEDIA_COMMANDS: usize = 4;
const EVENTS: usize = 64;
const STREAM_FRAMES: usize = 4;
const OBSERVERS: usize = 32;
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_PRODUCER_LEASES: usize = 64;
// Never overwrite a live consumer solely within one actor turn. Reserve one
// channel entry for each possible SDK-drop observation, then yield before
// draining the next WebRTC batch. Combined mode has two independent counters.
// Queue memory limits remain unchanged.
const FRAME_BUDGET: usize = STREAM_FRAMES - 1;
const COMBINED_FRAME_BUDGET: usize = STREAM_FRAMES - 2;
const PLAYOUT: Duration = Duration::from_millis(10);
const STATS_INTERVAL: Duration = Duration::from_millis(200);
const SIGNALING_HTTP_TIMEOUT: Duration =
    Duration::from_millis(agent_core::HttpRequest::TIMEOUT_MS as u64);

#[derive(Clone, Debug)]
pub struct Config {
    pub session: agent_core::AgentConfig,
    pub media: MediaConfig,
    /// Rust-only callback before polling retention. Defaults to no observer.
    pub decoded_video_observer: Option<crate::DecodedVideoObserver>,
    /// Rust-only combined-mode observation before encoded polling retention.
    /// Requires a decoded observer. Defaults to no encoded observer.
    pub encoded_video_observer: Option<crate::EncodedVideoObserver>,
}
impl Config {
    pub fn new(session: agent_core::AgentConfig) -> Self {
        Self {
            session,
            media: MediaConfig::default(),
            decoded_video_observer: None,
            encoded_video_observer: None,
        }
    }
}

/// Signaling services supplied by the test host.
/// Requests use a ten-second actor-clock deadline. Expiry drops the host I/O
/// future and reports an ordinary HTTP failure to core's existing retry policy.
pub struct Host {
    http: Arc<dyn AsyncHttpClient>,
    options: SessionOptions,
}
impl Host {
    pub fn new(http: Box<dyn AsyncHttpClient>) -> Self {
        Self {
            http: Arc::from(http),
            options: SessionOptions::default(),
        }
    }

    /// Gather ICE candidates only on the real IPv4 and IPv6 loopback interfaces.
    pub fn with_loopback_interfaces(mut self) -> Self {
        self.options.loopback = true;
        self
    }

    /// Opt into a level 4.0 mode 1 H.264 decoder and the same envelope
    /// for encoded H.264 input. Only use on hosts provisioned for this level.
    pub fn with_h264_level_4(mut self) -> Self {
        self.options.h264_level_4 = true;
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum AgentEvent {
    Core(Notification),
    ProducerFeedback {
        slot: MediaSlot,
        source: SourceIdentity,
        feedback: ProducerFeedback,
    },
    ChannelMessagesDropped {
        generation: u64,
        channel: u64,
        messages: u64,
        bytes: u64,
    },
    RuntimeFailed(String),
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Core(#[from] agent_core::AgentError),
    #[error("WebRTC operation failed: {0:?}")]
    Operation(agent_core::ffi::ErrorInfo),
    #[error("data send failed: {0}")]
    DataSend(agent_core::DataSendFailure),
    #[error("WebRTC RTC error: {0}")]
    Rtc(String),
    #[error("agent or media resource is closed")]
    Closed,
    #[error("WebRTC media target is not available yet")]
    NotReady,
    #[error("bounded admission queue is full")]
    Backpressure,
    #[error("independent frame-source capacity exceeded")]
    CapacityExceeded,
    #[error("unknown media slot: {0:?}")]
    UnknownSlot(MediaSlot),
    #[error("invalid media input: {0}")]
    InvalidInput(String),
}
impl Error {
    pub fn error_info(&self) -> agent_core::ffi::ErrorInfo {
        use agent_core::ffi::{ErrorCode, ErrorInfo};

        let (code, message) = match self {
            Self::Core(error) => return ErrorInfo::from(error),
            Self::Operation(info) => return info.clone(),
            Self::DataSend(failure) => return ErrorInfo::from(failure),
            Self::Closed => (ErrorCode::Closed, "Agent is closed"),
            Self::NotReady => (ErrorCode::NotReady, "Agent is not ready"),
            Self::Backpressure | Self::CapacityExceeded => {
                (ErrorCode::CapacityExceeded, "Operation capacity exceeded")
            }
            Self::UnknownSlot(_) | Self::InvalidInput(_) => {
                (ErrorCode::InvalidArgument, "Invalid operation argument")
            }
            Self::Rtc(_) => (ErrorCode::Internal, "Operation failed"),
        };
        ErrorInfo::new(code, message)
    }
}

impl From<rtc::PeerError> for Error {
    fn from(error: rtc::PeerError) -> Self {
        if error.kind == rtc::PeerErrorKind::Closed {
            Self::Closed
        } else {
            Self::Rtc(format!("{:?}: {}", error.kind, error.message))
        }
    }
}

#[derive(Default)]
struct Signal {
    // Stream suspension advances the minimum readable epoch. Close fences every epoch.
    floor: AtomicU64,
    changed: Notify,
}
impl Signal {
    fn close(&self) {
        self.floor.store(u64::MAX, Ordering::Release);
        self.changed.notify_waiters();
    }
    fn is_closed(&self) -> bool {
        self.floor.load(Ordering::Acquire) == u64::MAX
    }
    async fn wait(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.is_closed() {
                return;
            }
            changed.await;
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
pub enum StreamUpdate<T> {
    Value(T),
    Lagged { skipped: u64 },
    Closed,
}

/// Bounded observations with an explicit terminal signal even while a retained
/// application handle still owns a broadcast sender.
pub struct ObservationStream<T: Clone> {
    receiver: Mutex<Option<broadcast::Receiver<T>>>,
    closed: Arc<Signal>,
    retired: Signal,
    version: Option<VersionFloor<T>>,
}
struct VersionFloor<T> {
    get: fn(&T) -> u64,
    last: AtomicU64,
}
impl<T: Clone> ObservationStream<T> {
    fn new(receiver: broadcast::Receiver<T>, closed: Arc<Signal>) -> Self {
        Self {
            receiver: Mutex::new(Some(receiver)),
            closed,
            retired: Signal::default(),
            version: None,
        }
    }
    fn after(mut self, get: fn(&T) -> u64, version: u64) -> Self {
        self.version = Some(VersionFloor {
            get,
            last: AtomicU64::new(version),
        });
        self
    }
    fn fresh(&self, value: &T) -> bool {
        self.version.as_ref().is_none_or(|floor| {
            let version = (floor.get)(value);
            version > floor.last.fetch_max(version, Ordering::Relaxed)
        })
    }
    pub fn is_closed(&self) -> bool {
        self.closed.is_closed() || self.retired.is_closed()
    }
    pub async fn close(&self) {
        self.retired.close();
        self.receiver.lock().await.take();
    }
    /// Nonblocking observation for application loops. `None` means no update
    /// is ready (or another reader holds the stream), never terminal closure.
    pub fn try_next(&self) -> Option<StreamUpdate<T>> {
        if self.is_closed() {
            if let Ok(mut receiver) = self.receiver.try_lock() {
                receiver.take();
            }
            return Some(StreamUpdate::Closed);
        }
        let mut receiver = self.receiver.try_lock().ok()?;
        let Some(active) = receiver.as_mut() else {
            return Some(StreamUpdate::Closed);
        };
        let result = loop {
            break match active.try_recv() {
                Ok(value) if !self.fresh(&value) => continue,
                Ok(value) => Some(StreamUpdate::Value(value)),
                Err(broadcast::error::TryRecvError::Empty) => None,
                Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                    Some(StreamUpdate::Lagged { skipped })
                }
                Err(broadcast::error::TryRecvError::Closed) => {
                    self.retired.close();
                    Some(StreamUpdate::Closed)
                }
            };
        };
        if self.is_closed() {
            receiver.take();
            Some(StreamUpdate::Closed)
        } else {
            result
        }
    }

    pub async fn next(&self) -> StreamUpdate<T> {
        let mut receiver = tokio::select! {
            biased;
            _ = self.closed.wait() => return StreamUpdate::Closed,
            _ = self.retired.wait() => return StreamUpdate::Closed,
            receiver = self.receiver.lock() => receiver,
        };
        if self.is_closed() {
            receiver.take();
            return StreamUpdate::Closed;
        }
        let Some(active) = receiver.as_mut() else {
            return StreamUpdate::Closed;
        };
        loop {
            let result = tokio::select! {
                biased;
                _ = self.closed.wait() => None,
                _ = self.retired.wait() => None,
                result = active.recv() => Some(result),
            };
            if self.is_closed() {
                receiver.take();
                return StreamUpdate::Closed;
            }
            match result {
                Some(Ok(value)) if !self.fresh(&value) => continue,
                Some(Ok(value)) => return StreamUpdate::Value(value),
                Some(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                    return StreamUpdate::Lagged { skipped };
                }
                Some(Err(broadcast::error::RecvError::Closed)) | None => {
                    self.retired.close();
                    receiver.take();
                    return StreamUpdate::Closed;
                }
            }
        }
    }
}

struct AgentLease {
    close: Arc<Signal>,
    abort: Arc<Signal>,
    finished: Arc<Signal>,
}
impl Drop for AgentLease {
    fn drop(&mut self) {
        self.abort.close();
    }
}

enum Command {
    CreateProducer {
        video: Option<VideoSourceConfig>,
        response: oneshot::Sender<Result<ProducerInput, Error>>,
    },
    CreateSimulcastFixtureProducer {
        response: oneshot::Sender<Result<ProducerInput, Error>>,
    },
    InstallPipe {
        producer: ProducerInput,
        input: PublicationInput,
        target: watch::Sender<Option<InputTarget>>,
    },
    ClosePipe {
        operation: agent_core::PublicationInputOperation,
        response: oneshot::Sender<Result<(), Error>>,
    },
    CloseProducer {
        owner: u64,
        response: oneshot::Sender<Result<(), Error>>,
    },
    ProducerCaptureTime {
        owner: u64,
        identity: SourceIdentity,
        response: oneshot::Sender<Result<i64, Error>>,
    },
    SendOwnedData {
        receipt: agent_core::DataSendReceipt,
        data: Vec<u8>,
        response: oneshot::Sender<Result<(), Error>>,
    },
    Core {
        command: AgentCommand,
        response: oneshot::Sender<Result<(), Error>>,
    },
    Limits {
        control: Arc<agent_core::PublicationInputControl>,
        slot: MediaSlot,
        identity: SourceIdentity,
        limits: Vec<EncodingLimits>,
        response: oneshot::Sender<Result<Vec<EncodingState>, Error>>,
    },
    Keyframe {
        slot: MediaSlot,
        generation: u64,
        receiver: u64,
        lease: Weak<StreamLease>,
        observation: Option<agent_core::MediaObservationControl>,
        response: oneshot::Sender<Result<(), Error>>,
    },
    Disconnect {
        response: oneshot::Sender<Result<(), Error>>,
    },
    RegisterPublication {
        publication: Publication,
    },
    RegisterSubscription {
        subscription: Subscription,
    },
    ObserveAdmittedMedia {
        admission: agent_core::AdmittedMedia,
        mode: ReceiveMode,
        response: oneshot::Sender<Result<RemoteMedia, Error>>,
    },
    ObserveSubscription {
        owner: u64,
        mode: ReceiveMode,
        response: oneshot::Sender<Result<RemoteMedia, Error>>,
    },
    Resource {
        command: agent_core::ResourceCommand,
        response: oneshot::Sender<Result<agent_core::ResourceResult, Error>>,
    },
}
enum MediaCommand {
    Producer(producer::ProducerSubmission),
}

#[derive(Clone)]
pub struct Agent {
    core: Control,
    commands: mpsc::Sender<Command>,
    snapshot: watch::Receiver<Snapshot>,
    snapshot_events: broadcast::Sender<Snapshot>,
    statistics: watch::Receiver<Option<WebRtcStatistics>>,
    events: broadcast::Sender<AgentEvent>,
    lease: Arc<AgentLease>,
}

impl Agent {
    pub async fn spawn(config: Config, host: Host) -> Result<Self, Error> {
        let (agent, actor) = Self::parts(config, host, || Ok((rtc::ThreadedRuntime, ())))?;
        tokio::spawn(actor.run());
        Ok(agent)
    }

    /// The driver pumps the process-exclusive world and retains its thread-affine
    /// services until the WebRTC graph is destroyed.
    pub fn controlled<F, O>(
        config: Config,
        host: Host,
        runtime: F,
    ) -> Result<(Self, impl Future<Output = ()> + 'static), Error>
    where
        F: FnMut() -> Result<(rtc::ManagedRuntime, O), Error> + 'static,
        O: 'static,
    {
        let (agent, actor) = Self::parts(config, host, runtime)?;
        Ok((agent, actor.run()))
    }

    /// Drives the controlled peer with an encoded ladder for SFU
    /// transport tests. Ordinary publication configuration stays single-stream.
    pub fn controlled_simulcast<F, O>(
        config: Config,
        fixture: crate::VideoPublicationConfig,
        host: Host,
        runtime: F,
    ) -> Result<(Self, impl Future<Output = ()> + 'static), Error>
    where
        F: FnMut() -> Result<(rtc::ManagedRuntime, O), Error> + 'static,
        O: 'static,
    {
        let kind = producer::SourceKind::Video(VideoInput::EncodedH264);
        if config.media.video_input != VideoInput::EncodedH264
            || fixture.source.encodings.len() != 3
            || config
                .media
                .video_publications
                .iter()
                .any(|profile| profile.slot == fixture.slot)
        {
            return Err(Error::InvalidInput(
                "invalid encoded simulcast transport fixture".into(),
            ));
        }
        crate::source::WebRtcProducer::validate(kind, &fixture.source)?;
        let (agent, mut actor) = Self::parts(config, host, runtime)?;
        actor.config.media.video_publications.push(fixture);
        Ok((agent, actor.run()))
    }

    /// Simulation fixture for an applied answer with no AV1 receive slot.
    #[doc(hidden)]
    pub fn controlled_h264_receiver<F, O>(
        config: Config,
        host: Host,
        runtime: F,
    ) -> Result<(Self, impl Future<Output = ()> + 'static), Error>
    where
        F: FnMut() -> Result<(rtc::ManagedRuntime, O), Error> + 'static,
        O: 'static,
    {
        let (agent, mut actor) = Self::parts(config, host, runtime)?;
        actor.bootstrap_av1_receiver = false;
        Ok((agent, actor.run()))
    }

    fn parts<R, F, O>(
        config: Config,
        host: Host,
        runtime: F,
    ) -> Result<(Self, Actor<R, F, O>), Error>
    where
        R: rtc::SessionRuntime,
        F: FnMut() -> Result<(R, O), Error>,
    {
        config.media.validate()?;
        let core = agent_core::Agent::new(config.session.clone())?;
        let (commands, command_rx) = mpsc::channel(COMMANDS);
        let (media, media_rx) = mpsc::channel(MEDIA_COMMANDS);
        let (snapshot_tx, snapshot) = watch::channel(core.snapshot().clone());
        let (snapshot_events, _) = broadcast::channel(EVENTS);
        let (statistics_tx, statistics) = watch::channel(None);
        let (events, _) = broadcast::channel(EVENTS);
        let close = Arc::new(Signal::default());
        let abort = Arc::new(Signal::default());
        let finished = Arc::new(Signal::default());
        let core = Control::new(core);
        let agent = Self {
            core: core.clone(),
            commands: commands.clone(),
            snapshot,
            snapshot_events: snapshot_events.clone(),
            statistics,
            events: events.clone(),
            lease: Arc::new(AgentLease {
                close: close.clone(),
                abort: abort.clone(),
                finished: finished.clone(),
            }),
        };
        let actor = Actor {
            config,
            core,
            clock_origin: Instant::now(),
            peer: None,
            bootstrap_av1_receiver: true,
            peer_owner: None,
            runtime,
            host,
            commands: command_rx,
            command_tx: commands,
            media: media_rx,
            media_tx: media,
            snapshot: snapshot_tx,
            snapshot_events,
            statistics: statistics_tx,
            events,
            close,
            terminal_requested: false,
            abort,
            finished,
            leases_changed: Arc::new(Notify::new()),
            sources: BTreeMap::new(),
            publications: BTreeMap::new(),
            subscriptions: BTreeMap::new(),
            data_sends: BTreeMap::new(),
            observations: BTreeMap::new(),
            inputs: BTreeMap::new(),
            producers: BTreeMap::new(),
            next_producer: 0,
            streams: BTreeMap::new(),
            requests: BTreeMap::new(),
            timers: BTreeMap::new(),
            core_wakes: VecDeque::new(),
            close_waiters: Vec::new(),
            next_playout: None,
            next_stats: None,
        };
        Ok((agent, actor))
    }

    async fn command(&self, command: AgentCommand) -> Result<(), Error> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        let (response, result) = oneshot::channel();
        self.commands
            .send(Command::Core { command, response })
            .await
            .map_err(|_| Error::Closed)?;
        result.await.map_err(|_| Error::Closed)?
    }

    pub async fn resource(
        &self,
        command: agent_core::ResourceCommand,
    ) -> Result<agent_core::ResourceResult, Error> {
        let (response, result) = oneshot::channel();
        self.commands
            .send(Command::Resource { command, response })
            .await
            .map_err(|_| Error::Closed)?;
        result.await.map_err(|_| Error::Closed)?
    }

    pub async fn replace_desired(&self, desired: DesiredState) -> Result<(), Error> {
        self.command(AgentCommand::replace_desired(desired)).await
    }
    pub fn join(&self, room: String) -> Result<(), Error> {
        self.intent(AgentCommand::Join(room))
    }
    pub fn leave_room(&self) -> Result<(), Error> {
        self.intent(AgentCommand::LeaveRoom)
    }
    pub fn renew(&self, token: String) -> Result<(), Error> {
        self.intent(AgentCommand::RenewAuthorization(token))
    }
    fn intent(&self, command: AgentCommand) -> Result<(), Error> {
        self.core.external(|core| {
            if self.is_closed() {
                return Err(Error::Closed);
            }
            core.command(command).map_err(Error::Core)
        })
    }
    pub async fn connect(&self) -> Result<(), Error> {
        self.command(AgentCommand::Connect).await
    }
    pub async fn reconnect(&self) -> Result<(), Error> {
        self.command(AgentCommand::Reconnect).await
    }
    pub fn is_closed(&self) -> bool {
        self.lease.close.is_closed()
            || self.lease.abort.is_closed()
            || self.lease.finished.is_closed()
    }
    pub fn state(&self) -> agent_core::ffi::AgentState {
        self.core.state()
    }
    pub fn updates(
        &self,
    ) -> Result<agent_core::observer::AgentUpdates, agent_core::observer::ObserverLimit> {
        self.core.updates()
    }
    pub fn snapshot(&self) -> Snapshot {
        self.core.snapshot()
    }
    pub fn snapshots(&self) -> watch::Receiver<Snapshot> {
        self.snapshot.clone()
    }
    pub fn snapshot_events(&self) -> (Snapshot, ObservationStream<Snapshot>) {
        let receiver = self.snapshot_events.subscribe();
        let initial = self.snapshot();
        let updates = ObservationStream::new(receiver, self.lease.finished.clone())
            .after(|snapshot| snapshot.version, initial.version);
        (initial, updates)
    }
    pub fn events(&self) -> ObservationStream<AgentEvent> {
        ObservationStream::new(self.events.subscribe(), self.lease.finished.clone())
    }
    pub fn statistics(&self) -> watch::Receiver<Option<WebRtcStatistics>> {
        self.statistics.clone()
    }
    pub async fn disconnect(&self) -> Result<(), Error> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        let (response, result) = oneshot::channel();
        self.commands
            .send(Command::Disconnect { response })
            .await
            .map_err(|_| Error::Closed)?;
        result.await.map_err(|_| Error::Closed)?
    }
    pub async fn close(&self) -> Result<(), Error> {
        self.lease.close.close();
        self.lease.finished.wait().await;
        Ok(())
    }
    pub async fn abort(&self) -> Result<(), Error> {
        self.lease.abort.close();
        self.lease.finished.wait().await;
        Ok(())
    }
}

struct SourceLease {
    slot: MediaSlot,
    identity: SourceIdentity,
    closed: Arc<Signal>,
    leases_changed: Arc<Notify>,
    commands: mpsc::Sender<Command>,
}
impl Drop for SourceLease {
    fn drop(&mut self) {
        self.closed.close();
        self.leases_changed.notify_one();
    }
}
#[derive(Clone)]
struct PhysicalSource {
    inner: Arc<SourceLease>,
}
impl PhysicalSource {
    fn identity(&self) -> SourceIdentity {
        self.inner.identity.clone()
    }
    fn slot(&self) -> &MediaSlot {
        &self.inner.slot
    }
    fn is_closed(&self) -> bool {
        self.inner.closed.is_closed()
    }
    async fn set_limits(
        &self,
        limits: Vec<EncodingLimits>,
        control: Arc<agent_core::PublicationInputControl>,
    ) -> Result<Vec<EncodingState>, Error> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        if limits.len() > 3 {
            return Err(Error::InvalidInput("at most three encoding limits".into()));
        }
        let (response, result) = oneshot::channel();
        self.inner
            .commands
            .send(Command::Limits {
                control,
                slot: self.inner.slot.clone(),
                identity: self.identity(),
                limits,
                response,
            })
            .await
            .map_err(|_| Error::Closed)?;
        result.await.map_err(|_| Error::Closed)?
    }
}

struct StreamLease {
    closed: Signal,
    leases_changed: Arc<Notify>,
    receiver: Mutex<Option<broadcast::Receiver<(u64, MediaStreamUpdate)>>>,
}
impl StreamLease {
    fn close(&self) {
        self.closed.close();
        if let Ok(mut receiver) = self.receiver.try_lock() {
            receiver.take();
        }
    }
}
impl Drop for StreamLease {
    fn drop(&mut self) {
        self.leases_changed.notify_one();
    }
}

// A cancelled read drops its receiver guard before retrying concurrent close.
struct StreamRead<'a>(&'a StreamLease);

impl Drop for StreamRead<'_> {
    fn drop(&mut self) {
        if self.0.closed.is_closed() {
            self.0.close();
        }
    }
}

pub struct RemoteMedia {
    observation: Option<agent_core::MediaObservationControl>,
    slot: MediaSlot,
    generation: u64,
    receiver: u64,
    lease: Arc<StreamLease>,
    commands: mpsc::Sender<Command>,
}
impl RemoteMedia {
    pub fn source_track_id(&self) -> Option<&str> {
        self.observation
            .as_ref()?
            .target
            .as_ref()
            .map(|target| target.source.as_str())
    }

    pub fn slot(&self) -> &MediaSlot {
        &self.slot
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn receiver(&self) -> u64 {
        self.receiver
    }
    pub async fn next(&self) -> MediaStreamUpdate {
        let _read = StreamRead(&self.lease);
        let mut receiver = self.lease.receiver.lock().await;
        if self.lease.closed.is_closed() {
            receiver.take();
            return MediaStreamUpdate::Closed;
        }
        let Some(subscription) = receiver.as_mut() else {
            return MediaStreamUpdate::Closed;
        };
        loop {
            let value = tokio::select! {
                _ = self.lease.closed.wait() => None,
                result = subscription.recv() => Some(result),
            };
            // Check the cut after dequeue. A suspended or closed reader can
            // invalidate buffered frames, but not values already returned.
            let floor = self.lease.closed.floor.load(Ordering::Acquire);
            return match value {
                Some(Ok((epoch, _))) if epoch < floor && floor != u64::MAX => continue,
                Some(Ok((_, update))) if floor != u64::MAX => update,
                Some(Err(broadcast::error::RecvError::Lagged(skipped))) if floor != u64::MAX => {
                    MediaStreamUpdate::Lagged { skipped }
                }
                _ => {
                    receiver.take();
                    MediaStreamUpdate::Closed
                }
            };
        }
    }
    pub async fn close(&self) {
        self.lease.close();
        self.lease.leases_changed.notify_one();
    }
    pub async fn request_keyframe(&self) -> Result<(), Error> {
        if self.lease.closed.is_closed() {
            return Err(Error::Closed);
        }
        let (response, result) = oneshot::channel();
        self.commands
            .send(Command::Keyframe {
                slot: self.slot.clone(),
                generation: self.generation,
                receiver: self.receiver,
                lease: Arc::downgrade(&self.lease),
                observation: self.observation.clone(),
                response,
            })
            .await
            .map_err(|_| Error::Closed)?;
        result.await.map_err(|_| Error::Closed)?
    }
}

struct SourceObservation {
    lease: Weak<SourceLease>,
    identity: SourceIdentity,
    last_rates: Option<VideoRateControl>,
}
struct StreamObservation {
    epoch: u64,
    suspended: bool,
    mode: ReceiveMode,
    generation: u64,
    receiver: u64,
    sender: broadcast::Sender<(u64, MediaStreamUpdate)>,
    leases: Vec<Weak<StreamLease>>,
    dropped: u64,
    decoded_dropped: u64,
}

impl StreamObservation {
    fn new(mode: ReceiveMode, generation: u64, receiver: u64) -> Self {
        Self {
            epoch: 0,
            suspended: false,
            mode,
            generation,
            receiver,
            sender: broadcast::channel(STREAM_FRAMES).0,
            leases: Vec::new(),
            dropped: 0,
            decoded_dropped: 0,
        }
    }

    fn subscribe(&mut self, leases_changed: Arc<Notify>) -> Arc<StreamLease> {
        let lease = Arc::new(StreamLease {
            closed: Signal::default(),
            leases_changed,
            receiver: Mutex::new(Some(self.sender.subscribe())),
        });
        self.leases.push(Arc::downgrade(&lease));
        lease
    }

    fn suspend(&mut self, suspended: bool) {
        if suspended && !self.suspended {
            self.epoch = self.epoch.saturating_add(1);
            for lease in self.leases.iter().filter_map(Weak::upgrade) {
                lease.closed.floor.fetch_max(self.epoch, Ordering::Release);
            }
        }
        self.suspended = suspended;
    }

    fn send(&self, update: MediaStreamUpdate) {
        if !self.suspended {
            let _ = self.sender.send((self.epoch, update));
        }
    }
}

type Requests = BTreeMap<OperationId, crate::http_client::BoxFuture<'static, HttpEvent>>;

async fn next_response(requests: &mut Requests) -> HttpEvent {
    std::future::poll_fn(|cx| {
        for (&operation, request) in requests.iter_mut() {
            if let std::task::Poll::Ready(event) = request.as_mut().poll(cx) {
                requests.remove(&operation);
                return std::task::Poll::Ready(event);
            }
        }
        std::task::Poll::Pending
    })
    .await
}

struct Actor<R, F, O>
where
    R: rtc::SessionRuntime,
    F: FnMut() -> Result<(R, O), Error>,
{
    config: Config,
    core: Control,
    clock_origin: Instant,
    // A generation is destroyed before the factory closure (which may own the
    // controlled world's affine services). There is no closed-peer history.
    peer: Option<WebRtcPeer<R>>,
    bootstrap_av1_receiver: bool,
    peer_owner: Option<O>,
    runtime: F,
    host: Host,
    commands: mpsc::Receiver<Command>,
    command_tx: mpsc::Sender<Command>,
    media: mpsc::Receiver<MediaCommand>,
    media_tx: mpsc::Sender<MediaCommand>,
    snapshot: watch::Sender<Snapshot>,
    snapshot_events: broadcast::Sender<Snapshot>,
    statistics: watch::Sender<Option<WebRtcStatistics>>,
    events: broadcast::Sender<AgentEvent>,
    close: Arc<Signal>,
    terminal_requested: bool,
    abort: Arc<Signal>,
    finished: Arc<Signal>,
    leases_changed: Arc<Notify>,
    sources: BTreeMap<MediaSlot, SourceObservation>,
    publications: BTreeMap<u64, Weak<PublicationLease>>,
    inputs: BTreeMap<u64, RegisteredInput>,
    producers: BTreeMap<u64, ProducerIo>,
    next_producer: u64,
    subscriptions: BTreeMap<u64, Weak<SubscriptionLease>>,
    data_sends: BTreeMap<OperationId, oneshot::Sender<Result<(), Error>>>,
    observations: BTreeMap<agent_core::MediaObservationId, ObservationIo>,
    streams: BTreeMap<MediaSlot, StreamObservation>,
    requests: Requests,
    timers: BTreeMap<TimerId, Instant>,
    core_wakes: VecDeque<TimerId>,
    close_waiters: Vec<oneshot::Sender<Result<(), Error>>>,
    next_playout: Option<Instant>,
    next_stats: Option<Instant>,
}

async fn deadline(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

impl<R, F, O> Actor<R, F, O>
where
    R: rtc::SessionRuntime,
    F: FnMut() -> Result<(R, O), Error>,
{
    async fn run(mut self) {
        loop {
            if self.abort.is_closed() {
                break;
            }
            if self.close.is_closed() && !self.terminal_requested {
                self.terminal_requested = true;
                self.commands.close();
                self.media.close();
                if let Err(error) = self.core.command(AgentCommand::Disconnect) {
                    self.fail(Error::Core(error));
                    break;
                }
            }
            self.retire_dropped();
            self.drain_effects();
            self.prepare_producers();
            self.progress_publication_inputs();
            let more = self.progress_peer();
            self.drain_effects();
            let more = self.frames(false) || more;
            self.producer_feedback();
            self.progress_observations();
            self.drain_effects();
            self.publish().await;
            let woke = self.wake_core();
            if self.terminal_requested && !self.core.close_pending() && self.peer.is_none() {
                break;
            }
            let timer = self.timers.values().copied().min();
            let transport_ready = std::future::poll_fn(|cx| match self.peer.as_mut() {
                Some(peer) => peer.poll_ready(cx),
                None => std::task::Poll::Pending,
            });
            tokio::select! {
                _ = tokio::task::yield_now(), if more || woke => {},
                _ = self.abort.wait() => break,
                _ = self.close.wait(), if !self.terminal_requested => {},
                _ = self.leases_changed.notified() => {},
                _ = self.core.changed.notified() => {},
                _ = transport_ready => {},
                command = self.commands.recv(), if !self.terminal_requested => match command { Some(command) => self.command(command), None => break },
                submission = self.media.recv(), if !self.terminal_requested => if let Some(submission) = submission {
                    self.submit_media(submission);
                },
                event = next_response(&mut self.requests) => self.accept(HostEvent::Http(event)),
                _ = deadline(timer) => {
                    let now = Instant::now();
                    let due: Vec<_> = self.timers.iter().filter(|(_, at)| **at <= now).map(|(&id, _)| id).collect();
                    for timer in due { self.timers.remove(&timer); self.accept(HostEvent::Timer(TimerEvent::Fired { timer })); }
                },
                _ = deadline(self.next_playout) => {
                    self.next_playout = self.later(PLAYOUT);
                    self.frames(true);
                },
                _ = deadline(self.next_stats) => {
                    self.next_stats = self.later(STATS_INTERVAL);
                    if let Some(peer) = &mut self.peer && let Err(error) = peer.request_stats() { self.fail(Error::from(error)); }
                },
            }
        }
    }

    fn wake_core(&mut self) -> bool {
        if let Some(timer) = self.core_wakes.pop_front() {
            self.accept(HostEvent::Timer(TimerEvent::Fired { timer }));
            self.drain_effects();
            true
        } else {
            false
        }
    }

    fn timer_effect(&mut self, effect: TimerEffect) {
        let Some(effect) = effect.for_host(&mut self.core_wakes) else {
            return;
        };
        match effect {
            TimerEffect::Schedule { timer, after } => {
                if let Some(at) = self.later(after) {
                    self.timers.insert(timer, at);
                }
            }
            TimerEffect::Cancel { timer } => {
                self.timers.remove(&timer);
            }
        }
    }

    fn accept(&mut self, event: HostEvent) {
        if let HostEvent::Rtc(event) = &event {
            let (generation, kind) = match event {
                RtcEvent::OfferCreated { generation, .. } => (generation, "offer_created"),
                RtcEvent::AnswerApplied { generation, .. } => (generation, "answer_applied"),
                RtcEvent::MediaPrepared { generation, .. } => (generation, "media_prepared"),
                RtcEvent::MediaObserved { generation, .. } => (generation, "media_observed"),
                RtcEvent::BootstrapRejected { generation, .. } => {
                    (generation, "bootstrap_rejected")
                }
                RtcEvent::InitializationFailed { generation, .. } => {
                    (generation, "initialization_failed")
                }
                RtcEvent::Connected { generation } => (generation, "connected"),
                RtcEvent::Disconnected { generation } => (generation, "disconnected"),
                RtcEvent::Failed { generation, .. } => (generation, "failed"),
                RtcEvent::Closed { generation } => (generation, "closed"),
            };
            // Inputs only: a stale generation may legitimately be ignored by core.
            tracing::debug!(target: "pulsebeam_sim_recovery", ?generation, kind,
                "WebRTC core RTC input");
        }
        match self.core.handle_at(event, self.clock_origin.elapsed()) {
            Ok(false) => self.finish_disconnects(),
            Ok(true) => {}
            Err(error) => self.fail(Error::Core(error)),
        }
    }
    fn fail(&self, error: Error) {
        let _ = self
            .events
            .send(AgentEvent::RuntimeFailed(error.to_string()));
    }
    fn later(&self, after: Duration) -> Option<Instant> {
        let at = Instant::now().checked_add(after);
        if at.is_none() {
            self.fail(Error::Rtc(
                "WebRTC actor deadline exceeds the host clock range".into(),
            ));
            self.abort.close();
        }
        at
    }
    fn peer_mut(&mut self) -> Result<&mut WebRtcPeer<R>, Error> {
        self.peer.as_mut().ok_or(Error::NotReady)
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::CreateProducer { video, response } => {
                let result = self.create_producer(video);
                let _ = response.send(result);
            }
            Command::CreateSimulcastFixtureProducer { response } => {
                let result = self.create_simulcast_fixture_producer();
                let _ = response.send(result);
            }
            Command::InstallPipe {
                producer,
                input,
                target,
            } => {
                if let Err(error) = self.install_pipe(producer, input, target) {
                    self.fail(error);
                }
            }
            Command::ClosePipe {
                operation,
                response,
            } => {
                let result = self.cleanup_pipe(operation);
                let _ = response.send(result);
            }
            Command::CloseProducer { owner, response } => {
                let result = self.close_producer(owner);
                let _ = response.send(result);
            }
            Command::ProducerCaptureTime {
                owner,
                identity,
                response,
            } => {
                let result = self.producer_current(owner, &identity).and_then(|()| {
                    self.peer
                        .as_ref()
                        .ok_or(Error::Closed)?
                        .producer_capture_time_us(&identity)
                        .map_err(Into::into)
                });
                let _ = response.send(result);
            }
            Command::SendOwnedData {
                receipt,
                data,
                response,
            } => {
                match self
                    .core
                    .send_owned_data(receipt, data, self.clock_origin.elapsed())
                {
                    Ok(send) => {
                        self.data_sends.insert(send, response);
                    }
                    Err(error) => {
                        let _ = response.send(Err(error.into()));
                    }
                }
            }
            Command::Core { command, response } => {
                let _ = response.send(self.core.command(command).map_err(Error::Core));
            }
            Command::Limits {
                control,
                slot,
                identity,
                limits,
                response,
            } => {
                let result = if !self.input_submission_current(&control) {
                    Err(Error::Closed)
                } else {
                    self.peer_mut().and_then(|peer| {
                        peer.set_limits(&slot, &identity, &limits)
                            .map_err(Error::from)
                    })
                };
                let _ = response.send(result);
            }
            Command::Keyframe {
                slot,
                generation,
                receiver,
                lease,
                observation,
                response,
            } => {
                if lease.upgrade().is_none_or(|lease| lease.closed.is_closed())
                    || observation.is_some_and(|control| {
                        !matches!(
                            self.core.resource(
                                agent_core::ResourceCommand::AuthorizeMediaObservation { control },
                            ),
                            Ok(agent_core::ResourceResult::Updated)
                        )
                    })
                {
                    let _ = response.send(Err(Error::Closed));
                    return;
                }
                let result = self.peer_mut().and_then(|peer| {
                    if peer.generation.get() != generation
                        || !peer
                            .receivers
                            .get(&slot)
                            .is_some_and(|value| value.id.get() == receiver)
                    {
                        Err(Error::Closed)
                    } else {
                        peer.request_keyframe(&slot).map_err(Error::from)
                    }
                });
                let _ = response.send(result);
            }
            Command::Disconnect { response } => {
                if self.close_waiters.len() >= COMMANDS {
                    let _ = response.send(Err(Error::Backpressure));
                    return;
                }
                match self.core.disconnect() {
                    Ok(true) => self.close_waiters.push(response),
                    Ok(false) => {
                        let _ = response.send(Ok(()));
                    }
                    Err(error) => {
                        let _ = response.send(Err(Error::Core(error)));
                    }
                }
            }
            Command::RegisterPublication { publication } => {
                let owner = publication.inner.owner;
                if self.close.is_closed() || publication.is_closed() {
                    publication.inner.closed.close();
                    self.core.revoke_publication(owner);
                } else {
                    self.publications
                        .insert(owner, Arc::downgrade(&publication.inner));
                    self.leases_changed.notify_one();
                }
            }
            Command::RegisterSubscription { subscription } => {
                let owner = subscription.owner();
                if subscription.is_closed() {
                    let _ = self
                        .core
                        .resource(agent_core::ResourceCommand::Release { owner });
                } else {
                    self.subscriptions
                        .insert(owner, Arc::downgrade(&subscription.inner));
                    self.leases_changed.notify_one();
                }
            }
            Command::ObserveAdmittedMedia {
                admission,
                mode,
                response,
            } => {
                self.begin_observation(
                    agent_core::ResourceCommand::BeginAdmittedMediaObservation { admission },
                    mode,
                    response,
                );
            }
            Command::ObserveSubscription {
                owner,
                mode,
                response,
            } => {
                self.begin_observation(
                    agent_core::ResourceCommand::BeginMediaObservation { owner },
                    mode,
                    response,
                );
            }
            Command::Resource { command, response } => {
                let release = match &command {
                    agent_core::ResourceCommand::Release { owner } => Some(*owner),
                    _ => None,
                };
                let result = self.core.resource(command).map_err(Error::Core);
                if result.is_ok()
                    && let Some(lease) = release
                        .and_then(|owner| self.publications.get(&owner))
                        .and_then(Weak::upgrade)
                {
                    lease.closed.close();
                }
                if result.is_ok()
                    && let Some(lease) = release
                        .and_then(|owner| self.subscriptions.get(&owner))
                        .and_then(Weak::upgrade)
                {
                    lease.closed.close();
                }
                let _ = response.send(result);
            }
        }
    }

    fn create_source(
        &mut self,
        slot: MediaSlot,
        producer: Option<u64>,
    ) -> Result<PhysicalSource, Error> {
        if !matches!(slot, MediaSlot::LocalAudio(_) | MediaSlot::LocalVideo(_)) {
            return Err(Error::UnknownSlot(slot));
        }
        let identity = match producer {
            Some(owner) => {
                let identity = self.ensure_producer(owner)?.ok_or(Error::NotReady)?;
                self.peer_mut()?.bind_producer(&slot, &identity)?;
                identity
            }
            None => self.peer_mut()?.replace_source(&slot)?,
        };
        self.close_source_observation(&slot);
        let inner = Arc::new(SourceLease {
            slot: slot.clone(),
            identity: identity.clone(),
            closed: Arc::new(Signal::default()),
            leases_changed: self.leases_changed.clone(),
            commands: self.command_tx.clone(),
        });
        self.sources.insert(
            slot,
            SourceObservation {
                lease: Arc::downgrade(&inner),
                identity,
                last_rates: None,
            },
        );
        #[cfg(debug_assertions)]
        {
            debug_assert_eq!(
                self.peer
                    .as_ref()
                    .and_then(|peer| peer.source_identity(&inner.slot)),
                Some(inner.identity.clone()),
                "an admitted source lease must name the current WebRTC source"
            );
            debug_assert!(self.sources.get(&inner.slot).is_some_and(|source| {
                source.identity == inner.identity
                    && std::ptr::eq(source.lease.as_ptr(), Arc::as_ptr(&inner))
            }));
        }
        Ok(PhysicalSource { inner })
    }
    fn close_source_observation(&mut self, slot: &MediaSlot) {
        if let Some(source) = self.sources.remove(slot)
            && let Some(lease) = source.lease.upgrade()
        {
            lease.closed.close();
        }
    }
    fn observe(&mut self, slot: MediaSlot, mode: ReceiveMode) -> Result<RemoteMedia, Error> {
        self.retire_dropped();
        if !matches!(slot, MediaSlot::RemoteAudio(_) | MediaSlot::RemoteVideo(_)) {
            return Err(Error::UnknownSlot(slot));
        }
        if mode == ReceiveMode::EncodedAndDecoded && !matches!(slot, MediaSlot::RemoteVideo(_)) {
            return Err(Error::InvalidInput(
                "combined observation is video-only".into(),
            ));
        }
        if self
            .peer
            .as_ref()
            .is_none_or(|peer| !peer.receivers.contains_key(&slot))
        {
            return Err(
                if self.core.source_readiness(&slot) == SourceReadiness::Failed {
                    Error::Rtc("receiver preparation failed".into())
                } else {
                    Error::NotReady
                },
            );
        }
        if let Some(stream) = self.streams.get(&slot) {
            if stream.mode != mode {
                return Err(Error::InvalidInput(
                    "receiver already has a different WebRTC mode".into(),
                ));
            }
            if stream.leases.len() >= OBSERVERS {
                return Err(Error::Backpressure);
            }
        }
        let observer = self.config.decoded_video_observer.clone();
        let encoded = self.config.encoded_video_observer.clone();
        let track = self
            .peer_mut()?
            .attach(&slot, mode, observer.as_ref(), encoded.as_ref())?;
        let stream = self
            .streams
            .entry(slot.clone())
            .or_insert_with(|| StreamObservation::new(mode, track.generation, track.receiver));
        let lease = stream.subscribe(self.leases_changed.clone());
        debug_assert_eq!(stream.generation, track.generation);
        debug_assert_eq!(stream.receiver, track.receiver);
        debug_assert_eq!(stream.mode, mode);
        debug_assert!(stream.leases.len() <= OBSERVERS);
        stream.send(MediaStreamUpdate::Track { track });
        let generation = stream.generation;
        let receiver = stream.receiver;
        if mode == ReceiveMode::Decoded
            && matches!(slot, MediaSlot::RemoteAudio(_))
            && self.next_playout.is_none()
        {
            self.next_playout = self.later(PLAYOUT);
        }
        Ok(RemoteMedia {
            observation: None,
            slot,
            generation,
            receiver,
            lease,
            commands: self.command_tx.clone(),
        })
    }

    fn retire_dropped(&mut self) {
        self.retire_producers();
        self.retire_publications();
        self.retire_subscriptions();
        let dropped: Vec<_> = self
            .sources
            .iter()
            .filter(|(_, source)| source.lease.upgrade().is_none())
            .map(|(slot, source)| (slot.clone(), source.identity.clone()))
            .collect();
        for (slot, identity) in dropped {
            if let Some(peer) = &mut self.peer
                && let Err(error) = peer.close_source(&slot, &identity)
            {
                self.fail(error.into());
            }
            self.sources.remove(&slot);
        }
        for stream in self.streams.values_mut() {
            stream.leases.retain(|lease| {
                lease
                    .upgrade()
                    .is_some_and(|lease| !lease.closed.is_closed())
            });
        }
        let dropped: Vec<_> = self
            .streams
            .iter()
            .filter(|(_, stream)| stream.leases.is_empty())
            .map(|(slot, _)| slot.clone())
            .collect();
        for slot in dropped {
            self.close_stream(&slot);
        }
        if !self.streams.iter().any(|(slot, stream)| {
            matches!(slot, MediaSlot::RemoteAudio(_)) && stream.mode == ReceiveMode::Decoded
        }) {
            self.next_playout = None;
        }
    }

    fn drain_effects(&mut self) {
        while let Some(effect) = self.core.next_effect() {
            match effect {
                Effect::PublicationInput(control) => self.input_control(control),
                Effect::MediaObservation(control) => self.observation_control(control),
                Effect::Native(_) => unreachable!("WebRTC fixture received a Native effect"),
                Effect::Rtc(effect) => match effect {
                    RtcEffect::CreateOffer {
                        generation,
                        data_channels,
                    } => {
                        tracing::debug!(target: "pulsebeam_sim_recovery", ?generation,
                            "WebRTC create-offer effect started");
                        self.retire_peer();
                        tracing::debug!(target: "pulsebeam_sim_recovery", ?generation,
                            "WebRTC peer construction started after retirement");
                        let result = (self.runtime)().and_then(|(runtime, owner)| {
                            WebRtcPeer::new(
                                runtime,
                                &self.config.media,
                                generation,
                                &[],
                                &data_channels,
                                self.bootstrap_av1_receiver,
                                self.host.options,
                            )
                            .map(|peer| (peer, owner))
                            .map_err(Error::from)
                        });
                        match result {
                            Ok((peer, owner)) => {
                                tracing::debug!(target: "pulsebeam_sim_recovery", ?generation,
                                    "WebRTC peer construction completed");
                                self.peer = Some(peer);
                                self.peer_owner = Some(owner);
                                self.next_stats = self.later(STATS_INTERVAL);
                            }
                            Err(error) => {
                                tracing::warn!(?generation, error = %error, "WebRTC peer construction failed");
                                self.accept(HostEvent::Rtc(RtcEvent::Failed {
                                    generation,
                                    message: error.to_string(),
                                }));
                            }
                        }
                    }
                    RtcEffect::ApplyAnswer {
                        generation,
                        answer,
                        capabilities,
                    } => {
                        let result = self.peer_mut().and_then(|peer| {
                            if peer.generation != generation {
                                Err(Error::Closed)
                            } else {
                                peer.answer(answer, capabilities).map_err(Error::from)
                            }
                        });
                        if let Err(error) = result {
                            self.accept(HostEvent::Rtc(RtcEvent::Failed {
                                generation,
                                message: error.to_string(),
                            }));
                        }
                    }
                    RtcEffect::CreateDataChannel {
                        generation,
                        channel,
                        specification,
                    } => {
                        let result = self
                            .peer
                            .as_mut()
                            .filter(|peer| peer.generation == generation)
                            .ok_or(Error::Closed)
                            .and_then(|peer| {
                                peer.create_data_channel(channel, &specification)
                                    .map_err(Error::from)
                            });
                        if let Err(error) = result {
                            self.accept(HostEvent::DataChannel(
                                agent_core::DataChannelEvent::Prepared {
                                    generation,
                                    channel,
                                    preparation: Err(error.to_string()),
                                },
                            ));
                        }
                    }
                    RtcEffect::CloseDataChannel {
                        generation,
                        channel,
                    } => {
                        if let Some(peer) = self
                            .peer
                            .as_mut()
                            .filter(|peer| peer.generation == generation)
                            && let Err(error) = peer.close_data_channel(channel)
                        {
                            self.accept(HostEvent::DataChannel(
                                agent_core::DataChannelEvent::Prepared {
                                    generation,
                                    channel,
                                    preparation: Err(error.to_string()),
                                },
                            ));
                        }
                    }
                    RtcEffect::AllocateMedia {
                        generation,
                        operation,
                        allocations,
                    } => {
                        let event = match self
                            .peer
                            .as_mut()
                            .filter(|peer| peer.generation == generation)
                        {
                            Some(peer) => {
                                peer.allocate_media(operation, allocations, &self.config.media)
                            }
                            None => Some(HostEvent::Rtc(RtcEvent::MediaPrepared {
                                generation,
                                operation,
                                slots: Vec::new(),
                                outcome: agent_core::client_sdp::ApplyOutcome::NotApplied,
                                preparation: Err(agent_core::client_sdp::Error::CandidateState),
                            })),
                        };
                        if let Some(event) = event {
                            self.accept(event);
                        }
                    }
                    RtcEffect::ClaimBootstrapMedia {
                        generation,
                        operation,
                        reserved,
                        allocation,
                    } => {
                        let event = match self
                            .peer
                            .as_mut()
                            .filter(|peer| peer.generation == generation)
                        {
                            Some(peer) => {
                                peer.claim_bootstrap_media(operation, reserved, allocation)
                            }
                            None => HostEvent::Rtc(RtcEvent::MediaPrepared {
                                generation,
                                operation,
                                slots: Vec::new(),
                                outcome: agent_core::client_sdp::ApplyOutcome::NotApplied,
                                preparation: Err(agent_core::client_sdp::Error::CandidateState),
                            }),
                        };
                        self.accept(event);
                    }
                    RtcEffect::RetireMedia {
                        generation,
                        operation,
                        mids,
                    } => {
                        let event = match self
                            .peer
                            .as_mut()
                            .filter(|peer| peer.generation == generation)
                        {
                            Some(peer) => peer.retire_media(operation, mids),
                            None => Some(HostEvent::Rtc(RtcEvent::MediaPrepared {
                                generation,
                                operation,
                                slots: Vec::new(),
                                outcome: agent_core::client_sdp::ApplyOutcome::NotApplied,
                                preparation: Err(agent_core::client_sdp::Error::CandidateState),
                            })),
                        };
                        if let Some(event) = event {
                            self.accept(event);
                        }
                    }
                    RtcEffect::CancelMediaPreparation {
                        generation,
                        operation,
                    } => {
                        if let Some(event) = self
                            .peer
                            .as_mut()
                            .filter(|peer| peer.generation == generation)
                            .and_then(|peer| peer.cancel_media(operation))
                        {
                            self.accept(event);
                        }
                    }
                    RtcEffect::Close { generation } => {
                        if self
                            .peer
                            .as_ref()
                            .is_some_and(|peer| peer.generation == generation)
                        {
                            self.retire_peer();
                        }
                        self.accept(HostEvent::Rtc(RtcEvent::Closed { generation }));
                    }
                },
                Effect::DataChannel(effect) => {
                    let event = match self.peer.as_mut() {
                        Some(peer) => peer.send(effect),
                        None => {
                            let agent_core::DataChannelEffect::Send {
                                operation,
                                generation,
                                channel,
                                ..
                            } = effect;
                            Some(HostEvent::DataChannel(
                                agent_core::DataChannelEvent::SendFailed {
                                    operation,
                                    generation,
                                    channel,
                                    message: "WebRTC generation is closed".into(),
                                },
                            ))
                        }
                    };
                    if let Some(event) = event {
                        self.accept(event);
                    }
                }
                Effect::Http(effect) => self.http_effect(effect),
                Effect::Timer(effect) => self.timer_effect(effect),
            }
        }
    }

    fn progress_peer(&mut self) -> bool {
        let Some(peer) = &mut self.peer else {
            return false;
        };
        let generation = peer.generation;
        let progress = match peer.progress() {
            Ok(progress) => progress,
            Err(error) => {
                tracing::warn!(?generation, error = %error, "WebRTC peer progress failed");
                self.accept(HostEvent::Rtc(RtcEvent::Failed {
                    generation,
                    message: error.to_string(),
                }));
                return false;
            }
        };
        self.retire_changed_media();
        for event in progress.events {
            self.accept(event);
        }
        for observation in progress.observations {
            match observation {
                Observation::Track { slot, track } => {
                    if let Some(stream) = self.streams.get(&slot) {
                        stream.send(MediaStreamUpdate::Track { track });
                    }
                }
                Observation::TrackRemoved { slot } => {
                    self.close_stream(&slot);
                }
                Observation::Statistics(stats) => {
                    self.statistics.send_replace(Some(stats));
                }
                Observation::ChannelMessagesDropped {
                    channel,
                    messages,
                    bytes,
                } => {
                    let _ = self.events.send(AgentEvent::ChannelMessagesDropped {
                        generation: generation.get(),
                        channel: channel.get(),
                        messages,
                        bytes,
                    });
                }
            }
        }
        progress.more
    }

    fn frames(&mut self, playout: bool) -> bool {
        let mut more = false;
        let slots: Vec<_> = self.streams.keys().cloned().collect();
        for slot in slots {
            let pcm = self.streams.get(&slot).is_some_and(|stream| {
                stream.mode == ReceiveMode::Decoded && matches!(slot, MediaSlot::RemoteAudio(_))
            });
            // The 10 ms playout turn is PCM-only. Other sinks drain on the
            // ordinary ready-work turn, never twice before the actor yields.
            if pcm != playout {
                continue;
            }
            let budget = if pcm {
                1
            } else if self
                .streams
                .get(&slot)
                .is_some_and(|stream| stream.mode == ReceiveMode::EncodedAndDecoded)
            {
                COMBINED_FRAME_BUDGET
            } else {
                FRAME_BUDGET
            };
            for index in 0..budget {
                let result = self
                    .peer
                    .as_mut()
                    .ok_or(Error::Closed)
                    .and_then(|peer| peer.frame(&slot, playout).map_err(Error::from));
                match result {
                    Ok(Some(frame)) => {
                        self.report_media_drops(&slot);
                        if !pcm && index.saturating_add(1) == budget {
                            more = true;
                        }
                        if let Some(stream) = self.streams.get(&slot) {
                            stream.send(MediaStreamUpdate::Frame { frame });
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        self.fail(error);
                        self.close_stream(&slot);
                        break;
                    }
                }
            }
            self.report_media_drops(&slot);
        }
        more
    }

    fn report_media_drops(&mut self, slot: &MediaSlot) {
        let drops = self
            .peer
            .as_mut()
            .and_then(|peer| peer.dropped_frames(slot).ok());
        if let (Some(drops), Some(stream)) = (drops, self.streams.get_mut(slot))
            && drops > stream.dropped
        {
            let skipped = drops.saturating_sub(stream.dropped);
            tracing::warn!(?slot, mode = ?stream.mode, skipped, drops, "WebRTC receive sink dropped media");
            stream.dropped = drops;
            stream.send(MediaStreamUpdate::WebRtcDropped { skipped });
        }
        if self
            .streams
            .get(slot)
            .is_some_and(|stream| stream.mode == ReceiveMode::EncodedAndDecoded)
        {
            let drops = self
                .peer
                .as_mut()
                .and_then(|peer| peer.dropped_decoded_frames(slot).ok());
            if let (Some(drops), Some(stream)) = (drops, self.streams.get_mut(slot))
                && drops > stream.decoded_dropped
            {
                let skipped = drops.saturating_sub(stream.decoded_dropped);
                stream.decoded_dropped = drops;
                stream.send(MediaStreamUpdate::WebRtcDecodedDropped { skipped });
            }
        }
    }

    fn producer_feedback(&mut self) {
        let Some(peer) = &mut self.peer else {
            return;
        };
        for (slot, source) in &mut self.sources {
            if !matches!(slot, MediaSlot::LocalVideo(_))
                || self.config.media.video_input != VideoInput::EncodedH264
            {
                continue;
            }
            let Ok(feedback) = peer.feedback(slot, &source.identity) else {
                continue;
            };
            let changed = feedback.keyframe_requested
                || feedback
                    .encoding_keyframes_requested
                    .iter()
                    .any(|value| *value)
                || feedback.encoder_error.is_some()
                || feedback.rates != source.last_rates;
            source.last_rates.clone_from(&feedback.rates);
            if changed {
                for input in self.inputs.values() {
                    if input
                        .target
                        .borrow()
                        .as_ref()
                        .is_some_and(|target| target.source.identity() == source.identity)
                    {
                        if let Some(lease) = input.lease.upgrade() {
                            let _ = lease.feedback.send(feedback.clone());
                        }
                        if let Some(owner) = input.producer
                            && let Some(producer) = self.producers.get(&owner)
                        {
                            producer.feedback(&feedback);
                        }
                    }
                }
                let _ = self.events.send(AgentEvent::ProducerFeedback {
                    slot: slot.clone(),
                    source: source.identity.clone(),
                    feedback,
                });
            }
        }
    }
    fn retire_changed_media(&mut self) {
        let peer = self.peer.as_ref();
        let sources = self
            .sources
            .iter()
            .filter_map(|(slot, source)| {
                if peer.and_then(|peer| peer.source_identity(slot)) != Some(source.identity.clone())
                {
                    Some(slot.clone())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        let streams = self
            .streams
            .iter()
            .filter_map(|(slot, stream)| {
                if peer.is_none_or(|peer| {
                    peer.generation.get() != stream.generation
                        || peer
                            .receivers
                            .get(slot)
                            .is_none_or(|receiver| receiver.id.get() != stream.receiver)
                }) {
                    Some(slot.clone())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        for slot in sources {
            self.close_source_observation(&slot);
        }
        for slot in streams {
            self.close_stream(&slot);
        }
    }

    fn close_stream(&mut self, slot: &MediaSlot) {
        if let Some(stream) = self.streams.remove(slot) {
            for lease in stream.leases {
                if let Some(lease) = lease.upgrade() {
                    lease.close();
                }
            }
            if let Some(peer) = &mut self.peer
                && peer.generation.get() == stream.generation
                && peer.receivers.get(slot).is_some_and(|receiver| {
                    receiver.id.get() == stream.receiver && receiver.mode.is_some()
                })
                && let Err(error) = peer.detach(slot)
            {
                self.fail(error.into());
            }
        }
    }
    fn retire_peer(&mut self) {
        for producer in self.producers.values_mut() {
            producer.retire_target();
        }
        let slots: Vec<_> = self.sources.keys().cloned().collect();
        for slot in slots {
            self.close_source_observation(&slot);
        }
        let slots: Vec<_> = self.streams.keys().cloned().collect();
        for slot in slots {
            self.close_stream(&slot);
        }
        if let Some(mut peer) = self.peer.take() {
            match peer.shutdown() {
                Ok(events) => {
                    for event in events {
                        self.accept(event);
                    }
                }
                Err(error) => self.fail(error.into()),
            }
        }
        self.peer_owner.take();
        self.statistics.send_replace(None);
        self.next_playout = None;
        self.next_stats = None;
    }
    async fn publish(&mut self) {
        let snapshot = self.core.snapshot();
        if *self.snapshot.borrow() != snapshot {
            tracing::debug!(target: "pulsebeam_sim_recovery",
                generation = ?snapshot.generation, connection = ?snapshot.connection,
                participant = ?snapshot.participant_id, "WebRTC core snapshot changed");
            self.snapshot.send_replace(snapshot.clone());
            let _ = self.snapshot_events.send(snapshot.clone());
        }
        // A single recovery input can release an entire ordered history.
        // Give active observers a turn without growing the bounded event bus.
        let mut published = 0usize;
        while let Some(notification) = self.core.next_notification() {
            if let Notification::DataSendFinished { send, error } = &notification
                && let Some(response) = self.data_sends.remove(send)
            {
                let _ = response.send(
                    error
                        .as_ref()
                        .map_or(Ok(()), |reason| Err(Error::DataSend(reason.clone()))),
                );
            }
            let _ = self.events.send(AgentEvent::Core(notification));
            published = published.saturating_add(1);
            if published >= EVENTS / 2 {
                tokio::task::yield_now().await;
                published = 0;
            }
        }
        self.core.flush_logs();
    }
    fn finish_disconnects(&mut self) {
        for response in self.close_waiters.drain(..) {
            let _ = response.send(Ok(()));
        }
    }
    fn http_effect(&mut self, effect: HttpEffect) {
        match effect {
            HttpEffect::Cancel { operation } => {
                tracing::debug!(target: "pulsebeam_sim_recovery", ?operation,
                    "WebRTC signaling HTTP cancellation");
                if self.requests.remove(&operation).is_some() {
                    self.accept(HostEvent::Http(HttpEvent::Cancelled { operation }));
                }
            }
            HttpEffect::Request {
                operation,
                generation: _generation,
                request,
            } => {
                tracing::debug!(target: "pulsebeam_sim_recovery", ?operation, generation = ?_generation,
                    method = ?request.method, "WebRTC signaling HTTP started");
                let method = match request.method {
                    HttpMethod::Post => http::Method::POST,
                    HttpMethod::Patch => http::Method::PATCH,
                    HttpMethod::Delete => http::Method::DELETE,
                };
                let mut builder = http::Request::builder().method(method).uri(request.uri);
                for header in request.headers {
                    builder = builder.header(header.name, header.value);
                }
                let request = match builder.body(request.body) {
                    Ok(request) => request,
                    Err(error) => {
                        self.accept(HostEvent::Http(HttpEvent::Failed {
                            operation,
                            message: error.to_string(),
                        }));
                        return;
                    }
                };
                let client = self.host.http.clone();
                let exchange = async move {
                    let started = Instant::now();
                    let result = execute_signaling_http(client.as_ref(), request).await;
                    tracing::debug!(target: "pulsebeam_sim_recovery", ?operation, generation = ?_generation,
                        elapsed_ms = started.elapsed().as_millis(),
                        status = ?result.as_ref().ok().map(|response| response.status),
                        failed = result.is_err(), "WebRTC signaling HTTP completed");
                    match result {
                        Ok(response) => HttpEvent::Response {
                            operation,
                            response,
                        },
                        Err(message) => HttpEvent::Failed { operation, message },
                    }
                };
                let previous = self.requests.insert(operation, Box::pin(exchange));
                debug_assert!(previous.is_none());
            }
        }
    }
    fn shutdown(&mut self) {
        if self.finished.is_closed() {
            return;
        }
        // A foreign read can await both state and lease retirement. Wake it
        // from the actor alone, before revoking the owners of its final state.
        self.core.close_observation();
        while let Ok(command) = self.commands.try_recv() {
            if let Command::RegisterPublication { publication } = command {
                publication.inner.closed.close();
                self.core.revoke_publication(publication.inner.owner);
            }
        }
        for (_, response) in std::mem::take(&mut self.data_sends) {
            let _ = response.send(Err(Error::Closed));
        }
        self.close_subscription_handles();
        for producer in self.producers.values() {
            if let Some(lease) = producer.lease.upgrade() {
                lease.closed.close();
            }
        }
        self.producers.clear();
        for (&owner, weak) in &self.publications {
            if let Some(lease) = weak.upgrade() {
                lease.closed.close();
                self.core.revoke_publication(owner);
            }
        }
        for input in self.inputs.values() {
            if let Some(lease) = input.lease.upgrade() {
                lease.closed.close();
            }
            input.target.send_replace(None);
        }
        self.inputs.clear();
        self.publications.clear();
        self.requests.clear();
        self.timers.clear();
        self.core_wakes.clear();
        self.retire_peer();
        for waiter in self.close_waiters.drain(..) {
            let _ = waiter.send(Err(Error::Closed));
        }
        self.finished.close();
    }
}
impl<R, F, O> Drop for Actor<R, F, O>
where
    R: rtc::SessionRuntime,
    F: FnMut() -> Result<(R, O), Error>,
{
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn execute_signaling_http(
    client: &dyn AsyncHttpClient,
    request: http::Request<Vec<u8>>,
) -> Result<agent_core::HttpResponse, String> {
    let response = tokio::time::timeout(SIGNALING_HTTP_TIMEOUT, client.execute(request))
        .await
        .map_err(|_| "signaling HTTP request timed out".to_string())?
        .map_err(|error| error.to_string())?;
    Ok(agent_core::HttpResponse {
        effective_uri: response
            .extensions()
            .get::<crate::http_client::EffectiveUri>()
            .map(|uri| uri.0.clone()),
        status: response.status().as_u16(),
        headers: response
            .headers()
            .iter()
            .filter(|(name, _)| {
                agent_core::HttpResponse::SIGNALING_HEADERS.contains(&name.as_str())
            })
            .filter_map(|(name, value)| {
                value.to_str().ok().map(|value| HttpHeader {
                    name: name.as_str().to_string(),
                    value: value.to_string(),
                })
            })
            .collect(),
        body: response.into_body(),
    })
}
