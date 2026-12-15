use super::*;
use agent_core::{DataDelivery, DataUpdate, ResourceCommand, ResourceResult, TrackSpec};

#[derive(Clone)]
struct DataAddress {
    spec: TrackSpec,
    commands: mpsc::Sender<Command>,
    core: Control,
    closed: Arc<Signal>,
    finished: Arc<Signal>,
}

impl DataAddress {
    fn with_delivery(&self, delivery: DataDelivery) -> Self {
        Self {
            spec: TrackSpec::Data {
                track_id: self.spec.track_id().into(),
                delivery,
            },
            ..self.clone()
        }
    }
}

#[derive(Clone)]
pub struct LocalDataTrack {
    address: DataAddress,
}

impl LocalDataTrack {
    pub(crate) fn publish_with_delivery(
        &self,
        delivery: DataDelivery,
    ) -> Result<DataPublication, Error> {
        Self {
            address: self.address.with_delivery(delivery),
        }
        .publish()
    }

    pub fn publish(&self) -> Result<DataPublication, Error> {
        if self.address.closed.is_closed() || self.address.finished.is_closed() {
            return Err(Error::Closed);
        }
        let ResourceResult::Owned { owner } =
            self.address
                .core
                .resource(ResourceCommand::DeclareDataPublication {
                    spec: self.address.spec.clone(),
                })?
        else {
            return Err(Error::Rtc("Core did not reserve a data publication".into()));
        };
        let observer = match self.address.core.observe_resource(
            owner,
            agent_core::observer::ResourceObservers::data_publication,
        ) {
            Ok(observer) => observer,
            Err(error) => {
                let _ = self
                    .address
                    .core
                    .resource(ResourceCommand::Release { owner });
                return Err(error);
            }
        };
        Ok(DataPublication {
            inner: Arc::new(DataPublicationLease {
                owner,
                address: self.address.clone(),
                observer,
                closed: Signal::default(),
            }),
        })
    }
}

struct DataPublicationLease {
    owner: u64,
    address: DataAddress,
    observer: agent_core::observer::DataPublicationStateObserver,
    closed: Signal,
}

impl Drop for DataPublicationLease {
    fn drop(&mut self) {
        self.closed.close();
        let _ = self
            .address
            .core
            .resource(ResourceCommand::Release { owner: self.owner });
        self.address.core.changed.notify_one();
    }
}

#[derive(Clone)]
pub struct DataPublication {
    inner: Arc<DataPublicationLease>,
}

impl DataPublication {
    pub fn state(&self) -> agent_core::ffi::DataPublicationState {
        self.inner.address.core.state();
        self.inner.observer.state()
    }

    pub fn updates(
        &self,
    ) -> Result<agent_core::observer::DataPublicationUpdates, agent_core::observer::ObserverLimit>
    {
        self.state();
        self.inner.observer.updates()
    }

    pub async fn send(&self, data: Vec<u8>) -> Result<(), Error> {
        if self.inner.closed.is_closed()
            || self.inner.address.closed.is_closed()
            || self.inner.address.finished.is_closed()
        {
            return Err(Error::Closed);
        }
        let receipt = self
            .inner
            .address
            .core
            .begin_owned_data_send(self.inner.owner, data.len())?;
        let (response, result) = oneshot::channel();
        self.inner
            .address
            .commands
            .send(Command::SendOwnedData {
                receipt,
                data,
                response,
            })
            .await
            .map_err(|_| Error::Closed)?;
        result.await.map_err(|_| Error::Closed)?
    }

    pub fn close(&self) -> Result<(), Error> {
        if self.inner.closed.is_closed() {
            return Ok(());
        }
        self.inner.closed.close();
        self.inner.address.core.resource(ResourceCommand::Release {
            owner: self.inner.owner,
        })?;
        self.inner.address.core.changed.notify_one();
        Ok(())
    }
}

#[derive(Clone)]
pub struct RoomRef {
    name: String,
    commands: mpsc::Sender<Command>,
    core: Control,
    closed: Arc<Signal>,
    finished: Arc<Signal>,
}

pub(crate) struct MediaCollection {
    owner: agent_core::TrackOwner,
    core: Control,
    pub(crate) observer: agent_core::observer::MediaCollectionObserver,
}

impl MediaCollection {
    pub(crate) fn close(&self) {
        self.core
            .external(|core| core.close_subscription_selector(self.owner));
    }
}

impl Drop for MediaCollection {
    fn drop(&mut self) {
        self.close();
    }
}

