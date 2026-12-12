//! Shared application actor. Runtime selection changes services, not RTC/media policy.
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use agent_core::{
    AgentCommand, DesiredState, Effect, HostEvent, HttpEffect, HttpEvent, HttpHeader, HttpMethod,
    MediaSlot, Notification, OperationId, RtcEffect, RtcEvent, Snapshot, SourceReadiness,
    TimerEffect, TimerEvent, TimerId, TopicSend,
};
use pulsebeam_core::net::AsyncHttpClient;
use pulsebeam_webrtc_sys as rtc;
use tokio::sync::{Mutex, Notify, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::native_media::*;
use crate::native_peer::{NativePeer, Observation};

mod catalog;
pub use catalog::Watch;
mod control;
use control::{Control, PublicationControl};
mod data;
use data::DataIo;
pub(crate) use data::MediaCollection;
pub use data::{
    DataPublication, DataReceiver, LocalDataTrack, Participant, RemoteDataTrack, RoomRef,
};
mod producer;
pub use producer::ProducerInput;
use producer::ProducerIo;
mod publication;
use publication::{InputTarget, PublicationInput, PublicationLease, RegisteredInput};
pub use publication::{Pipe, Publication, PublicationUpdates};
pub(crate) mod frames;
#[cfg(all(feature = "transport-conformance", target_os = "linux"))]
mod lite;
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
// draining the next native batch. Combined mode has two independent counters.
// Queue memory limits remain unchanged.
const FRAME_BUDGET: usize = STREAM_FRAMES - 1;
const COMBINED_FRAME_BUDGET: usize = STREAM_FRAMES - 2;
const PLAYOUT: Duration = Duration::from_millis(10);
const STATS_INTERVAL: Duration = Duration::from_millis(200);
// Bound the host I/O future, including connect, headers and body. A timeout is
// an ordinary HTTP failure for core's existing cancellation/retry policy.
const SIGNALING_HTTP_TIMEOUT: Duration = Duration::from_secs(10);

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

/// HTTP services shared by production and managed actors.
/// Requests use a ten-second actor-clock deadline. Expiry drops the host I/O
/// future and reports an ordinary HTTP failure to core's existing retry policy.
pub struct Host {
    http: Arc<dyn AsyncHttpClient>,
}
impl Host {
    pub fn new(http: Box<dyn AsyncHttpClient>) -> Self {
        Self {
            http: Arc::from(http),
        }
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
    #[error("SDK operation failed: {0:?}")]
    Operation(agent_core::ffi::ErrorInfo),
    #[error("data send failed: {0}")]
    DataSend(agent_core::DataSendFailure),
    #[error("native RTC error: {0}")]
    Rtc(String),
    #[error("agent or media resource is closed")]
    Closed,
    #[error("native media target is not available yet")]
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
    closed: AtomicBool,
    changed: Notify,
}
impl Signal {
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.changed.notify_waiters();
    }
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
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
    #[cfg(feature = "sim")]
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
        options: Option<agent_core::ffi::DataSendOptions>,
        response: oneshot::Sender<Result<(), Error>>,
    },
    #[cfg(test)]
    SendData {
        spec: agent_core::TrackSpec,
        data: Vec<u8>,
        response: oneshot::Sender<Result<(), Error>>,
    },
    RegisterDataReceiver {
        receiver: DataReceiver,
    },
    ReadData {
        owner: u64,
        response: oneshot::Sender<Result<agent_core::DataUpdate, Error>>,
    },
    #[cfg(test)]
    ForeignDesired {
        desired: agent_core::ffi::DesiredState,
        response: oneshot::Sender<Result<(), agent_core::ffi::AgentError>>,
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
    #[cfg(test)]
    CaptureTime {
        slot: MediaSlot,
        identity: SourceIdentity,
        response: oneshot::Sender<Result<i64, Error>>,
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
    #[cfg(test)]
    Publication {
        spec: agent_core::TrackSpec,
        response: oneshot::Sender<Result<Publication, Error>>,
    },
    RegisterPublication {
        publication: Publication,
    },
    RegisterSubscription {
        subscription: Subscription,
    },
    #[cfg(test)]
    VideoSubscription {
        selector: agent_core::TrackSelector,
        observation: agent_core::VideoObservation,
        response: oneshot::Sender<Result<Subscription, Error>>,
    },
    #[cfg(test)]
    AudioSubscription {
        selector: agent_core::TrackSelector,
        response: oneshot::Sender<Result<Subscription, Error>>,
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
    #[cfg(test)]
    PublicationInput {
        owner: u64,
        response: oneshot::Sender<Result<PublicationInput, Error>>,
    },
    Resource {
        command: agent_core::ResourceCommand,
        response: oneshot::Sender<Result<agent_core::ResourceResult, Error>>,
    },
}
enum MediaCommand {
    #[cfg(test)]
    Publication(Submission),
    Producer(producer::ProducerSubmission),
}

#[cfg(test)]
struct Submission {
    control: Arc<agent_core::PublicationInputControl>,
    slot: MediaSlot,
    identity: SourceIdentity,
    frame: InputFrame,
    response: oneshot::Sender<Result<(), Error>>,
}

#[derive(Clone)]
pub struct Agent {
    core: Control,
    commands: mpsc::Sender<Command>,
    snapshot: watch::Receiver<Snapshot>,
    snapshot_events: broadcast::Sender<Snapshot>,
    statistics: watch::Receiver<Option<NativeStatistics>>,
    events: broadcast::Sender<AgentEvent>,
    lease: Arc<AgentLease>,
}

impl Agent {
    pub async fn spawn(config: Config, host: Host) -> Result<Self, Error> {
        let (agent, actor) = Self::parts(config, host, || Ok((rtc::ThreadedRuntime, ())))?;
        tokio::spawn(actor.run());
        Ok(agent)
    }

    pub(crate) fn spawn_on_handle(
        config: Config,
        host: Host,
        handle: &tokio::runtime::Handle,
    ) -> Result<Self, Error> {
        let (agent, actor) = Self::parts(config, host, || Ok((rtc::ThreadedRuntime, ())))?;
        handle.spawn(actor.run());
        Ok(agent)
    }

    /// The caller launches and drives this non-Send future on its controlled
    /// world's OS thread. Native pumping, packet delivery and virtual deadlines
    /// belong to that world's existing outer driver, not a second RTC backend.
    pub fn managed<F>(
        config: Config,
        host: Host,
        mut runtime: F,
    ) -> Result<(Self, impl Future<Output = ()> + 'static), Error>
    where
        F: FnMut() -> Result<rtc::ManagedRuntime, Error> + 'static,
    {
        Self::managed_with_services(config, host, move || runtime().map(|runtime| (runtime, ())))
    }

    /// Retain external runtime services until their native graph has been
    /// destroyed. The owner may be thread-affine, like the managed runtime.
    /// Neither a reconnect nor constructor failure retains a retired owner.
    pub fn managed_with_services<F, O>(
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

    /// Drives the existing managed peer with an encoded ladder for SFU
    /// transport tests. Ordinary publication configuration stays single-stream.
    #[cfg(feature = "sim")]
    pub fn managed_with_simulcast_fixture<F, O>(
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
        crate::native_source::NativeProducer::validate(kind, &fixture.source)?;
        let (agent, mut actor) = Self::parts(config, host, runtime)?;
        actor.config.media.video_publications.push(fixture);
        Ok((agent, actor.run()))
    }

    /// Simulation fixture for an applied answer with no AV1 receive slot.
    #[cfg(feature = "sim")]
    #[doc(hidden)]
    pub fn managed_h264_receiver_fixture<F, O>(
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
        Self::parts_with_core(config, host, runtime, agent_core::Agent::new)
    }

    fn parts_with_core<R, F, O>(
        config: Config,
        host: Host,
        runtime: F,
        core: fn(agent_core::AgentConfig) -> Result<agent_core::Agent, agent_core::AgentError>,
    ) -> Result<(Self, Actor<R, F, O>), Error>
    where
        R: rtc::SessionRuntime,
        F: FnMut() -> Result<(R, O), Error>,
    {
        config.media.validate()?;
        let core = core(config.session.clone())?;
        let (commands, command_rx) = mpsc::channel(COMMANDS);
        let (media, media_rx) = mpsc::channel(MEDIA_COMMANDS);
        let (snapshot_tx, snapshot) = watch::channel(core.snapshot().clone());
        let (snapshot_events, _) = broadcast::channel(EVENTS);
        let (statistics_tx, statistics) = watch::channel(None);
        let (events, _) = broadcast::channel(EVENTS);
        let close = Arc::new(Signal::default());
        let abort = Arc::new(Signal::default());
        let finished = Arc::new(Signal::default());
        let (http_tx, http_rx) = mpsc::channel(COMMANDS);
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
            next_clock_probe: Duration::ZERO,
            peer: None,
            #[cfg(all(feature = "transport-conformance", target_os = "linux"))]
            lite: None,
            bootstrap_av1_receiver: true,
            peer_owner: None,
            runtime,
            http: host.http,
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
            data_receivers: BTreeMap::new(),
            data_sends: BTreeMap::new(),
            observations: BTreeMap::new(),
            inputs: BTreeMap::new(),
            producers: BTreeMap::new(),
            next_producer: 0,
            streams: BTreeMap::new(),
            http_tasks: BTreeMap::new(),
            http_tx,
            http_rx,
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
    // Foreign callers submit complete states without revisions. Assign them in
    // the shared core's control order, including close and Rust-originated commands.
    #[cfg(test)]
    pub(crate) async fn replace_foreign_desired(
        &self,
        desired: agent_core::ffi::DesiredState,
    ) -> Result<(), agent_core::ffi::AgentError> {
        let closed = || agent_core::ffi::AgentError {
            code: agent_core::ffi::AgentOperationErrorCode::Closed,
            message: "agent is closed".into(),
        };
        let (response, result) = oneshot::channel();
        self.commands
            .send(Command::ForeignDesired { desired, response })
            .await
            .map_err(|_| closed())?;
        result.await.map_err(|_| closed())?
    }

    #[cfg(test)]
    async fn video_subscription(
        &self,
        selector: agent_core::TrackSelector,
        observation: agent_core::VideoObservation,
    ) -> Result<Subscription, Error> {
        let (response, result) = oneshot::channel();
        self.commands
            .send(Command::VideoSubscription {
                selector,
                observation,
                response,
            })
            .await
            .map_err(|_| Error::Closed)?;
        result.await.map_err(|_| Error::Closed)?
    }

    #[cfg(test)]
    async fn audio_subscription(
        &self,
        selector: agent_core::TrackSelector,
    ) -> Result<Subscription, Error> {
        let (response, result) = oneshot::channel();
        self.commands
            .send(Command::AudioSubscription { selector, response })
            .await
            .map_err(|_| Error::Closed)?;
        result.await.map_err(|_| Error::Closed)?
    }

    #[cfg(test)]
    async fn publication(&self, spec: agent_core::TrackSpec) -> Result<Publication, Error> {
        let (response, result) = oneshot::channel();
        self.commands
            .send(Command::Publication { spec, response })
            .await
            .map_err(|_| Error::Closed)?;
        result.await.map_err(|_| Error::Closed)?
    }

    #[cfg(feature = "sim")]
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
        self.command(AgentCommand::ReplaceDesired(desired)).await
    }
    pub async fn renew_authorization(&self, token: String) -> Result<(), Error> {
        self.command(AgentCommand::RenewAuthorization(token)).await
    }
    pub async fn send_topic(&self, send: TopicSend) -> Result<(), Error> {
        self.command(AgentCommand::SendTopic(send)).await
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
    pub fn statistics(&self) -> watch::Receiver<Option<NativeStatistics>> {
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
        self.core.close_observation();
        self.lease.finished.wait().await;
        Ok(())
    }
    pub async fn abort(&self) -> Result<(), Error> {
        self.lease.abort.close();
        self.core.close_observation();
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
    #[cfg(test)]
    media: mpsc::Sender<MediaCommand>,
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
    #[cfg(test)]
    async fn submit(
        &self,
        frame: InputFrame,
        control: Arc<agent_core::PublicationInputControl>,
    ) -> Result<(), Error> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        producer::validate_frame(&frame)?;
        let (response, result) = oneshot::channel();
        self.inner
            .media
            .try_send(MediaCommand::Publication(Submission {
                control,
                slot: self.inner.slot.clone(),
                identity: self.identity(),
                frame,
                response,
            }))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => Error::Backpressure,
                mpsc::error::TrySendError::Closed(_) => Error::Closed,
            })?;
        result.await.map_err(|_| Error::Closed)?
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
    /// Read the owning graph's actual native capture clock. Anchor a relative
    /// video timeline here once, then add its strictly increasing capture offsets.
    /// Replaced or retired source handles cannot read a newer graph's clock.
    #[cfg(test)]
    async fn capture_time_us(&self) -> Result<i64, Error> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        let (response, result) = oneshot::channel();
        self.inner
            .commands
            .send(Command::CaptureTime {
                slot: self.inner.slot.clone(),
                identity: self.identity(),
                response,
            })
            .await
            .map_err(|_| Error::Closed)?;
        result.await.map_err(|_| Error::Closed)?
    }
}

struct StreamLease {
    closed: Arc<Signal>,
    leases_changed: Arc<Notify>,
    receiver: Mutex<Option<broadcast::Receiver<MediaStreamUpdate>>>,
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
        let value = tokio::select! {
            _ = self.lease.closed.wait() => None,
            result = subscription.recv() => Some(result),
        };
        // Closing an observation invalidates buffered values and stops holding
        // the shared stream's queue open. Returned values remain owned.
        let value = match value {
            Some(value) if !self.lease.closed.is_closed() => value,
            _ => {
                receiver.take();
                return MediaStreamUpdate::Closed;
            }
        };
        match value {
            Ok(value) => value,
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                MediaStreamUpdate::Lagged { skipped }
            }
            Err(broadcast::error::RecvError::Closed) => MediaStreamUpdate::Closed,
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
    mode: ReceiveMode,
    generation: u64,
    receiver: u64,
    sender: broadcast::Sender<MediaStreamUpdate>,
    leases: Vec<Weak<StreamLease>>,
    native_dropped: u64,
    native_decoded_dropped: u64,
}
struct HttpCompletion {
    operation: OperationId,
    result: Result<agent_core::HttpResponse, String>,
}

struct Actor<R, F, O>
where
    R: rtc::SessionRuntime,
    F: FnMut() -> Result<(R, O), Error>,
{
    config: Config,
    core: Control,
    clock_origin: Instant,
    next_clock_probe: Duration,
    // A generation is destroyed before the factory closure (which may own the
    // controlled world's affine services). There is no closed-peer history.
    peer: Option<NativePeer<R>>,
    #[cfg(all(feature = "transport-conformance", target_os = "linux"))]
    lite: Option<lite::Executor>,
    bootstrap_av1_receiver: bool,
    peer_owner: Option<O>,
    runtime: F,
    http: Arc<dyn AsyncHttpClient>,
    commands: mpsc::Receiver<Command>,
    command_tx: mpsc::Sender<Command>,
    media: mpsc::Receiver<MediaCommand>,
    media_tx: mpsc::Sender<MediaCommand>,
    snapshot: watch::Sender<Snapshot>,
    snapshot_events: broadcast::Sender<Snapshot>,
    statistics: watch::Sender<Option<NativeStatistics>>,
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
    data_receivers: BTreeMap<u64, DataIo>,
    data_sends: BTreeMap<OperationId, oneshot::Sender<Result<(), Error>>>,
    observations: BTreeMap<agent_core::MediaObservationId, ObservationIo>,
    streams: BTreeMap<MediaSlot, StreamObservation>,
    http_tasks: BTreeMap<OperationId, JoinHandle<()>>,
    http_tx: mpsc::Sender<HttpCompletion>,
    http_rx: mpsc::Receiver<HttpCompletion>,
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
            #[cfg(all(feature = "transport-conformance", target_os = "linux"))]
            let more = self.progress_lite() || more;
            self.drain_effects();
            self.progress_observations();
            self.progress_data_reads();
            self.drain_effects();
            self.publish().await;
            let woke = self.wake_core();
            if self.terminal_requested
                && self.core.snapshot().connection == agent_core::ConnectionState::Disconnected
                && self.peer.is_none()
            {
                break;
            }
            let timer = self.timers.values().copied().min();
            let transport_ready = std::future::poll_fn(|cx| match self.peer.as_mut() {
                Some(peer) => peer.poll_ready(cx),
                None => std::task::Poll::Pending,
            });
            #[cfg(all(feature = "transport-conformance", target_os = "linux"))]
            let transport_ready = async {
                if let Some(lite) = self.lite.as_mut() {
                    lite.wait().await
                } else {
                    transport_ready.await;
                    None
                }
            };
            tokio::select! {
                _ = tokio::task::yield_now(), if more || woke => {},
                _ = self.abort.wait() => break,
                _ = self.close.wait(), if !self.terminal_requested => {},
                _ = self.leases_changed.notified() => {},
                _ = self.core.changed.notified() => {},
                _wake = transport_ready => {
                    #[cfg(all(feature = "transport-conformance", target_os = "linux"))]
                    if let Some(event) = _wake {
                        self.accept(HostEvent::Lite(event));
                    }
                },
                command = self.commands.recv(), if !self.terminal_requested => match command { Some(command) => self.command(command), None => break },
                submission = self.media.recv(), if !self.terminal_requested => if let Some(submission) = submission {
                    self.submit_media(submission);
                },
                completion = self.http_rx.recv() => if let Some(completion) = completion {
                    self.http_tasks.remove(&completion.operation);
                    self.accept(HostEvent::Http(match completion.result {
                        Ok(response) => HttpEvent::Response { operation: completion.operation, response },
                        Err(message) => HttpEvent::Failed { operation: completion.operation, message },
                    }));
                },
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
        self.shutdown();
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
        match effect {
            TimerEffect::Schedule { timer, after } if after.is_zero() => {
                if !self.core_wakes.contains(&timer) {
                    self.core_wakes.push_back(timer);
                }
            }
            TimerEffect::Schedule { timer, after } => {
                if let Some(at) = self.later(after) {
                    self.timers.insert(timer, at);
                }
            }
            TimerEffect::Cancel { timer } => {
                self.core_wakes.retain(|id| *id != timer);
                self.timers.remove(&timer);
            }
        }
    }

    fn accept(&mut self, event: HostEvent) {
        if let HostEvent::DataChannel(agent_core::DataChannelEvent::Message {
            generation,
            channel,
            binary: true,
            payload,
        }) = &event
            && payload.first() == Some(&0x32)
            && self.core.external(|core| {
                core.try_native_clock_frame(*generation, *channel, payload, || {
                    self.peer.as_ref()?.clock_evidence_nanos()
                })
            })
        {
            return;
        }
        #[cfg(feature = "sim")]
        if let HostEvent::Rtc(event) = &event {
            let (generation, kind) = match event {
                RtcEvent::OfferCreated { generation, .. } => (generation, "offer_created"),
                RtcEvent::AnswerApplied { generation } => (generation, "answer_applied"),
                RtcEvent::MediaPrepared { generation, .. } => (generation, "media_prepared"),
                RtcEvent::MediaObserved { generation, .. } => (generation, "media_observed"),
                RtcEvent::BootstrapMediaPrepared { generation, .. } => {
                    (generation, "bootstrap_media_prepared")
                }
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
                "native core RTC input");
        }
        if let Err(error) = self.core.handle_at(event, self.clock_origin.elapsed()) {
            self.fail(Error::Core(error));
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
                "native actor deadline exceeds the host clock range".into(),
            ));
            self.abort.close();
        }
        at
    }
    fn peer_mut(&mut self) -> Result<&mut NativePeer<R>, Error> {
        self.peer.as_mut().ok_or(Error::NotReady)
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::CreateProducer { video, response } => {
                let result = self.create_producer(video);
                let _ = response.send(result);
            }
            #[cfg(feature = "sim")]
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
                options,
                response,
            } => {
                match self
                    .core
                    .send_owned_data(receipt, data, options, self.clock_origin.elapsed())
                {
                    Ok(send) => {
                        self.data_sends.insert(send, response);
                    }
                    Err(error) => {
                        let _ = response.send(Err(error.into()));
                    }
                }
            }
            #[cfg(test)]
            Command::SendData {
                spec,
                data,
                response,
            } => match self.core.send_data(spec, data) {
                Ok(send) => {
                    self.data_sends.insert(send, response);
                }
                Err(error) => {
                    let _ = response.send(Err(error.into()));
                }
            },
            Command::RegisterDataReceiver { receiver } => self.register_data_receiver(receiver),
            Command::ReadData { owner, response } => self.read_data(owner, response),
            #[cfg(test)]
            Command::ForeignDesired { desired, response } => {
                let result = self.core.external(|core| {
                    core.snapshot()
                        .desired_revision
                        .checked_add(1)
                        .ok_or_else(|| agent_core::ffi::AgentError {
                            code: agent_core::ffi::AgentOperationErrorCode::InvalidDesiredState,
                            message: "desired revision space exhausted".into(),
                        })
                        .and_then(|revision| desired.into_core(revision))
                        .and_then(|desired| {
                            core.command(AgentCommand::ReplaceDesired(desired))
                                .map_err(Into::into)
                        })
                });
                let _ = response.send(result);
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
            #[cfg(test)]
            Command::CaptureTime {
                slot,
                identity,
                response,
            } => {
                let result = self
                    .peer_mut()
                    .and_then(|peer| peer.capture_time_us(&slot, &identity).map_err(Error::from));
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
                match self.core.command(AgentCommand::Disconnect) {
                    Ok(()) => self.close_waiters.push(response),
                    Err(error) => {
                        let _ = response.send(Err(Error::Core(error)));
                    }
                }
            }
            #[cfg(test)]
            Command::Publication { spec, response } => {
                if !response.is_closed() {
                    let result = self.claim_publication(spec);
                    let _ = response.send(result);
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
            #[cfg(test)]
            Command::VideoSubscription {
                selector,
                observation,
                response,
            } => {
                if !response.is_closed() {
                    let result = self.claim_subscription(selector, observation);
                    let _ = response.send(result);
                }
            }
            #[cfg(test)]
            Command::AudioSubscription { selector, response } => {
                if !response.is_closed() {
                    let result = self.claim_audio_subscription(selector);
                    let _ = response.send(result);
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
            #[cfg(test)]
            Command::PublicationInput { owner, response } => {
                if !response.is_closed() {
                    let result = self.register_input(owner);
                    let _ = response.send(result);
                }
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
            #[cfg(test)]
            media: self.media_tx.clone(),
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
                "an admitted source lease must name the current native source"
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
                    "receiver already has a different native mode".into(),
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
        let stream = self.streams.entry(slot.clone()).or_insert_with(|| {
            let (sender, _) = broadcast::channel(STREAM_FRAMES);
            StreamObservation {
                mode,
                generation: track.generation,
                receiver: track.receiver,
                sender,
                leases: Vec::new(),
                native_dropped: 0,
                native_decoded_dropped: 0,
            }
        });
        let receiver = stream.sender.subscribe();
        let lease = Arc::new(StreamLease {
            closed: Arc::new(Signal::default()),
            leases_changed: self.leases_changed.clone(),
            receiver: Mutex::new(Some(receiver)),
        });
        stream.leases.push(Arc::downgrade(&lease));
        debug_assert_eq!(stream.generation, track.generation);
        debug_assert_eq!(stream.receiver, track.receiver);
        debug_assert_eq!(stream.mode, mode);
        debug_assert!(stream.leases.len() <= OBSERVERS);
        let _ = stream.sender.send(MediaStreamUpdate::Track { track });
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
        self.retire_data_receivers();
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
                Effect::Quic(_) => tracing::error!("native RTC host received a QUIC effect"),
                Effect::Lite(_effect) => {
                    #[cfg(all(feature = "transport-conformance", target_os = "linux"))]
                    if self.lite.is_some() {
                        self.lite_effect(_effect);
                        continue;
                    }
                    tracing::error!("native RTC host received a Lite effect");
                }
                Effect::Rtc(effect) => match effect {
                    RtcEffect::CreateOffer {
                        generation,
                        data_channels,
                    } => {
                        #[cfg(feature = "sim")]
                        tracing::debug!(target: "pulsebeam_sim_recovery", ?generation,
                            "native create-offer effect started");
                        self.retire_peer();
                        #[cfg(feature = "sim")]
                        tracing::debug!(target: "pulsebeam_sim_recovery", ?generation,
                            "native peer construction started after retirement");
                        let result = (self.runtime)().and_then(|(runtime, owner)| {
                            NativePeer::new(
                                runtime,
                                &self.config.media,
                                generation,
                                &[],
                                &data_channels,
                                self.bootstrap_av1_receiver,
                            )
                            .map(|peer| (peer, owner))
                            .map_err(Error::from)
                        });
                        match result {
                            Ok((peer, owner)) => {
                                #[cfg(feature = "sim")]
                                tracing::debug!(target: "pulsebeam_sim_recovery", ?generation,
                                    "native peer construction completed");
                                self.peer = Some(peer);
                                self.peer_owner = Some(owner);
                                self.next_stats = self.later(STATS_INTERVAL);
                            }
                            Err(error) => {
                                #[cfg(feature = "sim")]
                                tracing::warn!(?generation, error = %error, "native peer construction failed");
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
                    RtcEffect::PrepareMedia {
                        generation,
                        operation,
                        requests,
                    } => {
                        let event = match self
                            .peer
                            .as_mut()
                            .filter(|peer| peer.generation == generation)
                        {
                            Some(peer) => peer.prepare_media(operation, requests),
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
                        // Settle old disconnects at retirement, before a newer join's offer.
                        if self.peer.is_none()
                            && self.core.snapshot().connection
                                != agent_core::ConnectionState::Closing
                        {
                            self.finish_disconnects();
                        }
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
                                    message: "native generation is closed".into(),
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
        let now = self.clock_origin.elapsed();
        if now >= self.next_clock_probe {
            self.next_clock_probe = now.saturating_add(Duration::from_secs(1));
            if peer.has_clock_evidence() {
                self.core.external(|core| core.native_clock_probe(now));
            }
        }
        let progress = match peer.progress() {
            Ok(progress) => progress,
            Err(error) => {
                #[cfg(feature = "sim")]
                tracing::warn!(?generation, error = %error, "native peer progress failed");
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
                        let _ = stream.sender.send(MediaStreamUpdate::Track { track });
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
        let more_frames = self.frames(false);
        self.producer_feedback();
        progress.more || more_frames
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
                            let _ = stream.sender.send(MediaStreamUpdate::Frame { frame });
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
            && drops > stream.native_dropped
        {
            let skipped = drops.saturating_sub(stream.native_dropped);
            tracing::warn!(?slot, mode = ?stream.mode, skipped, drops, "native receive sink dropped media");
            stream.native_dropped = drops;
            let _ = stream
                .sender
                .send(MediaStreamUpdate::NativeDropped { skipped });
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
                && drops > stream.native_decoded_dropped
            {
                let skipped = drops.saturating_sub(stream.native_decoded_dropped);
                stream.native_decoded_dropped = drops;
                let _ = stream
                    .sender
                    .send(MediaStreamUpdate::NativeDecodedDropped { skipped });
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
            #[cfg(feature = "sim")]
            tracing::debug!(target: "pulsebeam_sim_recovery",
                generation = ?snapshot.generation, connection = ?snapshot.connection,
                participant = ?snapshot.participant_id, "native core snapshot changed");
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
        if snapshot.connection == agent_core::ConnectionState::Disconnected && self.peer.is_none() {
            self.finish_disconnects();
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
                #[cfg(feature = "sim")]
                tracing::debug!(target: "pulsebeam_sim_recovery", ?operation,
                    "native signaling HTTP cancellation");
                if let Some(task) = self.http_tasks.remove(&operation) {
                    task.abort();
                }
            }
            HttpEffect::Request {
                operation,
                generation: _generation,
                request,
            } => {
                #[cfg(feature = "sim")]
                tracing::debug!(target: "pulsebeam_sim_recovery", ?operation, generation = ?_generation,
                    method = ?request.method, "native signaling HTTP started");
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
                let client = self.http.clone();
                let completions = self.http_tx.clone();
                let task = tokio::spawn(async move {
                    #[cfg(feature = "sim")]
                    let started = Instant::now();
                    let result = execute_signaling_http(client.as_ref(), request).await;
                    #[cfg(feature = "sim")]
                    tracing::debug!(target: "pulsebeam_sim_recovery", ?operation, generation = ?_generation,
                        elapsed_ms = started.elapsed().as_millis(),
                        status = ?result.as_ref().ok().map(|response| response.status),
                        failed = result.is_err(), "native signaling HTTP completed");
                    let _ = completions.send(HttpCompletion { operation, result }).await;
                });
                if let Some(old) = self.http_tasks.insert(operation, task) {
                    old.abort();
                }
            }
        }
    }
    fn shutdown(&mut self) {
        while let Ok(command) = self.commands.try_recv() {
            if let Command::RegisterPublication { publication } = command {
                publication.inner.closed.close();
                self.core.revoke_publication(publication.inner.owner);
            }
        }
        self.data_receivers.clear();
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
        for (_, task) in std::mem::take(&mut self.http_tasks) {
            task.abort();
        }
        self.timers.clear();
        self.core_wakes.clear();
        #[cfg(all(feature = "transport-conformance", target_os = "linux"))]
        drop(self.lite.take());
        self.retire_peer();
        for waiter in self.close_waiters.drain(..) {
            let _ = waiter.send(Err(Error::Closed));
        }
        self.core.close_observation();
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
            .get::<pulsebeam_core::net::EffectiveUri>()
            .map(|uri| uri.0.clone()),
        status: response.status().as_u16(),
        headers: response
            .headers()
            .iter()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_info_preserves_core_codes_and_redacts_native_details() {
        use agent_core::ffi::ErrorCode;

        let cases = [
            (Error::Closed, ErrorCode::Closed, "Agent is closed"),
            (Error::NotReady, ErrorCode::NotReady, "Agent is not ready"),
            (
                Error::Backpressure,
                ErrorCode::CapacityExceeded,
                "Operation capacity exceeded",
            ),
            (
                Error::CapacityExceeded,
                ErrorCode::CapacityExceeded,
                "Operation capacity exceeded",
            ),
            (
                Error::UnknownSlot(MediaSlot::LocalAudio("secret-slot".into())),
                ErrorCode::InvalidArgument,
                "Invalid operation argument",
            ),
            (
                Error::InvalidInput("private input detail".into()),
                ErrorCode::InvalidArgument,
                "Invalid operation argument",
            ),
            (
                Error::DataSend(agent_core::DataSendFailure::HostRejected),
                ErrorCode::ConnectionFailed,
                "Data send was rejected by the host",
            ),
            (
                Error::Rtc("private RTC detail".into()),
                ErrorCode::Internal,
                "Operation failed",
            ),
        ];
        for (error, code, message) in cases {
            let info = error.error_info();
            assert_eq!(info.code, code);
            assert_eq!(info.message, message);
            assert!(!info.message.contains("private"));
            assert!(info.message.len() <= 256);
        }

        let core = Error::Core(agent_core::AgentError::InvalidAuthorizationToken).error_info();
        assert_eq!(core.code, ErrorCode::InvalidArgument);
        assert_eq!(core.message, "Invalid operation argument");
    }

    #[tokio::test]
    async fn observation_cursor_close_retires_pending_reads_without_closing_siblings() {
        let (sender, receiver) = broadcast::channel::<u8>(2);
        let closed = Arc::new(Signal::default());
        let first = ObservationStream::new(receiver, closed.clone());
        let sibling = ObservationStream::new(sender.subscribe(), closed.clone());
        let mut pending = Box::pin(first.next());
        let mut queued = Box::pin(first.next());
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                std::future::Future::poll(pending.as_mut(), cx).is_pending()
                    && std::future::Future::poll(queued.as_mut(), cx).is_pending()
            ))
            .await
        );
        let ((), pending, queued) = tokio::join!(first.close(), pending, queued);
        assert_eq!(pending, StreamUpdate::Closed);
        assert_eq!(queued, StreamUpdate::Closed);
        first.close().await;
        assert!(first.is_closed());
        assert_eq!(first.try_next(), Some(StreamUpdate::Closed));
        assert!(!closed.is_closed());
        assert!(!sibling.is_closed());
        assert_eq!(sender.receiver_count(), 1);
        sender.send(7).unwrap();
        assert_eq!(sibling.next().await, StreamUpdate::Value(7));
        closed.close();
        assert_eq!(sibling.next().await, StreamUpdate::Closed);
        sibling.close().await;
        assert_eq!(sender.receiver_count(), 0);

        let (sender, receiver) = broadcast::channel::<Snapshot>(4);
        let updates = ObservationStream::new(receiver, Arc::new(Signal::default()))
            .after(|snapshot| snapshot.version, 7);
        for version in [6, 7] {
            sender
                .send(Snapshot {
                    version,
                    ..Default::default()
                })
                .unwrap();
        }
        assert_eq!(updates.try_next(), None);
        for version in [7, 8] {
            sender
                .send(Snapshot {
                    version,
                    ..Default::default()
                })
                .unwrap();
        }
        assert!(
            matches!(updates.next().await, StreamUpdate::Value(snapshot) if snapshot.version == 8)
        );
    }

    struct PendingHttp(Arc<AtomicBool>);
    impl AsyncHttpClient for PendingHttp {
        fn execute(
            &self,
            _request: pulsebeam_core::net::HttpRequest,
        ) -> pulsebeam_core::net::HttpResult<'_> {
            struct CancelOnDrop(Arc<AtomicBool>);
            impl Drop for CancelOnDrop {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            Box::pin(async move {
                let _guard = CancelOnDrop(self.0.clone());
                std::future::pending().await
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn signaling_timeout_drops_pending_host_io_for_core_to_retry() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let client = PendingHttp(cancelled.clone());
        let start = Instant::now();
        let request = http::Request::post("http://localhost/session")
            .body(Vec::new())
            .unwrap();
        assert_eq!(
            execute_signaling_http(&client, request).await,
            Err("signaling HTTP request timed out".into())
        );
        assert_eq!(start.elapsed(), SIGNALING_HTTP_TIMEOUT);
        assert!(cancelled.load(Ordering::SeqCst));
    }

    fn config() -> Config {
        Config::new(agent_core::AgentConfig {
            endpoint: "http://pulsebeam.test".into(),
            token: "token".into(),
            retry: agent_core::RetryPolicy::default(),
            log_level: agent_core::LogLevel::default(),
        })
    }

    #[tokio::test]
    async fn intent_commits_without_actor_progress_and_survives_an_old_disconnect() {
        let attempted = Arc::new(AtomicBool::new(false));
        let attempted_runtime = attempted.clone();
        let (agent, mut actor) = Agent::parts(
            config(),
            Host::new(Box::new(PendingHttp(Arc::new(AtomicBool::new(false))))),
            move || {
                attempted_runtime.store(true, Ordering::SeqCst);
                Err::<(rtc::ThreadedRuntime, ()), _>(Error::NotReady)
            },
        )
        .unwrap();
        let initial = agent.snapshot();
        assert!(matches!(agent.join(String::new()), Err(Error::Core(_))));
        assert_eq!(agent.snapshot(), initial);
        assert!(actor.core.next_effect().is_none());
        assert!(matches!(agent.renew(String::new()), Err(Error::Core(_))));
        assert_eq!(agent.snapshot(), initial);
        agent.renew("new-token".into()).unwrap();
        let renewed = agent.snapshot();
        assert_eq!(renewed.credential_revision, 1);
        assert_eq!(renewed.desired_room, None);
        agent.renew("new-token".into()).unwrap();
        assert_eq!(agent.snapshot(), renewed);
        agent.join("first".into()).unwrap();
        let first = agent.snapshot();
        assert_eq!(first.desired_room.as_deref(), Some("first"));
        assert_eq!(first.join_revision, 1);
        let (initial, updates) = agent.snapshot_events();
        assert_eq!(initial, first);
        actor.publish().await;
        assert_eq!(updates.try_next(), None);
        for revision in 0..1000 {
            agent.join(format!("room-{revision}")).unwrap();
        }
        let newest = agent.snapshot();
        assert_eq!(newest.desired_room.as_deref(), Some("room-999"));
        assert_eq!(newest.join_revision, 1001);
        agent.join("room-999".into()).unwrap();
        assert_eq!(agent.snapshot(), newest);
        assert!(!attempted.load(Ordering::SeqCst));
        assert!(actor.peer.is_none() && actor.http_tasks.is_empty());
        assert!(matches!(
            actor.commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let notifications: Vec<_> = std::iter::from_fn(|| actor.core.next_notification()).collect();
        assert_eq!(
            notifications
                .iter()
                .filter(|value| matches!(value, Notification::SnapshotChanged))
                .count(),
            1
        );
        assert!(notifications.len() < 8);
        actor.publish().await;
        assert_eq!(updates.next().await, StreamUpdate::Value(newest));

        let (response, mut result) = oneshot::channel();
        actor.command(Command::Disconnect { response });
        agent.join("destination".into()).unwrap();
        actor.drain_effects();
        assert!(result.try_recv().unwrap().is_ok());
        assert!(attempted.load(Ordering::SeqCst));
        assert_eq!(
            agent.snapshot().desired_room.as_deref(),
            Some("destination")
        );
        assert_eq!(
            agent.state().status,
            agent_core::ffi::AgentStatus::Recovering
        );
        assert_eq!(
            agent.state().error.unwrap().code,
            agent_core::ffi::ErrorCode::ConnectionFailed
        );
        agent.lease.close.close();
        let closing = agent.snapshot();
        assert!(matches!(agent.join("forbidden".into()), Err(Error::Closed)));
        assert!(matches!(
            agent.renew("forbidden".into()),
            Err(Error::Closed)
        ));
        assert_eq!(agent.snapshot(), closing);
        actor.shutdown();
        assert!(matches!(agent.join("forbidden".into()), Err(Error::Closed)));
    }

    #[tokio::test]
    async fn leaving_fences_old_connection_failure_without_releasing_publications() {
        use agent_core::ffi::{AgentStatus, ErrorCode};

        let (agent, mut actor) = Agent::parts(
            config(),
            Host::new(Box::new(PendingHttp(Arc::new(AtomicBool::new(false))))),
            || -> Result<(rtc::ThreadedRuntime, ()), Error> {
                panic!("this test supplies offer outcomes directly")
            },
        )
        .unwrap();
        let publication = agent
            .video("camera".into())
            .unwrap()
            .publish(Default::default())
            .unwrap();
        agent.join("old-room".into()).unwrap();
        let generation = std::iter::from_fn(|| actor.core.next_effect())
            .find_map(|effect| match effect {
                Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) => Some(generation),
                _ => None,
            })
            .unwrap();
        let fail = || {
            HostEvent::Rtc(RtcEvent::Failed {
                generation,
                message: "raw platform diagnostics".into(),
            })
        };
        actor.accept(fail());
        assert_eq!(agent.state().status, AgentStatus::Recovering);
        assert_eq!(
            agent.state().error.unwrap().code,
            ErrorCode::ConnectionFailed
        );
        assert!(!publication.is_closed());

        agent.leave_room().unwrap();
        let left = agent.state();
        assert_eq!(left.desired_room, None);
        assert_eq!(left.error, None);
        agent.join("new-room".into()).unwrap();
        let current = agent.state();
        assert_eq!(current.desired_room.as_deref(), Some("new-room"));
        actor.accept(fail());
        assert_eq!(agent.state(), current);
        assert!(!publication.is_closed());
    }

    #[tokio::test(start_paused = true)]
    async fn zero_timer_is_actor_owned_cancelled_and_fired_once() {
        let mut core = agent_core::Agent::new(config().session).unwrap();
        core.command(AgentCommand::ReplaceDesired(agent_core::DesiredState {
            revision: 1,
            connected: true,
            ..Default::default()
        }))
        .unwrap();
        core.command(AgentCommand::Join("timer-room".into()))
            .unwrap();
        let fail_offer = |core: &mut agent_core::Agent| {
            let effect = core.next_effect().unwrap();
            let Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) = effect else {
                panic!("expected offer, got {effect:?}");
            };
            core.handle(HostEvent::Rtc(RtcEvent::Failed {
                generation,
                message: "offline".into(),
            }))
            .unwrap();
            std::iter::from_fn(|| core.next_effect())
                .find_map(|effect| match effect {
                    Effect::Timer(TimerEffect::Schedule { timer, .. }) => Some(timer),
                    _ => None,
                })
                .unwrap()
        };
        let timer = fail_offer(&mut core);
        core.handle(HostEvent::Timer(TimerEvent::Fired { timer }))
            .unwrap();
        let other = fail_offer(&mut core);
        assert_ne!(timer, other);
        let (_agent, mut actor) = Agent::parts(
            config(),
            Host::new(Box::new(reqwest::Client::new())),
            || Ok((rtc::ThreadedRuntime, ())),
        )
        .unwrap();
        let start = Instant::now();
        actor.timer_effect(TimerEffect::Schedule {
            timer,
            after: Duration::ZERO,
        });
        actor.timer_effect(TimerEffect::Schedule {
            timer: other,
            after: Duration::ZERO,
        });
        assert!(actor.timers.is_empty());
        assert_eq!(
            actor.core_wakes.iter().copied().collect::<Vec<_>>(),
            [timer, other]
        );
        actor.timer_effect(TimerEffect::Cancel { timer });
        assert_eq!(actor.core_wakes.front(), Some(&other));
        assert!(actor.wake_core());
        assert!(!actor.wake_core());
        actor.timer_effect(TimerEffect::Schedule {
            timer,
            after: Duration::ZERO,
        });
        assert!(actor.wake_core()); // stale for this Core instance
        assert!(!actor.wake_core());
        assert_eq!(Instant::now(), start);
        actor.timer_effect(TimerEffect::Schedule {
            timer,
            after: Duration::from_secs(1),
        });
        assert_eq!(
            actor.timers.get(&timer),
            Some(&(start + Duration::from_secs(1)))
        );
        actor.timer_effect(TimerEffect::Cancel { timer });
        assert!(actor.timers.is_empty());
        actor.timer_effect(TimerEffect::Schedule {
            timer,
            after: Duration::ZERO,
        });
        actor.shutdown();
        assert!(!actor.wake_core());
    }

    #[tokio::test]
    async fn closing_a_data_cursor_before_the_actor_sweep_settles_its_read() {
        let (_agent, mut actor) = Agent::parts(
            config(),
            Host::new(Box::new(reqwest::Client::new())),
            || Ok((rtc::ThreadedRuntime, ())),
        )
        .unwrap();
        let cursor = actor
            .receive_data(
                agent_core::TrackSpec::Data {
                    track_id: "control".into(),
                    delivery: agent_core::TopicMode::Ordered,
                },
                agent_core::TrackSelector {
                    room: "room".into(),
                    participant_id: "remote".into(),
                    track_id: "control".into(),
                },
            )
            .unwrap();
        let owner = *actor.data_receivers.keys().next().unwrap();
        let mut closing = Box::pin(cursor.close());
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(closing.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        let (response, result) = oneshot::channel();
        actor.read_data(owner, response);
        actor.progress_data_reads();
        assert!(matches!(
            result.await.unwrap(),
            Ok(agent_core::DataUpdate::Closed)
        ));
        let command = actor.commands.try_recv().unwrap();
        actor.command(command);
        closing.await.unwrap();
        assert!(matches!(
            cursor.next().await,
            Ok(agent_core::DataUpdate::Closed)
        ));
    }

    #[tokio::test]
    async fn closing_exact_subscription_retires_queued_frame_observation() {
        let (_agent, mut actor) = Agent::parts(
            config(),
            Host::new(Box::new(reqwest::Client::new())),
            || Ok((rtc::ThreadedRuntime, ())),
        )
        .unwrap();
        let subscription = actor
            .claim_audio_subscription(agent_core::TrackSelector {
                room: "room".into(),
                participant_id: "remote".into(),
                track_id: "microphone".into(),
            })
            .unwrap();
        let reader = frames::FrameReader::new(
            subscription.clone(),
            frames::FrameState::Audio(subscription.audio_observer().unwrap()),
        )
        .unwrap();
        let mut observation = Box::pin(subscription.observe(ReceiveMode::Decoded));
        let mut frame = Box::pin(reader.next());
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(observation.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(frame.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        subscription.close().await.unwrap();
        for _ in 0..2 {
            let command = actor.commands.try_recv().unwrap();
            assert!(matches!(command, Command::ObserveSubscription { .. }));
            actor.command(command);
        }
        assert!(matches!(observation.await, Err(Error::Closed)));
        assert!(frame.await.unwrap().is_none());
        assert!(reader.next().await.unwrap().is_none());
        assert!(actor.observations.is_empty());
    }

    #[tokio::test]
    async fn terminal_data_read_failure_wakes_owner_retirement() {
        let (_agent, mut actor) = Agent::parts(
            config(),
            Host::new(Box::new(reqwest::Client::new())),
            || Ok((rtc::ThreadedRuntime, ())),
        )
        .unwrap();
        let cursor = actor
            .receive_data(
                agent_core::TrackSpec::Data {
                    track_id: "control".into(),
                    delivery: agent_core::TopicMode::Ordered,
                },
                agent_core::TrackSelector {
                    room: "room".into(),
                    participant_id: "remote".into(),
                    track_id: "control".into(),
                },
            )
            .unwrap();
        let owner = *actor.data_receivers.keys().next().unwrap();
        let mut queued = Box::pin(cursor.next());
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(queued.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        actor
            .core
            .resource(agent_core::ResourceCommand::Release { owner })
            .unwrap();
        let (response, result) = oneshot::channel();
        actor.read_data(owner, response);
        actor.progress_data_reads();
        assert!(matches!(
            result.await.unwrap(),
            Err(Error::Core(agent_core::AgentError::InvalidResource(
                agent_core::TrackResourceError::Released
            )))
        ));
        assert!(cursor.is_closed());
        let sibling = cursor.clone();
        {
            let changed = actor.leases_changed.notified();
            tokio::pin!(changed);
            assert!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(changed.as_mut().poll(cx)))
                    .await
                    .is_ready()
            );
        }
        actor.retire_data_receivers();
        assert!(actor.data_receivers.is_empty());
        let command = actor.commands.try_recv().unwrap();
        assert!(
            matches!(command, Command::ReadData { owner: queued_owner, .. } if queued_owner == owner)
        );
        actor.command(command);
        assert!(matches!(
            queued.await,
            Err(Error::Core(agent_core::AgentError::InvalidResource(
                agent_core::TrackResourceError::Released
            )))
        ));
        cursor.close().await.unwrap();
        for reader in [cursor, sibling] {
            assert!(matches!(
                reader.next().await,
                Err(Error::Core(agent_core::AgentError::InvalidResource(
                    agent_core::TrackResourceError::Released
                )))
            ));
        }
    }

    #[tokio::test]
    async fn data_lookup_is_inert_and_send_waits_for_core_settlement() {
        let (agent, mut actor) = Agent::parts(
            config(),
            Host::new(Box::new(reqwest::Client::new())),
            || Ok((rtc::ThreadedRuntime, ())),
        )
        .unwrap();
        let initial = actor.core.snapshot().clone();
        let local = agent
            .data("control".into(), agent_core::TopicMode::Ordered)
            .unwrap();
        let room = agent.room("room".into()).unwrap();
        assert_eq!(room.name(), "room");
        let remote = room.participant("remote".into()).unwrap();
        assert_eq!(remote.id(), "remote");
        let other = agent
            .room("other".into())
            .unwrap()
            .participant("remote".into())
            .unwrap();
        assert_eq!(remote.source("control".into()).room, "room");
        assert_eq!(other.source("control".into()).room, "other");
        let _remote = remote.data("control".into()).unwrap();
        assert_eq!(actor.core.snapshot(), initial);
        assert!(actor.data_receivers.is_empty());
        assert!(actor.core.next_effect().is_none());
        assert!(
            agent
                .data(String::new(), agent_core::TopicMode::Ordered)
                .is_err()
        );
        assert!(agent.room(String::new()).is_err());
        assert!(room.participant(String::new()).is_err());

        let spec = agent_core::TrackSpec::Data {
            track_id: "control".into(),
            delivery: agent_core::TopicMode::Ordered,
        };
        let (response, result) = oneshot::channel();
        actor.command(Command::SendData {
            spec: spec.clone(),
            data: vec![0, 255],
            response,
        });
        assert!(matches!(
            result.await.unwrap(),
            Err(Error::Core(agent_core::AgentError::InvalidResource(
                agent_core::TrackResourceError::NotConnected
            )))
        ));
        assert!(actor.core.snapshot().topics.publishers.is_empty());

        // Policy component only: no physical peer or signaling effect is executed.
        agent.join("other".into()).unwrap();
        assert_eq!(remote.source("control".into()).room, "room");
        let (response, mut result) = oneshot::channel();
        actor.command(Command::SendData {
            spec: spec.clone(),
            data: vec![0, 255],
            response,
        });
        assert!(matches!(
            result.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(actor.data_sends.len(), 1);
        let publication = local.publish().unwrap();
        let updates = publication.updates().unwrap();
        assert!(updates.next().unwrap().await.unwrap().send_error.is_none());

        let mut pending = Box::pin(publication.send(vec![7]));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(pending.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        let command = actor.commands.try_recv().unwrap();
        assert!(matches!(command, Command::SendOwnedData { .. }));
        actor.command(command);
        let timers = std::iter::from_fn(|| actor.core.next_effect())
            .filter_map(|effect| match effect {
                Effect::Timer(TimerEffect::Schedule { timer, after })
                    if after == std::time::Duration::from_secs(10) =>
                {
                    Some(timer)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let [_, newest] = timers.as_slice() else {
            panic!("expected both admission deadlines");
        };
        actor
            .core
            .handle_at(
                HostEvent::Timer(TimerEvent::Fired { timer: *newest }),
                std::time::Duration::from_secs(10),
            )
            .unwrap();
        actor.publish().await;
        let error = pending.await.unwrap_err().error_info();
        assert_eq!(
            error,
            agent_core::ffi::ErrorInfo::from(&agent_core::DataSendFailure::TimedOut)
        );
        assert_eq!(
            updates.next().unwrap().await.unwrap().send_error,
            Some(error)
        );
        // Both sends share the same absolute deadline, regardless of timer order.
        assert!(matches!(
            result.await.unwrap(),
            Err(Error::DataSend(agent_core::DataSendFailure::TimedOut))
        ));
        assert!(actor.data_sends.is_empty());
        let (response, result) = oneshot::channel();
        actor.command(Command::SendData {
            spec,
            data: vec![1],
            response,
        });
        assert_eq!(actor.data_sends.len(), 1);

        actor.core.command(AgentCommand::Disconnect).unwrap();
        actor.publish().await;
        assert!(matches!(
            result.await.unwrap(),
            Err(Error::DataSend(agent_core::DataSendFailure::Disconnected))
        ));
        assert!(actor.data_sends.is_empty());
        assert_eq!(actor.core.snapshot().topics.publishers.len(), 1);
        assert!(actor.peer.is_none());
    }

    // No connect intent is submitted here, so no SDK graph or network witness
    // is claimed. This exercises actor ownership and terminal observation rules.
    #[tokio::test]
    async fn disconnect_preserves_owners_and_terminal_close_ends_retained_handles() {
        let agent = Agent::spawn(config(), Host::new(Box::new(reqwest::Client::new())))
            .await
            .unwrap();
        let events = agent.events();
        let (_, snapshots) = agent.snapshot_events();
        let publication = agent
            .publication(agent_core::TrackSpec::Video {
                track_id: "camera".into(),
            })
            .await
            .unwrap();
        let input = publication.input().await.unwrap();
        let subscription = agent
            .video_subscription(
                agent_core::TrackSelector {
                    room: "room".into(),
                    participant_id: "remote".into(),
                    track_id: "camera".into(),
                },
                agent_core::VideoObservation {
                    visible: true,
                    height: 720,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut pending = Box::pin(subscription.observe(ReceiveMode::Encoded));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                std::future::Future::poll(pending.as_mut(), cx).is_pending()
            ))
            .await
        );
        subscription.close().await.unwrap();
        assert!(pending.await.is_err());
        assert!(subscription.is_closed());
        let audio = agent
            .audio_subscription(agent_core::TrackSelector {
                room: "room".into(),
                participant_id: "remote".into(),
                track_id: "microphone".into(),
            })
            .await
            .unwrap();
        assert!(
            audio
                .configure_video(agent_core::VideoObservation::default())
                .await
                .is_err()
        );
        let mut audio_pending = Box::pin(audio.observe(ReceiveMode::Decoded));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                std::future::Future::poll(audio_pending.as_mut(), cx).is_pending()
            ))
            .await
        );
        audio.close().await.unwrap();
        assert!(audio_pending.await.is_err());
        assert!(audio.is_closed());
        assert!(!input.is_closed());
        assert!(matches!(
            input.capture_time_us().await,
            Err(Error::NotReady)
        ));
        agent.disconnect().await.unwrap();
        agent.disconnect().await.unwrap();
        assert!(!agent.is_closed());
        assert_eq!(
            agent.snapshot().connection,
            agent_core::ConnectionState::Disconnected
        );
        assert!(!input.is_closed());
        assert!(matches!(
            input.capture_time_us().await,
            Err(Error::NotReady)
        ));
        let retained = agent
            .audio_subscription(agent_core::TrackSelector {
                room: "room".into(),
                participant_id: "remote".into(),
                track_id: "microphone".into(),
            })
            .await
            .unwrap();
        let mut pending_observation = Box::pin(retained.observe(ReceiveMode::Decoded));
        let mut pending_input = Box::pin(input.ready());
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                pending_observation.as_mut().poll(cx).is_pending()
                    && pending_input.as_mut().poll(cx).is_pending()
            ))
            .await
        );
        agent.close().await.unwrap();
        agent.close().await.unwrap();
        assert!(agent.is_closed());
        assert!(retained.is_closed());
        assert!(matches!(pending_observation.await, Err(Error::Closed)));
        assert!(matches!(pending_input.await, Err(Error::Closed)));
        assert!(publication.is_closed());
        assert!(input.is_closed());
        assert!(matches!(agent.connect().await, Err(Error::Closed)));
        assert!(matches!(agent.reconnect().await, Err(Error::Closed)));
        assert!(matches!(agent.disconnect().await, Err(Error::Closed)));
        assert!(matches!(
            agent.renew_authorization("new-token".into()).await,
            Err(Error::Closed)
        ));
        assert!(matches!(
            agent
                .publication(agent_core::TrackSpec::Audio {
                    track_id: "late".into()
                })
                .await,
            Err(Error::Closed)
        ));
        publication.close().await.unwrap();
        assert!(matches!(events.try_next(), Some(StreamUpdate::Closed)));
        assert!(matches!(events.next().await, StreamUpdate::Closed));
        assert!(matches!(snapshots.try_next(), Some(StreamUpdate::Closed)));
        assert!(matches!(snapshots.next().await, StreamUpdate::Closed));
    }

    #[test]
    fn runtime_services_retire_with_unadmitted_native_graphs() {
        use std::{cell::Cell, rc::Rc, time::Duration};

        let _serial = crate::native_media::NATIVE_TEST_SERIAL.lock().unwrap();
        let world = Rc::new(rtc::ControlledWorld::acquire(13, Duration::from_secs(10)).unwrap());
        let network = world.create_network().unwrap();
        let endpoint = Rc::new(
            network
                .register_endpoint("10.0.0.2".parse().unwrap())
                .unwrap(),
        );
        let created = Rc::new(Cell::new(0));
        let retired = Rc::new(Cell::new(0));
        struct Owner(Rc<Cell<usize>>);
        impl Drop for Owner {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(tokio::task::LocalSet::new().run_until(async {
            let (agent, actor) = Agent::managed_with_services(
                config(),
                Host::new(Box::new(PendingHttp(Arc::new(AtomicBool::new(false))))),
                {
                    let world = world.clone();
                    let created = created.clone();
                    let retired = retired.clone();
                    move || {
                        let runtime = world.runtime().unwrap().with_endpoint(&endpoint).unwrap();
                        created.set(created.get() + 1);
                        Ok((runtime, Owner(retired.clone())))
                    }
                },
            )
            .unwrap();
            let actor = tokio::task::spawn_local(actor);
            let events = agent.events();
            let publication = agent
                .publication(agent_core::TrackSpec::Audio {
                    track_id: "microphone".into(),
                })
                .await
                .unwrap();
            publication.configure(agent_core::ffi::PublicationConfig { enabled: false }).await.unwrap();
            let input = publication.input().await.unwrap();
            let feedback = input.feedback();
            assert!(matches!(input.submit(pcm()).await, Err(Error::NotReady)));
            for round in 1..=2 {
                if round == 1 {
                    agent.join("runtime-services".into()).unwrap();
                } else {
                    agent.connect().await.unwrap();
                }
                if round == 1 {
                    publication.configure(agent_core::ffi::PublicationConfig { enabled: true }).await.unwrap();
                }
                for turn in 0..4096 {
                    if agent.snapshot().connection == agent_core::ConnectionState::Joining {
                        break;
                    }
                    assert!(
                        turn < 4095,
                        "round {round}: native offer did not reach HTTP admission; snapshot {:?}; events {:?}",
                        agent.snapshot(),
                        std::iter::from_fn(|| events.try_next()).collect::<Vec<_>>()
                    );
                    let progress = world.pump(64);
                    assert!(!progress.blocked);
                    if progress.dispatched == 0
                        && let Some(next) = world.next_deadline()
                    {
                        world.advance(next.saturating_sub(world.now())).unwrap();
                    }
                    tokio::task::yield_now().await;
                }
                assert!(matches!(input.target(), Err(Error::NotReady)));
                assert!(matches!(input.capture_time_us().await, Err(Error::NotReady)));
                assert!(matches!(input.submit(pcm()).await, Err(Error::NotReady)));
                assert!(!input.is_closed());
                assert_eq!(created.get(), round);
                assert_eq!(retired.get(), round - 1);
                agent.disconnect().await.unwrap();
                assert!(!input.is_closed());
                assert!(matches!(input.capture_time_us().await, Err(Error::NotReady)));
                assert!(feedback.try_next().is_none());
                assert_eq!(retired.get(), round);
            }
            publication.close().await.unwrap();
            assert!(input.is_closed());
            assert!(matches!(feedback.try_next(), Some(StreamUpdate::Closed)));
            agent.close().await.unwrap();
            actor.await.unwrap();
            assert_eq!(retired.get(), 2);
        }));
    }

    #[test]
    fn synchronous_declaration_is_inert_and_pipe_attaches_before_actor_progress() {
        let _guard = crate::native_media::NATIVE_TEST_SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (agent, mut actor) = Agent::parts(
                    config(),
                    Host::new(Box::new(PendingHttp(Arc::new(AtomicBool::new(false))))),
                    || Ok((rtc::ThreadedRuntime, ())),
                )
                .unwrap();
                let cancelled = agent
                    .audio("cancel-before-register".into())
                    .unwrap()
                    .declare(Default::default())
                    .unwrap();
                let mut closing = Box::pin(cancelled.close());
                assert!(
                    std::future::poll_fn(|cx| {
                        std::task::Poll::Ready(closing.as_mut().poll(cx))
                    })
                    .await
                    .is_pending()
                );
                let registration = actor.commands.try_recv().unwrap();
                actor.command(registration);
                let release = actor.commands.try_recv().unwrap();
                actor.command(release);
                closing.await.unwrap();
                assert!(actor.publications.is_empty());

                let track = agent.audio("cold".into()).unwrap();
                let publication = track
                    .declare(agent_core::ffi::PublicationConfig { enabled: true })
                    .unwrap();
                assert_eq!(
                    publication.state().admission.status,
                    agent_core::ffi::PublicationAdmissionStatus::Pending
                );
                assert!(matches!(
                    agent
                        .audio("cold".into())
                        .unwrap()
                        .declare(Default::default()),
                    Err(Error::Core(agent_core::AgentError::InvalidResource(
                        agent_core::TrackResourceError::AlreadyOwned
                    )))
                ));
                assert!(actor.publications.is_empty());

                let source = actor.create_producer(None).unwrap();
                let pipe = source.pipe_to(&publication).unwrap();
                let reserved = pipe.handle.input_id;
                let registration = actor.commands.try_recv().unwrap();
                actor.command(registration);
                let install = actor.commands.try_recv().unwrap();
                actor.command(install);
                assert_eq!(pipe.handle.operation.input(), Some(reserved));
                assert_eq!(pipe.state().status, agent_core::ffi::PipeStatus::Available);
                let mut closing_pipe = Box::pin(pipe.close());
                assert!(
                    std::future::poll_fn(|cx| {
                        std::task::Poll::Ready(closing_pipe.as_mut().poll(cx))
                    })
                    .await
                    .is_pending()
                );
                let cleanup = actor.commands.try_recv().unwrap();
                actor.command(cleanup);
                closing_pipe.await.unwrap();
                assert_eq!(pipe.state().status, agent_core::ffi::PipeStatus::Closed);
                assert!(!source.is_closed());

                let late = agent
                    .audio("agent-close-before-register".into())
                    .unwrap()
                    .declare(Default::default())
                    .unwrap();
                let drained = agent
                    .audio("agent-close-during-drain".into())
                    .unwrap()
                    .declare(Default::default())
                    .unwrap();
                let updates = drained.updates().unwrap();
                assert!(!updates.next().await.unwrap().unwrap().closed);
                let mut final_read = Box::pin(updates.next());
                assert!(
                    std::future::poll_fn(|cx| {
                        std::task::Poll::Ready(final_read.as_mut().poll(cx))
                    })
                    .await
                    .is_pending()
                );
                let mut closing_agent = Box::pin(agent.close());
                assert!(
                    std::future::poll_fn(|cx| {
                        std::task::Poll::Ready(closing_agent.as_mut().poll(cx))
                    })
                    .await
                    .is_pending()
                );
                let registration = actor.commands.try_recv().unwrap();
                actor.command(registration);
                assert!(late.is_closed());
                assert!(
                    agent
                        .core
                        .external(|core| core.publication_state(late.inner.owner).is_err())
                );
                actor.shutdown();
                closing_agent.await.unwrap();
                assert!(drained.is_closed());
                assert!(
                    agent
                        .core
                        .external(|core| core.publication_state(drained.inner.owner).is_err())
                );
                assert!(actor.publications.is_empty());
                assert!(final_read.await.unwrap().unwrap().closed);
                assert!(updates.next().await.unwrap().is_none());
                updates.close();
                drop(agent);
            });
    }

    #[test]
    fn declaration_rolls_back_when_registration_queue_is_full_or_closed() {
        let _guard = crate::native_media::NATIVE_TEST_SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (agent, mut actor) = Agent::parts(
            config(),
            Host::new(Box::new(PendingHttp(Arc::new(AtomicBool::new(false))))),
            || Ok((rtc::ThreadedRuntime, ())),
        )
        .unwrap();
        for _ in 0..COMMANDS {
            actor
                .command_tx
                .try_send(Command::Core {
                    command: AgentCommand::Join("queue-fill".into()),
                    response: oneshot::channel().0,
                })
                .unwrap();
        }
        assert!(matches!(
            agent
                .audio("rollback".into())
                .unwrap()
                .declare(Default::default()),
            Err(Error::Backpressure)
        ));
        let (owner, _) = agent
            .core
            .declare_publication(
                agent_core::TrackSpec::Audio {
                    track_id: "rollback".into(),
                },
                agent_core::MediaPublishOptions::Audio(Default::default()),
            )
            .unwrap();
        agent.core.revoke_publication(owner);
        actor.commands.close();
        assert!(matches!(
            agent
                .audio("closed-queue".into())
                .unwrap()
                .declare(Default::default()),
            Err(Error::Closed)
        ));
        let (owner, _) = agent
            .core
            .declare_publication(
                agent_core::TrackSpec::Audio {
                    track_id: "closed-queue".into(),
                },
                agent_core::MediaPublishOptions::Audio(Default::default()),
            )
            .unwrap();
        agent.core.revoke_publication(owner);
        agent.core.close_observation();
    }

    #[test]
    fn pipe_reserves_core_lifetime_and_closes_without_closing_borrowed_source() {
        let _guard = crate::native_media::NATIVE_TEST_SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (agent, mut actor) = Agent::parts(
                    config(),
                    Host::new(Box::new(PendingHttp(Arc::new(AtomicBool::new(false))))),
                    || Ok((rtc::ThreadedRuntime, ())),
                )
                .unwrap();
                let source = actor.create_producer(None).unwrap();
                let publication = actor
                    .claim_publication(agent_core::TrackSpec::Audio {
                        track_id: "pipe-test".into(),
                    })
                    .unwrap();
                let wrong_kind = actor
                    .create_producer(Some(VideoSourceConfig::default()))
                    .unwrap();
                assert!(matches!(
                    wrong_kind.pipe_to(&publication),
                    Err(Error::InvalidInput(_))
                ));
                let (foreign_agent, mut foreign_actor) = Agent::parts(
                    config(),
                    Host::new(Box::new(PendingHttp(Arc::new(AtomicBool::new(false))))),
                    || Ok((rtc::ThreadedRuntime, ())),
                )
                .unwrap();
                let foreign = foreign_actor.create_producer(None).unwrap();
                assert!(matches!(
                    foreign.pipe_to(&publication),
                    Err(Error::Core(agent_core::AgentError::InvalidResource(
                        agent_core::TrackResourceError::AlreadyOwned
                    )))
                ));
                foreign_actor.shutdown();
                drop(foreign_agent);
                let closed_source = actor.create_producer(None).unwrap();
                let mut close_source = Box::pin(closed_source.close());
                assert!(
                    std::future::poll_fn(|cx| std::task::Poll::Ready(
                        close_source.as_mut().poll(cx)
                    ))
                    .await
                    .is_pending()
                );
                let close_source_command = actor.commands.try_recv().unwrap();
                actor.command(close_source_command);
                close_source.await.unwrap();
                assert!(matches!(
                    closed_source.pipe_to(&publication),
                    Err(Error::Closed)
                ));
                let pipe = source.pipe_to(&publication).unwrap();
                let competing_source = actor.create_producer(None).unwrap();
                assert!(matches!(
                    competing_source.pipe_to(&publication),
                    Err(Error::Core(agent_core::AgentError::InvalidResource(
                        agent_core::TrackResourceError::AlreadyOwned
                    )))
                ));
                let updates = pipe.updates().unwrap();
                assert_eq!(
                    updates.next().unwrap().await.unwrap().status,
                    agent_core::ffi::PipeStatus::Pending
                );
                assert!(matches!(
                    source.pipe_to(&publication),
                    Err(Error::Core(agent_core::AgentError::InvalidResource(
                        agent_core::TrackResourceError::AlreadyOwned
                    )))
                ));

                let install = actor.commands.try_recv().unwrap();
                actor.command(install);
                assert_eq!(
                    updates.next().unwrap().await.unwrap().status,
                    agent_core::ffi::PipeStatus::Available
                );
                let mut close = Box::pin(pipe.close());
                assert!(
                    std::future::poll_fn(|cx| std::task::Poll::Ready(close.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                let cleanup = actor.commands.try_recv().unwrap();
                actor.command(cleanup);
                close.await.unwrap();
                assert_eq!(
                    updates.next().unwrap().await.unwrap().status,
                    agent_core::ffi::PipeStatus::Closed
                );
                assert!(actor.inputs.is_empty());
                assert!(!source.is_closed());
                assert!(!publication.is_closed());
                assert!(publication.state().input_error.is_none());
                pipe.close().await.unwrap();
                updates.close();

                let stale = source.pipe_to(&publication).unwrap();
                let stale_install = actor.commands.try_recv().unwrap();
                let mut close_stale = Box::pin(stale.close());
                assert!(
                    std::future::poll_fn(|cx| {
                        std::task::Poll::Ready(close_stale.as_mut().poll(cx))
                    })
                    .await
                    .is_pending()
                );
                let stale_cleanup = actor.commands.try_recv().unwrap();
                actor.command(stale_cleanup);
                close_stale.await.unwrap();

                let replacement = source.pipe_to(&publication).unwrap();
                let replacement_install = actor.commands.try_recv().unwrap();
                actor.command(stale_install);
                assert_eq!(
                    source.inner.binding_owner.load(Ordering::Acquire),
                    publication.inner.owner
                );
                assert!(!replacement.handle.input.is_closed());
                assert!(matches!(
                    competing_source.pipe_to(&publication),
                    Err(Error::Core(agent_core::AgentError::InvalidResource(
                        agent_core::TrackResourceError::AlreadyOwned
                    )))
                ));
                actor.command(replacement_install);
                let mut close_replacement = Box::pin(replacement.close());
                assert!(
                    std::future::poll_fn(|cx| {
                        std::task::Poll::Ready(close_replacement.as_mut().poll(cx))
                    })
                    .await
                    .is_pending()
                );
                let replacement_cleanup = actor.commands.try_recv().unwrap();
                actor.command(replacement_cleanup);
                close_replacement.await.unwrap();

                let rebound = source.pipe_to(&publication).unwrap();
                let stale_install = actor.commands.try_recv().unwrap();
                let mut close_publication = Box::pin(publication.close());
                assert!(
                    std::future::poll_fn(|cx| {
                        std::task::Poll::Ready(close_publication.as_mut().poll(cx))
                    })
                    .await
                    .is_pending()
                );
                actor.command(stale_install);
                assert!(rebound.handle.input.is_closed());
                assert!(
                    std::future::poll_fn(|cx| {
                        std::task::Poll::Ready(close_publication.as_mut().poll(cx))
                    })
                    .await
                    .is_pending()
                );
                let detach = actor.commands.try_recv().unwrap();
                actor.command(detach);
                assert!(
                    std::future::poll_fn(|cx| {
                        std::task::Poll::Ready(close_publication.as_mut().poll(cx))
                    })
                    .await
                    .is_pending()
                );
                let release = actor.commands.try_recv().unwrap();
                actor.command(release);
                close_publication.await.unwrap();
                assert_eq!(rebound.state().status, agent_core::ffi::PipeStatus::Closed);
                assert!(!source.is_closed());
                actor.shutdown();
                drop(agent);
            });
    }

    #[test]
    fn owned_video_rejects_independent_encodings_before_allocating_a_producer() {
        let host = || Host::new(Box::new(PendingHttp(Arc::new(AtomicBool::new(false)))));
        for input in [VideoInput::I420, VideoInput::EncodedH264] {
            let mut base = config();
            base.media.video_input = input;
            let source = VideoSourceConfig {
                encodings: ["q", "h", "f"]
                    .map(|rid| Encoding {
                        rid: Some(rid.into()),
                        ..Default::default()
                    })
                    .into(),
                ..Default::default()
            };
            let mut old_config = base.clone();
            old_config
                .media
                .video_publications
                .push(crate::VideoPublicationConfig {
                    slot: "v0".into(),
                    source: source.clone(),
                });
            assert!(
                matches!(Agent::parts(old_config, host(), || Ok((rtc::ThreadedRuntime, ()))),
                Err(Error::InvalidInput(message)) if message.contains("require one encoding"))
            );
            let (_agent, mut actor) =
                Agent::parts(base, host(), || Ok((rtc::ThreadedRuntime, ()))).unwrap();
            assert!(matches!(actor.create_producer(Some(source)),
                Err(Error::InvalidInput(message)) if message.contains("require one encoding")));
            assert!(actor.producers.is_empty());
            assert_eq!(actor.next_producer, 0);
            actor.shutdown();
        }
    }

    #[test]
    fn independent_producer_capacity_is_shared_and_reclaimed_after_terminal_close() {
        let _guard = crate::native_media::NATIVE_TEST_SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (agent, mut actor) = Agent::parts(
            config(),
            Host::new(Box::new(PendingHttp(Arc::new(AtomicBool::new(false))))),
            || Ok((rtc::ThreadedRuntime, ())),
        )
        .unwrap();
        let mut handles = Vec::new();
        for index in 0..MAX_PRODUCER_LEASES {
            handles.push(if index % 2 == 0 {
                actor.create_producer(None).unwrap()
            } else {
                actor
                    .create_producer(Some(VideoSourceConfig::default()))
                    .unwrap()
            });
        }
        assert_eq!(actor.producers.len(), MAX_PRODUCER_LEASES);
        assert!(matches!(
            actor.create_producer(Some(VideoSourceConfig::default())),
            Err(Error::CapacityExceeded)
        ));
        assert_eq!(actor.producers.len(), MAX_PRODUCER_LEASES);
        assert!(handles.iter().all(|source| !source.is_closed()));
        assert!(
            actor
                .producers
                .values()
                .all(|producer| producer.physical.is_none())
        );

        let closed_owner = *actor.producers.keys().next().unwrap();
        actor.producers[&closed_owner]
            .lease
            .upgrade()
            .unwrap()
            .closed
            .close();
        let replacement = actor
            .create_producer(Some(VideoSourceConfig::default()))
            .unwrap();
        assert!(handles[0].is_closed());
        assert_eq!(actor.producers.len(), MAX_PRODUCER_LEASES);
        assert!(handles[1..].iter().all(|source| !source.is_closed()));
        assert!(!replacement.is_closed());
        assert!(!agent.is_closed());
        actor.shutdown();
    }

    #[test]
    fn owned_producer_survives_publication_retirement_and_fences_queued_frames() {
        let _guard = crate::native_media::NATIVE_TEST_SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (agent, mut actor) = Agent::parts(
                    config(),
                    Host::new(Box::new(PendingHttp(Arc::new(AtomicBool::new(false))))),
                    || Ok((rtc::ThreadedRuntime, ())),
                )
                .unwrap();
                let initial = actor.core.snapshot().clone();
                let _camera = agent.video("camera".into()).unwrap();
                let microphone = agent.audio("microphone".into()).unwrap();
                let participant = agent
                    .room("room".into())
                    .unwrap()
                    .participant("remote".into())
                    .unwrap();
                let _remote_camera = participant.video("camera".into()).unwrap();
                let _remote_microphone = participant.audio("microphone".into()).unwrap();
                assert!(matches!(
                    actor.commands.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty)
                ));
                assert_eq!(actor.core.snapshot(), initial);
                let source = actor.create_producer(None).unwrap();
                let feedback = source.feedback();
                assert_eq!(actor.core.snapshot(), initial);
                assert!(matches!(source.submit(pcm()).await, Err(Error::NotReady)));
                let spec = agent_core::TrackSpec::Audio {
                    track_id: "microphone".into(),
                };
                let publication = microphone.publish(Default::default()).unwrap();
                let _pipe = source.pipe_to(&publication).unwrap();
                let registration = actor.commands.try_recv().unwrap();
                actor.command(registration);
                let attachment = actor.commands.try_recv().unwrap();
                actor.command(attachment);
                actor
                    .core
                    .command(AgentCommand::Join("producer-room".into()))
                    .unwrap();
                actor.drain_effects();
                actor.prepare_producers();
                source.ready().await.unwrap();
                let mut bound_ready = Box::pin(publication.ready());
                assert!(
                    std::future::poll_fn(|cx| std::task::Poll::Ready(
                        bound_ready.as_mut().poll(cx)
                    ))
                    .await
                    .is_pending()
                );
                let producer_owner = *actor.producers.keys().next().unwrap();
                let original = actor.producers[&producer_owner].physical.clone().unwrap();

                let mut send = Box::pin(source.submit(pcm()));
                assert!(
                    std::future::poll_fn(|cx| std::task::Poll::Ready(send.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                let queued = actor.media.recv().await.unwrap();
                let mut close = Box::pin(publication.close());
                assert!(
                    std::future::poll_fn(|cx| std::task::Poll::Ready(close.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                let command = actor.commands.recv().await.unwrap();
                actor.command(command);
                assert!(
                    std::future::poll_fn(|cx| std::task::Poll::Ready(close.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                let release = actor.commands.try_recv().unwrap();
                actor.command(release);
                close.await.unwrap();
                assert!(matches!(bound_ready.await, Err(Error::Closed)));
                actor.drain_effects();
                actor.retire_dropped();
                assert!(!source.is_closed());
                assert!(feedback.try_next().is_none());
                assert_eq!(
                    actor.producers[&producer_owner].physical,
                    Some(original.clone())
                );
                actor.submit_media(queued);
                send.await.unwrap();

                let publication = actor.claim_publication(spec.clone()).unwrap();
                let _pipe = source.pipe_to(&publication).unwrap();
                let attachment = actor.commands.try_recv().unwrap();
                actor.command(attachment);
                let (_other_agent, mut other_actor) = Agent::parts(
                    config(),
                    Host::new(Box::new(PendingHttp(Arc::new(AtomicBool::new(false))))),
                    || Ok((rtc::ThreadedRuntime, ())),
                )
                .unwrap();
                let foreign = other_actor.create_producer(None).unwrap();
                assert!(foreign.pipe_to(&publication).is_err());

                let mut sends = Vec::new();
                for _ in 0..MEDIA_COMMANDS {
                    let mut send = Box::pin(source.submit(pcm()));
                    assert!(
                        std::future::poll_fn(|cx| std::task::Poll::Ready(send.as_mut().poll(cx)))
                            .await
                            .is_pending()
                    );
                    sends.push(send);
                }
                assert!(matches!(
                    source.submit(pcm()).await,
                    Err(Error::Backpressure)
                ));
                let mut close = Box::pin(source.close());
                assert!(
                    std::future::poll_fn(|cx| std::task::Poll::Ready(close.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                let command = actor.commands.recv().await.unwrap();
                actor.command(command);
                close.await.unwrap();
                assert!(source.is_closed());
                assert!(matches!(feedback.try_next(), Some(StreamUpdate::Closed)));
                assert!(!publication.is_closed());
                assert!(matches!(
                    actor.claim_publication(spec),
                    Err(Error::Core(agent_core::AgentError::InvalidResource(
                        agent_core::TrackResourceError::AlreadyOwned
                    )))
                ));
                let fresh = actor.create_producer(None).unwrap();
                let fresh_owner = *actor.producers.keys().next().unwrap();
                assert_ne!(
                    actor.producers[&fresh_owner].physical.as_ref(),
                    Some(&original)
                );
                while let Ok(queued) = actor.media.try_recv() {
                    actor.submit_media(queued);
                }
                for send in sends {
                    assert!(matches!(send.await, Err(Error::Closed)));
                }
                let _fresh_pipe = fresh.pipe_to(&publication).unwrap();
                let attachment = actor.commands.try_recv().unwrap();
                actor.command(attachment);
                let mut send = Box::pin(fresh.submit(pcm()));
                assert!(
                    std::future::poll_fn(|cx| std::task::Poll::Ready(send.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                let queued = actor.media.recv().await.unwrap();
                actor.retire_peer();
                actor.submit_media(queued);
                assert!(matches!(send.await, Err(Error::Closed)));
                assert!(!fresh.is_closed());
                assert!(matches!(fresh.submit(pcm()).await, Err(Error::NotReady)));
                let mut ready = Box::pin(fresh.ready());
                assert!(
                    std::future::poll_fn(|cx| std::task::Poll::Ready(ready.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                actor.shutdown();
                assert!(matches!(ready.await, Err(Error::Closed)));
                assert!(fresh.is_closed());
            });
    }

    #[test]
    fn detaching_input_clears_its_target_without_retiring_publication() {
        let (_agent, mut actor) = Agent::parts(
            config(),
            Host::new(Box::new(PendingHttp(Arc::new(AtomicBool::new(false))))),
            || Ok((rtc::ThreadedRuntime, ())),
        )
        .unwrap();
        let publication = actor
            .claim_publication(agent_core::TrackSpec::Audio {
                track_id: "microphone".into(),
            })
            .unwrap();
        let owner = *actor.publications.keys().next().unwrap();
        let input = actor.register_input(owner).unwrap();
        let control = std::iter::from_fn(|| actor.core.next_effect())
            .filter_map(|effect| match effect {
                Effect::PublicationInput(control) => Some(control),
                _ => None,
            })
            .last()
            .unwrap();
        let (source, _, _receiver) = source_fixture();
        actor.inputs[&owner]
            .target
            .send_replace(Some(publication::InputTarget {
                source: source.clone(),
                control: Arc::new(control),
            }));
        assert!(input.target().is_ok());
        actor.close_input(input.inner.operation.clone()).unwrap();
        assert!(matches!(input.target(), Err(Error::NotReady)));
        assert!(source.is_closed());
        assert!(!publication.is_closed());
        actor.shutdown();
    }

    fn source_fixture() -> (
        PhysicalSource,
        Arc<agent_core::PublicationInputControl>,
        mpsc::Receiver<MediaCommand>,
    ) {
        // Queue ownership only, not native admission or target readiness.
        let mut core = agent_core::Agent::new(config().session).unwrap();
        let agent_core::ResourceResult::Publication { owner, .. } = core
            .resource(agent_core::ResourceCommand::claim_publication(
                agent_core::TrackSpec::Audio {
                    track_id: "microphone".into(),
                },
            ))
            .unwrap()
        else {
            panic!("publication");
        };
        let agent_core::ResourceResult::PublicationInput { operation, .. } = core
            .resource(agent_core::ResourceCommand::BeginPublicationInput {
                owner,
                input: agent_core::PublicationInputIntent::Replace,
                present: true,
                muted: None,
            })
            .unwrap()
        else {
            panic!("input");
        };
        core.resource(agent_core::ResourceCommand::CompletePublicationInput {
            operation,
            result: Ok(()),
        })
        .unwrap();
        let control = std::iter::from_fn(|| core.next_effect())
            .filter_map(|effect| match effect {
                Effect::PublicationInput(control) => Some(control),
                _ => None,
            })
            .last()
            .unwrap();
        let (commands, _) = mpsc::channel(COMMANDS);
        let (media, receiver) = mpsc::channel(MEDIA_COMMANDS);
        (
            PhysicalSource {
                inner: Arc::new(SourceLease {
                    slot: MediaSlot::LocalAudio("a0".into()),
                    identity: SourceIdentity {
                        generation: 1,
                        source: 1,
                    },
                    closed: Arc::new(Signal::default()),
                    leases_changed: Arc::new(Notify::new()),
                    commands,
                    media,
                }),
            },
            Arc::new(control),
            receiver,
        )
    }
    fn pcm() -> InputFrame {
        InputFrame::Pcm {
            frame: PcmFrame {
                sample_rate_hz: 48_000,
                channels: 1,
                samples: vec![0; 480],
                timestamp_us: 0,
            },
        }
    }

    #[tokio::test]
    async fn owned_submission_has_explicit_byte_capacity_backpressure_and_closed_outcomes() {
        let (source, control, mut receiver) = source_fixture();
        let oversized = InputFrame::I420 {
            frame: I420Frame {
                width: 1,
                height: 1,
                timestamp_us: 0,
                rotation_degrees: 0,
                data: vec![0; MAX_FRAME_BYTES + 1],
            },
        };
        assert!(matches!(
            source.submit(oversized, control.clone()).await,
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        for _ in 0..MEDIA_COMMANDS {
            let (response, _) = oneshot::channel();
            source
                .inner
                .media
                .try_send(MediaCommand::Publication(Submission {
                    control: control.clone(),
                    slot: source.inner.slot.clone(),
                    identity: source.identity(),
                    frame: pcm(),
                    response,
                }))
                .unwrap();
        }
        assert!(matches!(
            source.submit(pcm(), control.clone()).await,
            Err(Error::Backpressure)
        ));
        // Native admission currency only, not peer or source preparation.
        let (_agent, mut actor) = Agent::parts(
            config(),
            Host::new(Box::new(PendingHttp(Arc::new(AtomicBool::new(false))))),
            || Ok((rtc::ThreadedRuntime, ())),
        )
        .unwrap();
        let publication = actor
            .claim_publication(agent_core::TrackSpec::Audio {
                track_id: "microphone".into(),
            })
            .unwrap();
        let owner = *actor.publications.keys().next().unwrap();
        let input = actor.register_input(owner).unwrap();
        let feedback = input.feedback();
        let latest_control = |core: &Control| {
            Arc::new(
                std::iter::from_fn(|| core.next_effect())
                    .filter_map(|effect| match effect {
                        Effect::PublicationInput(control) => Some(control),
                        _ => None,
                    })
                    .last()
                    .unwrap(),
            )
        };
        let original = latest_control(&actor.core);
        assert!(actor.input_submission_current(&original));
        for muted in [true, false] {
            actor
                .core
                .resource(agent_core::ResourceCommand::SetPublicationMuted { owner, muted })
                .unwrap();
        }
        let resumed = latest_control(&actor.core);
        assert_ne!(original, resumed);
        assert!(actor.input_submission_current(&resumed));
        let (response, _) = oneshot::channel();
        let mut forged = Submission {
            control: original,
            slot: source.slot().clone(),
            identity: source.identity(),
            frame: pcm(),
            response,
        };
        assert!(!actor.input_submission_current(&forged.control));
        forged.control = resumed.clone();
        assert!(actor.input_submission_current(&forged.control));

        let _replacement = actor.register_input(owner).unwrap();
        let replacement_control = latest_control(&actor.core);
        assert!(input.is_closed());
        assert!(matches!(feedback.try_next(), Some(StreamUpdate::Closed)));
        assert_ne!(
            resumed.operation.input(),
            replacement_control.operation.input()
        );
        assert!(!actor.input_submission_current(&forged.control));
        forged.control = replacement_control.clone();
        assert!(actor.input_submission_current(&forged.control));
        actor.inputs[&owner].lease.upgrade().unwrap().closed.close();
        assert!(
            actor
                .core
                .publication_input_control_current(&replacement_control)
        );
        assert!(!actor.input_submission_current(&forged.control));

        let current = actor.register_input(owner).unwrap();
        forged.control = latest_control(&actor.core);
        assert!(actor.input_submission_current(&forged.control));
        actor.publications[&owner].upgrade().unwrap().closed.close();
        assert!(
            actor
                .core
                .publication_input_control_current(&forged.control)
        );
        assert!(!actor.input_submission_current(&forged.control));
        assert!(publication.is_closed());
        assert!(!current.is_closed());

        source.inner.closed.close();
        assert!(matches!(
            source.submit(pcm(), control).await,
            Err(Error::Closed)
        ));
        assert!(matches!(source.capture_time_us().await, Err(Error::Closed)));

        // Queue capture and Core authority only, not native parameter acceptance.
        let producer = actor
            .create_producer(Some(VideoSourceConfig::default()))
            .unwrap();
        let producer_owner = *actor.producers.keys().next().unwrap();
        let publication = actor
            .claim_publication(agent_core::TrackSpec::Video {
                track_id: "encoder".into(),
            })
            .unwrap();
        let _pipe = producer.pipe_to(&publication).unwrap();
        let attachment = actor.commands.try_recv().unwrap();
        actor.command(attachment);
        let owner = publication.inner.owner;
        let original = latest_control(&actor.core);
        let physical = PhysicalSource {
            inner: Arc::new(SourceLease {
                slot: MediaSlot::LocalVideo("v0".into()),
                identity: SourceIdentity {
                    generation: 17,
                    source: 99,
                },
                closed: Arc::new(Signal::default()),
                leases_changed: actor.leases_changed.clone(),
                commands: actor.command_tx.clone(),
                media: actor.media_tx.clone(),
            }),
        };
        actor.producers[&producer_owner].bind_target(publication::InputTarget {
            source: physical.clone(),
            control: original.clone(),
        });
        let mut limits = Box::pin(producer.set_limits(vec![EncodingLimits {
            max_bitrate_bps: Some(200_000),
            max_framerate: Some(30.0),
        }]));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(limits.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        let command = actor.commands.try_recv().unwrap();
        let Command::Limits {
            control,
            identity,
            slot,
            ..
        } = &command
        else {
            panic!("captured limit command");
        };
        assert_eq!(control, &original);
        assert_eq!(identity, &physical.identity());
        assert_eq!(slot, physical.slot());
        for muted in [true, false] {
            actor
                .core
                .resource(agent_core::ResourceCommand::SetPublicationMuted { owner, muted })
                .unwrap();
        }
        let resumed = latest_control(&actor.core);
        actor.producers[&producer_owner].bind_target(publication::InputTarget {
            source: physical,
            control: resumed.clone(),
        });
        assert!(actor.input_submission_current(&resumed));
        assert!(!actor.input_submission_current(control));
        actor.command(command);
        assert!(matches!(limits.await, Err(Error::Closed)));
    }

    #[test]
    fn one_media_drain_turn_and_drop_notice_fit_the_observation_queue() {
        let (sender, mut receiver) = broadcast::channel(STREAM_FRAMES);
        // Queue arithmetic only. These updates are not native loss evidence.
        for index in 0..FRAME_BUDGET {
            sender
                .send(MediaStreamUpdate::NativeDropped {
                    skipped: index as u64,
                })
                .unwrap();
        }
        sender
            .send(MediaStreamUpdate::NativeDropped { skipped: u64::MAX })
            .unwrap();
        for index in 0..FRAME_BUDGET {
            assert!(matches!(
                receiver.try_recv(),
                Ok(MediaStreamUpdate::NativeDropped { skipped }) if skipped == index as u64
            ));
        }
        assert!(matches!(
            receiver.try_recv(),
            Ok(MediaStreamUpdate::NativeDropped { skipped: u64::MAX })
        ));
    }

    #[test]
    fn combined_media_turn_and_both_drop_notices_fit_the_unchanged_queue() {
        let (sender, mut receiver) = broadcast::channel(STREAM_FRAMES);
        // Queue arithmetic only, not simulated native frames or loss evidence.
        for index in 0..COMBINED_FRAME_BUDGET {
            sender
                .send(MediaStreamUpdate::NativeDropped {
                    skipped: index as u64,
                })
                .unwrap();
        }
        sender
            .send(MediaStreamUpdate::NativeDropped { skipped: u64::MAX })
            .unwrap();
        sender
            .send(MediaStreamUpdate::NativeDecodedDropped { skipped: u64::MAX })
            .unwrap();
        for index in 0..COMBINED_FRAME_BUDGET {
            assert!(
                matches!(receiver.try_recv(), Ok(MediaStreamUpdate::NativeDropped { skipped }) if skipped == index as u64)
            );
        }
        assert!(matches!(
            receiver.try_recv(),
            Ok(MediaStreamUpdate::NativeDropped { skipped: u64::MAX })
        ));
        assert!(matches!(
            receiver.try_recv(),
            Ok(MediaStreamUpdate::NativeDecodedDropped { skipped: u64::MAX })
        ));
    }

    // These are synthetic owned application values for queue/lifetime checks,
    // not decoded media injected into an RTC or an SFU acceptance scenario.
    #[tokio::test]
    async fn retiring_a_stream_clears_queued_frames_without_invalidating_returned_values() {
        let (sender, receiver) = broadcast::channel(STREAM_FRAMES);
        let mut sibling = sender.subscribe();
        let (commands, _) = mpsc::channel(COMMANDS);
        let lease = Arc::new(StreamLease {
            closed: Arc::new(Signal::default()),
            leases_changed: Arc::new(Notify::new()),
            receiver: Mutex::new(Some(receiver)),
        });
        let stream = RemoteMedia {
            observation: None,
            slot: MediaSlot::RemoteAudio(0),
            generation: 1,
            receiver: 7,
            lease: lease.clone(),
            commands,
        };
        let frame = RemoteFrame {
            track: NativeReceiverInfo {
                generation: 1,
                receiver: 7,
                publication_id: "native-track".into(),
                mid: "4".into(),
                media_index: 4,
            },
            metadata: FrameMetadata::default(),
            frame: OutputFrame::Pcm {
                sample_rate_hz: 48_000,
                channels: 1,
                samples: vec![13, 17],
            },
        };
        sender
            .send(MediaStreamUpdate::Frame {
                frame: frame.clone(),
            })
            .unwrap();
        let returned = match stream.next().await {
            MediaStreamUpdate::Frame { frame } => frame,
            other => panic!("expected owned frame, got {other:?}"),
        };
        sender
            .send(MediaStreamUpdate::Frame {
                frame: frame.clone(),
            })
            .unwrap();
        stream.close().await;
        assert!(matches!(stream.next().await, MediaStreamUpdate::Closed));
        assert!(lease.receiver.lock().await.is_none());
        assert_eq!(sender.receiver_count(), 1);
        for _ in 0..2 {
            assert!(matches!(
                sibling.recv().await,
                Ok(MediaStreamUpdate::Frame { .. })
            ));
        }
        assert_eq!(sender.len(), 0);
        assert_eq!(returned, frame);
        assert!(matches!(
            stream.request_keyframe().await,
            Err(Error::Closed)
        ));
    }

    #[test]
    fn public_handles_are_send_and_sync_without_moving_a_managed_engine() {
        fn handles<T: Send + Sync>() {}
        handles::<Agent>();
        handles::<Publication>();
        handles::<PublicationInput>();
        handles::<RemoteMedia>();
    }
}