impl RoomRef {
    pub(crate) fn media_collection(
        &self,
        kind: agent_core::SelectorTrackKind,
        filter: agent_core::TrackFilter,
    ) -> Result<MediaCollection, Error> {
        if self.closed.is_closed() || self.finished.is_closed() {
            return Err(Error::Closed);
        }
        let owner = self
            .core
            .external(|core| core.open_media_collection(self.name.clone(), kind, filter))
            .map_err(Error::Operation)?;
        match self.core.observe_resource(
            owner.id(),
            agent_core::observer::ResourceObservers::media_collection,
        ) {
            Ok(observer) => Ok(MediaCollection {
                owner,
                core: self.core.clone(),
                observer,
            }),
            Err(error) => {
                self.core
                    .external(|core| core.close_subscription_selector(owner));
                Err(error)
            }
        }
    }

    pub(super) fn check_admitted_media(
        &self,
        admission: &agent_core::AdmittedMedia,
    ) -> Result<(), Error> {
        if self.closed.is_closed() || self.finished.is_closed() {
            return Err(Error::Closed);
        }
        if !self.core.admitted_media_current(admission) {
            return Err(Error::Operation(agent_core::ffi::ErrorInfo::new(
                agent_core::ffi::ErrorCode::Replaced,
                "Collection track admission has ended",
            )));
        }
        Ok(())
    }

    pub(crate) async fn observe_admitted_media(
        &self,
        admission: agent_core::AdmittedMedia,
        mode: ReceiveMode,
    ) -> Result<RemoteMedia, Error> {
        let (response, result) = oneshot::channel();
        self.commands
            .send(Command::ObserveAdmittedMedia {
                admission,
                mode,
                response,
            })
            .await
            .map_err(|_| Error::Closed)?;
        result.await.map_err(|_| Error::Closed)?
    }

    pub(crate) fn subscribe_data(
        &self,
        filter: agent_core::TrackFilter,
    ) -> Result<DataReceiver, Error> {
        DataReceiver::subscribe(
            &self.core,
            &self.closed,
            &self.finished,
            ResourceCommand::OpenDataSet {
                room: self.name.clone(),
                filter,
            },
        )
    }

    pub fn watch(&self, config: agent_core::ffi::WatchConfig) -> Result<super::Watch, Error> {
        if self.closed.is_closed() || self.finished.is_closed() {
            return Err(Error::Closed);
        }
        let watch = super::Watch::new(self.name.clone(), config, self.core.clone())?;
        if self.closed.is_closed() || self.finished.is_closed() {
            return Err(Error::Closed);
        }
        Ok(watch)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn participant(&self, id: String) -> Result<Participant, Error> {
        agent_core::validate_participant_id(&id)
            .map_err(|error| Error::Core(agent_core::AgentError::InvalidResource(error.into())))?;
        Ok(Participant {
            room: self.name.clone(),
            id,
            commands: self.commands.clone(),
            core: self.core.clone(),
            closed: self.closed.clone(),
            finished: self.finished.clone(),
        })
    }
}

#[derive(Clone)]
pub struct Participant {
    room: String,
    id: String,
    pub(super) commands: mpsc::Sender<Command>,
    pub(super) core: Control,
    pub(super) closed: Arc<Signal>,
    pub(super) finished: Arc<Signal>,
}

impl Participant {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub(super) fn source(&self, track_id: String) -> agent_core::TrackSelector {
        agent_core::TrackSelector {
            room: self.room.clone(),
            participant_id: self.id.clone(),
            track_id,
        }
    }

    pub fn data(&self, track_id: String) -> Result<RemoteDataTrack, Error> {
        let source = self.source(track_id);
        source
            .validate()
            .map_err(|error| Error::Core(agent_core::AgentError::InvalidResource(error.into())))?;
        Ok(RemoteDataTrack {
            participant: self.clone(),
            source,
        })
    }
}

#[derive(Clone)]
pub struct RemoteDataTrack {
    participant: Participant,
    source: agent_core::TrackSelector,
}

impl RemoteDataTrack {
    pub fn subscribe(&self) -> Result<DataReceiver, Error> {
        DataReceiver::subscribe(
            &self.participant.core,
            &self.participant.closed,
            &self.participant.finished,
            ResourceCommand::ReceiveInheritedData {
                source: self.source.clone(),
            },
        )
    }
}

fn data_address(
    commands: &mpsc::Sender<Command>,
    core: &Control,
    closed: &Arc<Signal>,
    finished: &Arc<Signal>,
    track_id: String,
    delivery: DataDelivery,
) -> Result<DataAddress, Error> {
    let spec = TrackSpec::Data { track_id, delivery };
    spec.validate()
        .map_err(|error| Error::Core(agent_core::AgentError::InvalidResource(error.into())))?;
    Ok(DataAddress {
        spec,
        commands: commands.clone(),
        core: core.clone(),
        closed: closed.clone(),
        finished: finished.clone(),
    })
}

impl Agent {
    pub fn data(&self, track_id: String, delivery: DataDelivery) -> Result<LocalDataTrack, Error> {
        Ok(LocalDataTrack {
            address: data_address(
                &self.commands,
                &self.core,
                &self.lease.close,
                &self.lease.finished,
                track_id,
                delivery,
            )?,
        })
    }

    // Inert lookups remain valid after close; acquisition checks the lease.
    pub fn room(&self, name: String) -> Result<RoomRef, Error> {
        agent_core::validate_room_name(&name)
            .map_err(|error| Error::Core(agent_core::AgentError::InvalidResource(error.into())))?;
        Ok(RoomRef {
            name,
            commands: self.commands.clone(),
            core: self.core.clone(),
            closed: self.lease.close.clone(),
            finished: self.lease.finished.clone(),
        })
    }
}

struct ChannelLease {
    owner: u64,
    core: Control,
    closed: AtomicBool,
    finished: Arc<Signal>,
    ready: Arc<Notify>,
    reader: Mutex<()>,
}

impl ChannelLease {
    fn open(
        core: &Control,
        closed: &Signal,
        finished: &Arc<Signal>,
        command: ResourceCommand,
    ) -> Result<Self, Error> {
        if closed.is_closed() || finished.is_closed() {
            return Err(Error::Closed);
        }
        let ResourceResult::Owned { owner } = core.resource(command)? else {
            return Err(Error::Rtc("Core did not allocate a channel owner".into()));
        };
        let lease = Self {
            owner,
            core: core.clone(),
            closed: AtomicBool::new(false),
            finished: finished.clone(),
            ready: core.register_reader(owner),
            reader: Mutex::new(()),
        };
        if closed.is_closed() || finished.is_closed() {
            return Err(Error::Closed);
        }
        core.changed.notify_one();
        Ok(lease)
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.finished.is_closed()
    }

    fn close(&self) -> Result<(), Error> {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let released = self
                .core
                .resource(ResourceCommand::Release { owner: self.owner });
            self.core.changed.notify_one();
            released?;
        }
        Ok(())
    }

    fn reserve_reader(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, Error> {
        self.reader.try_lock().map_err(|_| {
            Error::Operation(agent_core::ffi::ErrorInfo::new(
                agent_core::ffi::ErrorCode::Conflict,
                "A channel read is already pending",
            ))
        })
    }
    async fn next<T>(
        &self,
        read: impl Fn() -> Result<Option<T>, Error>,
    ) -> Result<Option<T>, Error> {
        loop {
            if self.is_closed() {
                return Ok(None);
            }
            let result = read();
            if self.is_closed() {
                return Ok(None);
            }
            if !matches!(result, Ok(None)) {
                return result;
            }
            tokio::select! {
                () = self.ready.notified() => {},
                () = self.finished.wait() => return Ok(None),
            }
        }
    }

    async fn packet(&self) -> Result<Option<agent_core::PacketEvent>, Error> {
        let _reader = self.reserve_reader()?;
        self.next(|| {
            match self
                .core
                .resource(ResourceCommand::ReadPacket { owner: self.owner })?
            {
                ResourceResult::Packet(event) => Ok(event),
                _ => Err(Error::Rtc("Core did not return a packet event".into())),
            }
        })
        .await
    }
}

impl Drop for ChannelLease {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

struct DataLease {
    channel: ChannelLease,
    observer: agent_core::observer::DataSubscriptionStateObserver,
    failure: std::sync::OnceLock<Error>,
}

#[derive(Clone)]
pub struct DataReceiver {
    inner: Arc<DataLease>,
}

impl DataReceiver {
    fn subscribe(
        core: &Control,
        closed: &Signal,
        finished: &Arc<Signal>,
        command: ResourceCommand,
    ) -> Result<Self, Error> {
        let channel = ChannelLease::open(core, closed, finished, command)?;
        let observer = core.observe_resource(
            channel.owner,
            agent_core::observer::ResourceObservers::data_subscription,
        )?;
        Ok(Self {
            inner: Arc::new(DataLease {
                channel,
                observer,
                failure: std::sync::OnceLock::new(),
            }),
        })
    }

    #[cfg(test)]
    pub(super) fn owner(&self) -> u64 {
        self.inner.channel.owner
    }

    pub fn state(&self) -> agent_core::ffi::DataSubscriptionState {
        self.inner.channel.core.state();
        self.inner.observer.state()
    }

    pub fn updates(
        &self,
    ) -> Result<agent_core::observer::DataSubscriptionUpdates, agent_core::observer::ObserverLimit>
    {
        self.state();
        self.inner.observer.updates()
    }

    pub fn is_closed(&self) -> bool {
        self.inner.channel.is_closed()
    }

    pub async fn next(&self) -> Result<DataUpdate, Error> {
        let _reader = self.inner.channel.reserve_reader()?;
        if let Some(error) = self.inner.failure.get() {
            return Err(error.clone());
        }
        let lease = &self.inner.channel;
        let event = lease
            .next(|| {
                match lease
                    .core
                    .resource(ResourceCommand::ReadData { owner: lease.owner })
                {
                    Ok(ResourceResult::Event { event }) => Ok(event),
                    result => Err(self
                        .inner
                        .observer
                        .state()
                        .terminal_error
                        .map(Error::Operation)
                        .or_else(|| result.err().map(Error::Core))
                        .unwrap_or_else(|| Error::Rtc("Core did not return a data event".into()))),
                }
            })
            .await;
        match event {
            Ok(Some(event)) => Ok(DataUpdate::Event { event }),
            Ok(None) => self
                .inner
                .observer
                .state()
                .terminal_error
                .map_or(Ok(DataUpdate::Closed), |error| Err(Error::Operation(error))),
            Err(error) => {
                let _ = self.inner.failure.set(error.clone());
                let _ = lease.close();
                Err(error)
            }
        }
    }

    pub async fn close(&self) -> Result<(), Error> {
        self.inner.channel.close()
    }
}

impl LocalDataTrack {
    pub fn publish_packets(
        &self,
        options: agent_core::ffi::PacketPublishOptions,
    ) -> Result<PacketPublication, Error> {
        let intent = options
            .publication(self.address.spec.track_id().to_owned())
            .map_err(Error::Operation)?;
        Ok(PacketPublication(Arc::new(ChannelLease::open(
            &self.address.core,
            &self.address.closed,
            &self.address.finished,
            ResourceCommand::OpenPackets { intent },
        )?)))
    }
}

impl RemoteDataTrack {
    pub fn subscribe_packets(
        &self,
        decode_target: Option<u32>,
    ) -> Result<PacketSubscription, Error> {
        let intent = agent_core::PacketIntent::Subscribe(agent_core::OpaqueSubscription {
            source: self.source.clone(),
            decode_target,
        });
        Ok(PacketSubscription(Arc::new(ChannelLease::open(
            &self.participant.core,
            &self.participant.closed,
            &self.participant.finished,
            ResourceCommand::OpenPackets { intent },
        )?)))
    }
}

#[derive(Clone)]
pub struct PacketPublication(Arc<ChannelLease>);
impl PacketPublication {
    pub fn submit(
        &self,
        packet: agent_core::PacketPayload,
    ) -> Result<Option<agent_core::ffi::RejectedPacket>, Error> {
        if self.0.is_closed() {
            return Ok(Some(agent_core::ffi::RejectedPacket {
                packet,
                reason: agent_core::ffi::ErrorCode::Closed,
            }));
        }
        let result = self.0.core.resource(ResourceCommand::SubmitPacket {
            owner: self.0.owner,
            packet,
        })?;
        let rejected =
            agent_core::ffi::RejectedPacket::from_submission(result).map_err(Error::Operation)?;
        if rejected.is_none() {
            self.0.core.changed.notify_one();
        }
        Ok(rejected)
    }
    pub async fn next(&self) -> Result<Option<agent_core::PacketEvent>, Error> {
        self.0.packet().await
    }
    pub fn close(&self) -> Result<(), Error> {
        self.0.close()
    }
}

#[derive(Clone)]
pub struct PacketSubscription(Arc<ChannelLease>);
impl PacketSubscription {
    pub fn request_refresh(&self) -> Result<(), Error> {
        if self.0.is_closed() {
            return Err(Error::Closed);
        }
        self.0.core.resource(ResourceCommand::RequestRefresh {
            owner: self.0.owner,
        })?;
        self.0.core.changed.notify_one();
        Ok(())
    }
    pub async fn next(&self) -> Result<Option<agent_core::PacketEvent>, Error> {
        self.0.packet().await
    }
    pub fn close(&self) -> Result<(), Error> {
        self.0.close()
    }
}
