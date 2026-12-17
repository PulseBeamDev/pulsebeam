use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use futures_channel::oneshot;

use crate::channel::{self, mpsc, mpsc::TrySendError as MpscTrySendError};

#[cfg(test)]
use agent_core::Snapshot;
use agent_core::ffi::{ErrorCode, ErrorInfo};
use agent_core::{
    Agent, AgentCommand, AgentConfig, AgentError, Effect, Generation, HostEvent, Notification,
    TimerEvent, TimerId,
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum DataSendError {
    #[error(transparent)]
    Admission(#[from] AgentError),
    #[error(transparent)]
    Delivery(#[from] agent_core::DataSendFailure),
    #[error("data send runtime is closed")]
    Closed,
}

mod catalog;
#[cfg(test)]
mod resource_state;
use agent_core::observer::ResourceObservers;
pub(crate) type ResourceNotification = Box<dyn FnOnce()>;

type DataSendCompletion = oneshot::Sender<Result<(), DataSendError>>;

#[derive(Default)]
pub(crate) struct Turn {
    pub(crate) effects: Vec<Effect>,
    pub(crate) notifications: Vec<Notification>,
    agent_state: Option<(u64, agent_core::ffi::AgentState)>,
    resources: Vec<agent_core::observer::ResourceNotification>,
    pub(crate) watches: Vec<catalog::WatchProjection>,
    pub(crate) error: Option<AgentError>,
    logs: Vec<agent_core::DeferredLog>,
}

struct Control {
    agent: RefCell<Agent>,
    accepting: Cell<bool>,
    aborted: Cell<bool>,
    wake_pending: Cell<bool>,
    resource_observers: RefCell<ResourceObservers>,
    watch_owners: catalog::WatchOwners,
}

pub(crate) struct Driver {
    control: Rc<Control>,
    published_version: Option<u64>,
}

impl Driver {
    pub(crate) fn new(config: AgentConfig) -> Result<Self, AgentError> {
        let mut agent = Agent::new(config)?;
        agent.defer_logs();
        Ok(Self {
            control: Rc::new(Control {
                agent: RefCell::new(agent),
                accepting: Cell::new(true),
                aborted: Cell::new(false),
                wake_pending: Cell::new(false),
                resource_observers: RefCell::default(),
                watch_owners: RefCell::new(BTreeMap::new()),
            }),
            published_version: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Snapshot {
        self.control.agent.borrow().snapshot().clone()
    }

    fn handle_event(&mut self, event: HostEvent, now: Duration) -> Turn {
        let error = self.control.agent.borrow_mut().handle_at(event, now).err();
        self.finish_turn(error)
    }

    fn send_data(
        &mut self,
        receipt: agent_core::DataSendReceipt,
        payload: Vec<u8>,
        now: Duration,
    ) -> (Result<agent_core::OperationId, AgentError>, Turn) {
        let result = self
            .control
            .agent
            .borrow_mut()
            .send_owned_data_at(receipt, payload, now)
            .0;
        let turn = self.finish_turn(None);
        (result, turn)
    }

    pub(crate) fn resource(
        &mut self,
        command: agent_core::ResourceCommand,
    ) -> (Result<agent_core::ResourceResult, AgentError>, Turn) {
        let releasing = match &command {
            agent_core::ResourceCommand::Release { owner } => Some(*owner),
            _ => None,
        };
        let released = releasing.map(|owner| {
            self.control
                .resource_observers
                .borrow_mut()
                .prepare_release(&self.control.agent.borrow(), owner)
        });
        let result = self.control.agent.borrow_mut().resource(command);
        let mut turn = self.finish_turn(None);
        if let Some(released) = released {
            turn.resources.extend(released);
        }
        (result, turn)
    }

    fn finish_turn(&mut self, error: Option<AgentError>) -> Turn {
        let mut agent = self.control.agent.borrow_mut();
        let mut effects = Vec::new();
        while let Some(effect) = agent.next_effect() {
            effects.push(effect);
        }

        let watches = self.control.collect_catalog_states(&agent);
        let mut notifications = Vec::new();
        while let Some(notification) = agent.next_notification() {
            notifications.push(notification);
        }

        let resources = self
            .control
            .resource_observers
            .borrow_mut()
            .prepare(&agent, false);
        let version = agent.snapshot().version;
        let agent_state = if self.published_version == Some(version) {
            None
        } else {
            self.published_version = Some(version);
            Some((version, agent.snapshot().into()))
        };

        Turn {
            effects,
            notifications,
            agent_state,
            resources,
            watches,
            error,
            logs: agent.drain_logs(),
        }
    }
}

pub(crate) trait Host {
    fn monotonic_time(&self) -> Duration;
    fn publish_agent_state(&self, version: u64, state: agent_core::ffi::AgentState);
    fn publish_turn(&self, turn: &Turn);
    fn execute_effect(&self, effect: Effect);
    fn shutdown(&self);
    fn publication_claimed(
        &self,
        _owner: u64,
        _slot: &str,
        _kind: agent_core::MediaKind,
        _after_generation: Option<Generation>,
    ) {
    }
    fn resource_released(&self, _owner: u64) {}
    fn prepare_pipe_close(&self, _owner: u64) {}
    fn prepare_catalog_state(
        &self,
        _owner: u64,
        _state: &agent_core::ffi::WatchState,
        _closing: bool,
    ) -> Option<ResourceNotification> {
        None
    }
    fn publication_input_state(&self, _state: &agent_core::PublicationInputState) {}
    fn notify_prepared_pipe_states(&self) {}
    fn progress_receiver_preferences(&self) {}
}

#[derive(Debug)]
pub(crate) enum Message {
    CoreChanged,
    SetLogLevel(agent_core::LogLevel),
    DataSend {
        receipt: agent_core::DataSendReceipt,
        payload: Vec<u8>,
        completion: DataSendCompletion,
    },
    Resource {
        command: agent_core::ResourceCommand,
        completion: oneshot::Sender<Result<agent_core::ResourceResult, AgentError>>,
    },
}

impl Message {
    fn abort(self) {
        match self {
            Self::DataSend { completion, .. } => {
                let _ = completion.send(Err(DataSendError::Closed));
            }
            Self::Resource { completion, .. } => {
                let _ = completion.send(Err(resource_closed()));
            }
            _ => (),
        }
    }
}

fn resource_closed() -> AgentError {
    AgentError::OperationFailed(ErrorInfo::new(ErrorCode::Closed, "Actor is not running"))
}

#[derive(Clone)]
pub(crate) struct ActorHandle {
    control: Rc<Control>,
    sender: mpsc::Sender<Message>,
    on_work: Option<Rc<dyn Fn()>>,
}

impl ActorHandle {
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Snapshot {
        self.control.agent.borrow().snapshot().clone()
    }

    pub(crate) fn join(&self, room: String) -> Result<(), ErrorInfo> {
        self.intent(AgentCommand::Join(room))
    }

    pub(crate) fn renew(&self, token: String) -> Result<(), ErrorInfo> {
        self.intent(AgentCommand::RenewAuthorization(token))
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn leave(&self) -> Result<(), ErrorInfo> {
        self.intent(AgentCommand::LeaveRoom)
    }

    fn accepted_work(&self) {
        if let Some(on_work) = &self.on_work {
            on_work();
        }
    }

    fn intent(&self, command: AgentCommand) -> Result<(), ErrorInfo> {
        if !self.control.accepting.get() || self.sender.is_closed() {
            return Err(ErrorInfo::new(
                ErrorCode::Closed,
                "Browser runtime is closed",
            ));
        }
        self.control
            .agent
            .borrow_mut()
            .command(command)
            .map_err(|error| ErrorInfo::from(&error))?;
        self.schedule_core_change()
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn agent_state(&self) -> (u64, agent_core::ffi::AgentState) {
        let agent = self.control.agent.borrow();
        let snapshot = agent.snapshot();
        (snapshot.version, snapshot.into())
    }

    #[cfg(any(test, target_arch = "wasm32"))]
    pub(crate) fn observe_resource<T>(
        &self,
        owner: u64,
        observe: impl FnOnce(&mut ResourceObservers, &Agent, u64) -> Result<T, AgentError>,
    ) -> Result<T, ErrorInfo> {
        observe(
            &mut self.control.resource_observers.borrow_mut(),
            &self.control.agent.borrow(),
            owner,
        )
        .map_err(|error| ErrorInfo::from(&error))
    }

    #[cfg(all(target_arch = "wasm32", feature = "uniffi"))]
    pub(crate) fn admitted_media_current(&self, admission: &agent_core::AdmittedMedia) -> bool {
        self.control
            .agent
            .borrow()
            .admitted_media_current(admission)
    }

    #[cfg(all(target_arch = "wasm32", feature = "uniffi"))]
    pub(crate) fn exact_subscription_receiver(
        &self,
        owner: u64,
    ) -> Option<agent_core::MediaObservationTarget> {
        self.control
            .agent
            .borrow()
            .exact_subscription_receiver(owner)
    }

    #[cfg(all(target_arch = "wasm32", feature = "uniffi"))]
    pub(crate) fn prepare_audio_receiver_preference(&self, owner: u64) -> Result<(), ErrorInfo> {
        self.control
            .agent
            .borrow()
            .audio_subscription_state(owner)
            .map_err(|error| ErrorInfo::from(&error))?;
        self.schedule_core_change()
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn prepare_resources(
        &self,
        closing: bool,
    ) -> Vec<agent_core::observer::ResourceNotification> {
        self.control
            .resource_observers
            .borrow_mut()
            .prepare(&self.control.agent.borrow(), closing)
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn prepare_owner(
        &self,
        owner: u64,
    ) -> Vec<agent_core::observer::ResourceNotification> {
        self.control
            .resource_observers
            .borrow_mut()
            .prepare_owner(&self.control.agent.borrow(), owner)
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn prepare_release(
        &self,
        owner: u64,
    ) -> Vec<agent_core::observer::ResourceNotification> {
        self.control
            .resource_observers
            .borrow_mut()
            .prepare_release(&self.control.agent.borrow(), owner)
    }

    /// Synchronously reserve a local resource while preserving actor acceptance.
    /// CoreChanged is coalesced, and every actor turn projects the current Core.
    pub(crate) fn resource_now(
        &self,
        command: agent_core::ResourceCommand,
    ) -> Result<agent_core::ResourceResult, agent_core::ffi::ErrorInfo> {
        if !self.control.accepting.get() || self.sender.is_closed() {
            return Err(agent_core::ffi::ErrorInfo::new(
                agent_core::ffi::ErrorCode::Closed,
                "Actor is not running",
            ));
        }
        let result = self
            .control
            .agent
            .borrow_mut()
            .resource(command)
            .map_err(|error| agent_core::ffi::ErrorInfo::from(&error))?;
        self.schedule_core_change()?;
        Ok(result)
    }

    #[cfg(all(target_arch = "wasm32", feature = "uniffi"))]
    pub(crate) fn read_packet(
        &self,
        owner: u64,
    ) -> Result<Option<agent_core::PacketEvent>, agent_core::ffi::ErrorInfo> {
        match self
            .control
            .agent
            .borrow_mut()
            .resource(agent_core::ResourceCommand::ReadPacket { owner })
            .map_err(|error| agent_core::ffi::ErrorInfo::from(&error))?
        {
            agent_core::ResourceResult::Packet(event) => Ok(event),
            _ => Err(agent_core::ffi::ErrorInfo::new(
                agent_core::ffi::ErrorCode::Internal,
                "Unexpected packet read result",
            )),
        }
    }

    #[cfg(all(target_arch = "wasm32", feature = "uniffi"))]
    pub(crate) fn read_owned_data(
        &self,
        owner: u64,
    ) -> Result<Option<agent_core::DataEvent>, agent_core::ffi::ErrorInfo> {
        match self
            .control
            .agent
            .borrow_mut()
            .resource(agent_core::ResourceCommand::ReadData { owner })
            .map_err(|error| agent_core::ffi::ErrorInfo::from(&error))?
        {
            agent_core::ResourceResult::Event { event } => Ok(event),
            _ => Err(agent_core::ffi::ErrorInfo::new(
                agent_core::ffi::ErrorCode::Internal,
                "Unexpected data read result",
            )),
        }
    }

    pub(crate) fn pipe_state(
        &self,
        input: agent_core::PublicationInputId,
    ) -> Option<agent_core::ffi::PipeState> {
        self.control.agent.borrow().pipe_state(input)
    }

    pub(crate) fn set_log_level(&self, level: agent_core::LogLevel) -> Result<(), String> {
        self.send(Message::SetLogLevel(level))?;
        self.accepted_work();
        Ok(())
    }

    pub(crate) fn send_owned_data(
        &self,
        owner: u64,
        payload: Vec<u8>,
    ) -> Result<oneshot::Receiver<Result<(), DataSendError>>, agent_core::ffi::ErrorInfo> {
        if !self.control.accepting.get() || self.sender.is_closed() {
            return Err(ErrorInfo::new(ErrorCode::Closed, "Data runtime is closed"));
        }
        let receipt = self
            .control
            .agent
            .borrow_mut()
            .begin_owned_data_send(owner, payload.len())
            .map_err(|error| ErrorInfo::from(&error))?;
        let (completion, receiver) = oneshot::channel();
        self.sender
            .try_send(Message::DataSend {
                receipt,
                payload,
                completion,
            })
            .map_err(|error| match error {
                MpscTrySendError::Full(Message::DataSend { receipt, .. }) => {
                    let info = self
                        .control
                        .agent
                        .borrow_mut()
                        .owned_data_mailbox_full(receipt);
                    let _ = self.schedule_core_change();
                    info
                }
                MpscTrySendError::Full(_) => ErrorInfo::new(
                    ErrorCode::CapacityExceeded,
                    "Data operation mailbox is full",
                ),
                MpscTrySendError::Closed(_) => {
                    ErrorInfo::new(ErrorCode::Closed, "Data runtime is closed")
                }
            })?;
        self.accepted_work();
        Ok(receiver)
    }

    pub(crate) async fn send_resource(
        &self,
        command: agent_core::ResourceCommand,
    ) -> Result<oneshot::Receiver<Result<agent_core::ResourceResult, AgentError>>, String> {
        if self.control.aborted.get() {
            return Err("actor is not running".to_owned());
        }
        let (completion, receiver) = oneshot::channel();
        self.sender
            .send(Message::Resource {
                command,
                completion,
            })
            .await
            .map_err(|_| "actor is not running".to_owned())?;
        self.accepted_work();
        Ok(receiver)
    }

    pub(crate) fn handle_host_event(&self, event: HostEvent, now: Duration) -> Result<(), String> {
        if !self.control.accepting.get() || self.sender.is_closed() {
            return Err("actor is not running".into());
        }
        // A completion settles already admitted work. Only the wake competes
        // for mailbox space: every queued command also flushes Core.
        let result = self.control.agent.borrow_mut().handle_at(event, now);
        self.schedule_core_change().map_err(|error| error.message)?;
        result.map_err(|error| format!("core rejected protocol input: {error}"))
    }

    pub(crate) fn abort(&self) {
        self.control.accepting.set(false);
        if !self.control.aborted.replace(true) {
            for message in self.sender.abort() {
                message.abort();
            }
        }
    }

    fn send(&self, message: Message) -> Result<(), String> {
        self.sender.try_send(message).map_err(|error| match error {
            MpscTrySendError::Full(_) => "actor mailbox is full".to_owned(),
            MpscTrySendError::Closed(_) => "actor is not running".to_owned(),
        })
    }
}

pub(crate) struct Actor<H: Host> {
    driver: Driver,
    host: H,
    closed: bool,
    data_sends: BTreeMap<agent_core::OperationId, DataSendCompletion>,
    core_wakes: VecDeque<TimerId>,
}

impl<H: Host> Actor<H> {
    pub(crate) fn new(config: AgentConfig, host: H) -> Result<Self, AgentError> {
        let driver = Driver::new(config)?;

        Ok(Self {
            driver,
            host,
            closed: false,
            data_sends: BTreeMap::new(),
            core_wakes: VecDeque::new(),
        })
    }

    fn handle(&self, sender: mpsc::Sender<Message>) -> ActorHandle {
        ActorHandle {
            control: Rc::clone(&self.driver.control),
            sender,
            on_work: None,
        }
    }

    fn flush_core(&mut self) {
        let turn = self.driver.finish_turn(None);
        self.publish_turn(turn);
    }

    fn event(&mut self, event: HostEvent) {
        if self.closed {
            return;
        }
        let turn = self.driver.handle_event(event, self.host.monotonic_time());
        self.publish_turn(turn);
    }

    fn publish_turn(&mut self, mut turn: Turn) {
        if self.stop_if_aborted() {
            return;
        }
        // Commit the entire turn before any foreign wake can reenter and change Core.
        let watches = turn
            .watches
            .iter()
            .filter_map(|(owner, state, closing)| {
                self.host.prepare_catalog_state(*owner, state, *closing)
            })
            .collect::<Vec<_>>();
        if let Some((version, state)) = turn.agent_state.take() {
            self.host.publish_agent_state(version, state);
        }
        for notification in watches {
            notification();
        }
        for notification in turn.resources.drain(..) {
            notification();
        }
        self.host.notify_prepared_pipe_states();
        for notification in &turn.notifications {
            if let Notification::DataSendFinished { send, error } = notification
                && let Some(completion) = self.data_sends.remove(send)
            {
                let _ = completion.send(
                    error
                        .as_ref()
                        .map_or(Ok(()), |error| Err(DataSendError::Delivery(error.clone()))),
                );
            }
        }

        for effect in turn.effects.drain(..) {
            if self.stop_if_aborted() {
                return;
            }
            match effect {
                Effect::Timer(timer) => {
                    if let Some(timer) = timer.for_host(&mut self.core_wakes) {
                        self.host.execute_effect(Effect::Timer(timer));
                    }
                }
                effect => self.host.execute_effect(effect),
            }
        }

        if self.stop_if_aborted() {
            return;
        }
        self.host.progress_receiver_preferences();
        if !turn.notifications.is_empty() || turn.error.is_some() {
            self.host.publish_turn(&turn);
        }
        for record in turn.logs {
            record.emit();
        }
    }

    fn wake_core(&mut self) -> bool {
        if let Some(timer) = self.core_wakes.pop_front() {
            self.event(HostEvent::Timer(TimerEvent::Fired { timer }));
            true
        } else {
            false
        }
    }

    fn shutdown(&mut self) {
        if self.closed {
            return;
        }

        self.driver.control.accepting.set(false);
        self.closed = true;
        self.core_wakes.clear();
        self.finalize_catalog_watches();
        for (_, completion) in std::mem::take(&mut self.data_sends) {
            let _ = completion.send(Err(DataSendError::Closed));
        }
        self.host.shutdown();
    }

    fn stop_if_aborted(&mut self) -> bool {
        if self.driver.control.aborted.get() {
            self.shutdown();
        }
        self.closed
    }

    fn process(&mut self, message: Message) {
        if self.stop_if_aborted() {
            message.abort();
            return;
        }

        match message {
            Message::CoreChanged => {
                self.driver.control.wake_pending.set(false);
                self.flush_core();
            }
            Message::SetLogLevel(level) => {
                self.driver.control.agent.borrow_mut().set_log_level(level);
                self.flush_core();
            }
            Message::DataSend {
                receipt,
                payload,
                completion,
            } => {
                let (result, turn) =
                    self.driver
                        .send_data(receipt, payload, self.host.monotonic_time());
                match result {
                    Ok(ticket) => {
                        self.data_sends.insert(ticket, completion);
                    }
                    Err(error) => {
                        let _ = completion.send(Err(DataSendError::Admission(error)));
                    }
                }
                self.publish_turn(turn);
            }
            Message::Resource {
                command,
                completion,
            } => {
                let release = match &command {
                    agent_core::ResourceCommand::Release { owner } => Some(*owner),
                    _ => None,
                };
                let publication_kind = match &command {
                    agent_core::ResourceCommand::ClaimPublication { spec, .. } => spec.media_kind(),
                    _ => None,
                };
                let (result, turn) = self.driver.resource(command);
                if let Some(owner) = release {
                    self.host.prepare_pipe_close(owner);
                }
                if let (
                    Some(kind),
                    Ok(agent_core::ResourceResult::Publication {
                        owner,
                        slot,
                        after_generation,
                    }),
                ) = (publication_kind, &result)
                {
                    self.host
                        .publication_claimed(*owner, slot, kind, *after_generation);
                }
                if let Ok(
                    agent_core::ResourceResult::PublicationInput { state, .. }
                    | agent_core::ResourceResult::PublicationInputState(state),
                ) = &result
                {
                    self.host.publication_input_state(state);
                }
                self.publish_turn(turn);
                if self.stop_if_aborted() {
                    let _ = completion.send(Err(resource_closed()));
                } else {
                    if let Some(owner) = release {
                        self.host.resource_released(owner);
                    }
                    let _ = completion.send(result);
                }
            }
        }
    }
}

#[cfg(any(test, target_arch = "wasm32"))]
async fn run_actor<H: Host>(mut actor: Actor<H>, message_rx: mpsc::Receiver<Message>) -> Actor<H> {
    while !actor.stop_if_aborted() {
        if actor.wake_core() && !actor.core_wakes.is_empty() {
            // A rearmed wake must not monopolize the actor or the executor.
            let mut yielded = false;
            std::future::poll_fn(|cx| {
                if yielded {
                    std::task::Poll::Ready(())
                } else {
                    yielded = true;
                    cx.waker().wake_by_ref();
                    std::task::Poll::Pending
                }
            })
            .await;
            if actor.stop_if_aborted() {
                break;
            }
            if let Some(message) = message_rx.try_recv() {
                actor.process(message);
            }
            continue;
        }
        let Some(message) = message_rx.recv().await else {
            break;
        };
        actor.process(message);
    }
    actor.shutdown();
    actor
}

#[cfg(target_arch = "wasm32")]
pub(crate) struct ActorWorker<H: Host> {
    actor: Actor<H>,
    receiver: mpsc::Receiver<Message>,
}

#[cfg(target_arch = "wasm32")]
impl<H: Host + 'static> ActorWorker<H> {
    pub(crate) fn launch(self) {
        wasm_bindgen_futures::spawn_local(async move {
            run_actor(self.actor, self.receiver).await;
        });
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn prepare_actor<H: Host>(
    config: AgentConfig,
    host: H,
    on_work: impl Fn() + 'static,
) -> Result<(ActorHandle, ActorWorker<H>), AgentError> {
    let actor = Actor::new(config, host)?;
    let (sender, receiver) = channel::mpsc::channel(32);
    let mut handle = actor.handle(sender);
    handle.on_work = Some(Rc::new(on_work));
    Ok((handle, ActorWorker { actor, receiver }))
}

#[cfg(test)]
mod tests {
    use super::{Actor, Driver, Host, Message};
    use agent_core::{
        AgentCommand, ChannelId, ConnectionState, DataDelivery, Effect, Failure, FailureClass,
        HostEvent, OfferResources, ResourceCommand, ResourceResult, RtcEffect, RtcEvent, TrackSpec,
    };
    use std::cell::RefCell;
    use std::time::Duration;

    #[derive(Default)]
    struct FakeHost {
        states: RefCell<Vec<(u64, agent_core::ffi::AgentState)>>,
        turns: RefCell<Vec<String>>,
        effects: RefCell<Vec<agent_core::Effect>>,
        offers_at_release: RefCell<Vec<usize>>,
        shutdowns: RefCell<u8>,
        on_turn: RefCell<Option<Box<dyn Fn()>>>,
        watches: RefCell<Vec<(u64, agent_core::ffi::WatchState, bool)>>,
        on_catalog: RefCell<Option<std::rc::Rc<dyn Fn()>>>,
    }

    impl FakeHost {
        fn effect_events(&self) -> Vec<agent_core::Effect> {
            self.effects.borrow().clone()
        }
    }

    impl Host for FakeHost {
        fn monotonic_time(&self) -> std::time::Duration {
            std::time::Duration::ZERO
        }

        fn publish_agent_state(&self, version: u64, state: agent_core::ffi::AgentState) {
            self.states.borrow_mut().push((version, state));
        }

        fn publish_turn(&self, turn: &super::Turn) {
            self.turns.borrow_mut().push(format!(
                "{}:{:?}",
                turn.notifications.len(),
                turn.error.as_ref().map(|error| format!("{error}"))
            ));
            if let Some(callback) = self.on_turn.borrow().as_ref() {
                callback();
            }
        }

        fn prepare_catalog_state(
            &self,
            owner: u64,
            state: &agent_core::ffi::WatchState,
            closing: bool,
        ) -> Option<super::ResourceNotification> {
            self.watches
                .borrow_mut()
                .push((owner, state.clone(), closing));
            self.on_catalog
                .borrow()
                .clone()
                .map(|callback| Box::new(move || callback()) as super::ResourceNotification)
        }

        fn execute_effect(&self, effect: agent_core::Effect) {
            self.effects.borrow_mut().push(effect);
        }

        fn resource_released(&self, _: u64) {
            let offers = self
                .effects
                .borrow()
                .iter()
                .filter(|effect| matches!(effect, Effect::Rtc(RtcEffect::CreateOffer { .. })))
                .count();
            self.offers_at_release.borrow_mut().push(offers);
        }

        fn shutdown(&self) {
            let mut shutdowns = self.shutdowns.borrow_mut();
            *shutdowns = shutdowns.saturating_add(1);
            self.turns.borrow_mut().push("shutdown".to_owned());
        }
    }

    fn config() -> agent_core::AgentConfig {
        agent_core::AgentConfig {
            endpoint: "https://example.com".into(),
            token: "token".into(),
            retry: agent_core::RetryPolicy::default(),
            log_level: agent_core::LogLevel::default(),
        }
    }

    fn opening_turn(driver: &mut Driver) -> super::Turn {
        driver
            .control
            .agent
            .borrow_mut()
            .command(AgentCommand::Join("room".into()))
            .unwrap();
        driver.finish_turn(None)
    }

    fn declare_data(handle: &super::ActorHandle) -> u64 {
        let ResourceResult::Owned { owner } = handle.resource_now(data_command()).unwrap() else {
            panic!("expected owned publication")
        };
        owner
    }

    fn data_command() -> ResourceCommand {
        ResourceCommand::DeclareDataPublication {
            spec: TrackSpec::Data {
                track_id: "events".into(),
                delivery: DataDelivery::Reliable,
            },
        }
    }

    fn failed_offer_timer(
        driver: &mut Driver,
        turn: super::Turn,
    ) -> (agent_core::TimerId, agent_core::Generation) {
        let Effect::Rtc(RtcEffect::CreateOffer { generation, .. }) = turn.effects[0] else {
            panic!("expected offer");
        };
        let turn = driver.handle_event(
            HostEvent::Rtc(RtcEvent::Failed {
                generation,
                message: "offline".into(),
            }),
            Duration::ZERO,
        );
        let timer = turn
            .effects
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Timer(agent_core::TimerEffect::Schedule { timer, .. }) => Some(timer),
                _ => None,
            })
            .unwrap();
        (timer, generation)
    }

    #[test]
    fn intent_commits_without_actor_progress_and_wakes_through_a_full_mailbox() {
        use agent_core::ffi::ErrorCode;
        let mut actor = Actor::new(config(), FakeHost::default()).unwrap();
        let (sender, receiver) = super::channel::mpsc::channel(1);
        let handle = actor.handle(sender);
        let before = handle.snapshot();
        assert!(handle.join("bad\0room".into()).is_err());
        assert_eq!(handle.snapshot(), before);
        assert!(handle.renew(String::new()).is_err());
        assert_eq!(handle.snapshot(), before);
        handle.renew("new-token".into()).unwrap();
        let renewed = handle.snapshot();
        assert_eq!(renewed.credential_revision, 1);
        assert_eq!(renewed.desired_room, None);
        handle.renew("new-token".into()).unwrap();
        assert_eq!(handle.snapshot(), renewed);

        for index in 0..1000 {
            handle.join(format!("room-{index}")).unwrap();
        }
        let committed = handle.snapshot();
        assert_eq!(committed.desired_room.as_deref(), Some("room-999"));
        assert_eq!(committed.join_revision, 1000);
        handle.join("room-999".into()).unwrap();
        assert_eq!(handle.snapshot(), committed);
        assert!(actor.host.effect_events().is_empty());
        assert!(actor.host.turns.borrow().is_empty());
        let wake = receiver.try_recv().unwrap();
        assert!(receiver.try_recv().is_none(), "join wake is coalesced");
        let reentrant = handle.clone();
        let mut callback = actor.host.on_turn.borrow_mut();
        *callback = Some(Box::new(move || {
            reentrant.join("from-output".into()).unwrap();
            assert_eq!(
                reentrant.snapshot().desired_room.as_deref(),
                Some("from-output")
            );
        }));
        drop(callback);
        actor.process(wake);
        assert!(!actor.host.effect_events().is_empty());
        assert_eq!(
            handle.snapshot().desired_room.as_deref(),
            Some("from-output")
        );
        actor.host.on_turn.borrow_mut().take();
        actor.process(receiver.try_recv().unwrap());
        assert_eq!(
            actor.host.states.borrow().last(),
            Some(&(handle.snapshot().version, (&handle.snapshot()).into()))
        );

        let owner = declare_data(&handle);
        actor.process(receiver.try_recv().unwrap());
        handle.set_log_level(agent_core::LogLevel::Off).unwrap();
        assert_eq!(
            handle.send_owned_data(owner, vec![1]).unwrap_err().code,
            ErrorCode::CapacityExceeded
        );
        handle.join("mailbox-full".into()).unwrap();
        let committed = handle.snapshot();
        assert_eq!(committed.desired_room.as_deref(), Some("mailbox-full"));
        actor.process(receiver.try_recv().unwrap());
        assert_eq!(
            actor.host.states.borrow().last(),
            Some(&(committed.version, (&committed).into()))
        );
        assert!(receiver.try_recv().is_none());
        handle.join("awake-again".into()).unwrap();
        actor.process(receiver.try_recv().unwrap());
        assert_eq!(
            actor.host.states.borrow().last(),
            Some(&(handle.snapshot().version, (&handle.snapshot()).into()))
        );

        let sibling = handle.clone();
        handle.abort();
        let closing = handle.snapshot();
        assert!(sibling.join("too-late".into()).is_err());
        assert!(sibling.renew("too-late".into()).is_err());
        assert_eq!(handle.snapshot(), closing);
        assert!(receiver.try_recv().is_none());
        assert!(actor.stop_if_aborted());
        assert!(handle.join("after-shutdown".into()).is_err());
        assert_eq!(
            handle.send_owned_data(owner, vec![1]).unwrap_err().code,
            ErrorCode::Closed
        );

        let actor = Actor::new(config(), FakeHost::default()).unwrap();
        let (sender, receiver) = super::channel::mpsc::channel(1);
        let handle = actor.handle(sender);
        drop(receiver);
        let before = handle.snapshot();
        assert!(handle.join("no-runtime".into()).is_err());
        assert_eq!(handle.snapshot(), before);
        assert_eq!(
            handle.send_owned_data(owner, vec![1]).unwrap_err().code,
            ErrorCode::Closed
        );
    }

    #[tokio::test]
    async fn abort_settles_a_full_mailbox_before_the_actor_polls() {
        use agent_core::{ResourceCommand, TrackSpec, ffi::ErrorCode};

        let actor = Actor::new(config(), FakeHost::default()).unwrap();
        let (sender, receiver) = super::channel::mpsc::channel(3);
        let handle = actor.handle(sender);
        let retained = handle.clone();
        handle.join("not-polled".into()).unwrap();
        let owner = declare_data(&handle);
        let data = handle.send_owned_data(owner, vec![1]).unwrap();
        let resource = handle
            .send_resource(ResourceCommand::claim_publication(TrackSpec::Video {
                track_id: "pipe".into(),
            }))
            .await
            .unwrap();
        assert!(retained.set_log_level(agent_core::LogLevel::Off).is_err());

        handle.abort();
        assert!(retained.sender.is_closed());
        assert!(retained.join("must-not-run".into()).is_err());
        assert!(matches!(data.await, Ok(Err(super::DataSendError::Closed))));
        let error = resource.await.unwrap().unwrap_err();
        assert_eq!(
            agent_core::ffi::ErrorInfo::from(&error).code,
            ErrorCode::Closed
        );
        let actor = super::run_actor(actor, receiver).await;
        assert!(actor.closed);
        assert!(actor.host.effect_events().is_empty());
    }

    #[tokio::test]
    async fn local_resource_reservation_remains_wakeable_after_mailbox_saturation() {
        use agent_core::{ResourceCommand, ResourceResult, TrackSpec, ffi::ErrorCode};

        let mut actor = Actor::new(config(), FakeHost::default()).unwrap();
        let (sender, receiver) = super::channel::mpsc::channel(1);
        let handle = actor.handle(sender);
        handle.set_log_level(agent_core::LogLevel::Off).unwrap();
        let ResourceResult::Publication { owner, .. } = handle
            .resource_now(ResourceCommand::claim_publication(TrackSpec::Video {
                track_id: "pipe".into(),
            }))
            .unwrap()
        else {
            panic!("expected publication");
        };
        actor.process(receiver.try_recv().unwrap());
        assert!(receiver.try_recv().is_none());
        let ResourceResult::PublicationInput { operation, .. } = handle
            .resource_now(ResourceCommand::AttachPublicationInput { owner })
            .unwrap()
        else {
            panic!("expected pipe");
        };
        let wake = receiver
            .try_recv()
            .expect("a subsequent reservation must wake the actor");
        actor.process(wake);
        assert!(handle.pipe_state(operation.input().unwrap()).is_some());
        assert_eq!(
            handle
                .resource_now(ResourceCommand::AttachPublicationInput { owner })
                .unwrap_err()
                .code,
            ErrorCode::Conflict
        );
        let observer = handle
            .observe_resource(owner, agent_core::observer::ResourceObservers::publication)
            .unwrap();
        assert!(!observer.state().closed);
        assert!(receiver.try_recv().is_none());
        let release = handle
            .send_resource(ResourceCommand::Release { owner })
            .await
            .unwrap();
        actor.process(receiver.try_recv().unwrap());
        release.await.unwrap().unwrap();
        assert!(observer.state().closed);
        assert!(
            handle
                .observe_resource(owner, agent_core::observer::ResourceObservers::publication)
                .is_err()
        );
    }

    #[test]
    fn catalog_failed_state_survives_reads_until_transfer_or_close() {
        use agent_core::ffi::{ErrorCode, WatchConfig, WatchStatus};
        use agent_core::{DataChannelEvent, HttpEffect, HttpEvent, HttpHeader, HttpResponse};
        use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
        use pulsebeam_proto::{
            native_lite::RtpProfile,
            state::{self as wire, datagram},
        };

        for close in [false, true] {
            let mut actor = Actor::new(config(), FakeHost::default()).unwrap();
            let (sender, receiver) = super::channel::mpsc::channel(1);
            let handle = actor.handle(sender);
            handle.join("room".into()).unwrap();
            actor.process(receiver.try_recv().unwrap());
            while actor.wake_core() {}
            let generation = handle.snapshot().generation.unwrap();
            let channel = agent_core::ChannelId::new(400).unwrap();
            actor.event(HostEvent::Rtc(RtcEvent::OfferCreated {
                generation,
                offer: "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:data\r\n"
                    .into(),
                resources: OfferResources {
                    reserved_mids: Vec::new(),
                    slots: Vec::new(),
                    signaling_channel: channel,
                    data_channels: Vec::new(),
                },
            }));
            let operation = actor
                .host
                .effects
                .borrow()
                .iter()
                .find_map(|effect| match effect {
                    Effect::Http(HttpEffect::Request { operation, .. }) => Some(*operation),
                    _ => None,
                })
                .expect("admission capability request");
            actor.event(HostEvent::Http(HttpEvent::Response {
                operation,
                response: HttpResponse {
                    effective_uri: None,
                    status: 201,
                    headers: vec![HttpHeader {
                        name: "location".into(),
                        value: "https://example.com/participants/p1".into(),
                    }],
                    body: serde_json::to_vec(&serde_json::json!({
                        "room_id": "room",
                        "participant_id": "p1",
                        "connection_id": "conn_0065WZSB8G1XN31RDHP9883WVRC",
                        "profile": "pulsebeam.media.v1", "rtp_capabilities": {},
                        "data_delivery": ["LATEST", "LOSSY", "ORDERED"], "answer": "answer",
                        "resources": { "generation": 1, "media_packet_bytes": 1200, "sctp_packet_bytes":1058, "profiles": RtpProfile::sctp_templates(0).unwrap() }
                    }))
                    .unwrap(),
                },
            }));
            actor.event(HostEvent::Rtc(RtcEvent::Connected { generation }));
            actor.event(HostEvent::DataChannel(DataChannelEvent::Opened {
                generation,
                channel,
            }));
            actor.event(HostEvent::Rtc(RtcEvent::AnswerApplied {
                generation,
                preparation: Ok(Default::default()),
            }));
            let budget = datagram::MAX_CONTROL_BYTES;
            let client_rtp = SctpResourceRtp::new(ResourceSender::Client, budget).unwrap();
            let edge_rtp = SctpResourceRtp::new(ResourceSender::Edge, budget).unwrap();
            let next_request = |actor: &mut Actor<FakeHost>| {
                while actor.wake_core() {}
                let (operation, payload) = actor
                    .host
                    .effects
                    .borrow_mut()
                    .drain(..)
                    .find_map(|effect| match effect {
                        Effect::DataChannel(agent_core::DataChannelEffect::Send {
                            operation,
                            channel: actual,
                            payload,
                            ..
                        }) if actual == channel => Some((operation, payload)),
                        _ => None,
                    })
                    .expect("resource request");
                actor.event(HostEvent::DataChannel(DataChannelEvent::Sent {
                    generation,
                    channel,
                    operation,
                }));
                payload
            };
            let ownership = next_request(&mut actor);
            let query =
                datagram::decode_ownership_request(client_rtp.payload(&ownership).unwrap(), budget)
                    .unwrap();
            let authorization = datagram::encode_ownership_result(
                &wire::ControlOwnershipResult {
                    request: query.request,
                    authorization: Some(wire::Authorization {
                        expires_at_unix_seconds: 10001,
                        revision: 1,
                    }),
                    ..Default::default()
                },
                budget,
            )
            .unwrap();
            actor.event(HostEvent::DataChannel(DataChannelEvent::Message {
                generation,
                channel,
                binary: true,
                payload: edge_rtp.packet(0, 0, &authorization).unwrap(),
            }));
            let (owner, _) = handle
                .open_catalog_watch("room".into(), WatchConfig::default())
                .unwrap();
            actor.process(receiver.try_recv().unwrap());
            let open = next_request(&mut actor);
            let request =
                datagram::decode_catalog_request(client_rtp.payload(&open).unwrap(), budget)
                    .unwrap();
            let reply = datagram::encode_catalog_result(
                &wire::ControlCatalogResult {
                    query: request.query,
                    request: request.request,
                    outcome: Some(wire::control_catalog_result::Outcome::Failure(
                        wire::Failure {
                            code: wire::FailureCode::PermissionDenied as i32,
                            diagnostic: "private authority".into(),
                        },
                    )),
                },
                datagram::MAX_CONTROL_BYTES,
            )
            .unwrap();
            // Pause between Core mutation and the actor turn to exercise synchronous reads.
            handle
                .control
                .agent
                .borrow_mut()
                .handle(HostEvent::DataChannel(DataChannelEvent::Message {
                    generation,
                    channel,
                    binary: true,
                    payload: edge_rtp.packet(1, 0, &reply).unwrap(),
                }))
                .unwrap();
            let failed = handle.catalog_states();
            assert_eq!(handle.catalog_states(), failed);
            assert_eq!(failed.len(), 1);
            assert_eq!(failed[0].1.status, WatchStatus::Failed);
            assert_eq!(
                failed[0].1.error.as_ref().unwrap().code,
                ErrorCode::PermissionDenied
            );
            assert!(
                !failed[0]
                    .1
                    .error
                    .as_ref()
                    .unwrap()
                    .message
                    .contains("private authority")
            );
            actor.host.watches.borrow_mut().clear();
            if close {
                assert_eq!(handle.close_catalog_watch(owner), Some(failed[0].1.clone()));
                assert!(handle.close_catalog_watch(owner).is_none());
            }
            actor.flush_core();
            if !close {
                assert_eq!(*actor.host.watches.borrow(), failed);
            }
            assert!(handle.catalog_states().is_empty());
            actor.host.watches.borrow_mut().clear();
            actor.flush_core();
            assert!(
                actor.host.watches.borrow().is_empty(),
                "terminal state transfers once"
            );
            for _ in 0..8 {
                handle
                    .open_catalog_watch("room".into(), WatchConfig::default())
                    .unwrap();
            }
        }
    }

    #[test]
    fn catalog_reservations_are_synchronous_bounded_and_reusable() {
        use agent_core::ffi::{ErrorCode, WatchConfig, WatchStatus};
        let mut actor = Actor::new(config(), FakeHost::default()).unwrap();
        let (sender, receiver) = super::channel::mpsc::channel(1);
        let handle = actor.handle(sender);
        handle.set_log_level(agent_core::LogLevel::Off).unwrap();
        let owners = (0..8)
            .map(|_| {
                let (id, state) = handle
                    .open_catalog_watch("other-room".into(), WatchConfig::default())
                    .unwrap();
                assert_eq!(state.status, WatchStatus::Loading);
                assert_eq!(state.room, "other-room");
                assert_eq!(state.limit, 100);
                id
            })
            .collect::<Vec<_>>();
        assert_eq!(handle.snapshot().desired_room, None);
        assert_eq!(
            handle
                .open_catalog_watch("room".into(), WatchConfig::default())
                .unwrap_err()
                .code,
            ErrorCode::CapacityExceeded
        );
        assert_eq!(handle.catalog_states().len(), 8);
        assert_eq!(handle.catalog_states().len(), 8);
        actor.process(receiver.try_recv().unwrap());
        assert_eq!(actor.host.watches.borrow().len(), 8);
        assert!(receiver.try_recv().is_none());
        assert_eq!(
            handle.close_catalog_watch(owners[0]).unwrap().status,
            WatchStatus::Closed
        );
        assert!(handle.close_catalog_watch(owners[0]).is_none());
        handle
            .open_catalog_watch("new-room".into(), WatchConfig::default())
            .unwrap();
        actor.process(receiver.try_recv().expect("release must wake the actor"));
        assert!(receiver.try_recv().is_none());
        assert_eq!(handle.catalog_states().len(), 8);
        actor.shutdown();
        assert!(handle.catalog_states().is_empty());
        assert_eq!(
            handle
                .open_catalog_watch("room".into(), WatchConfig::default())
                .unwrap_err()
                .code,
            ErrorCode::Closed
        );
    }

    #[test]
    fn catalog_root_finalization_prepares_all_states_before_reentrant_wakes() {
        use agent_core::ffi::{WatchConfig, WatchStatus};
        for abort in [false, true] {
            let mut actor = Actor::new(config(), FakeHost::default()).unwrap();
            let (sender, receiver) = super::channel::mpsc::channel(1);
            let handle = actor.handle(sender);
            for _ in 0..2 {
                handle
                    .open_catalog_watch("room".into(), WatchConfig::default())
                    .unwrap();
            }
            actor.process(receiver.try_recv().unwrap());
            actor.host.watches.borrow_mut().clear();
            let reentrant = handle.clone();
            *actor.host.on_catalog.borrow_mut() = Some(std::rc::Rc::new(move || {
                assert!(reentrant.catalog_states().is_empty());
                assert!(reentrant.close_catalog_watch(1).is_none());
            }));
            // Root finalization cannot depend on admission or another mailbox turn.
            if abort {
                handle.abort();
                assert!(actor.stop_if_aborted());
            } else {
                actor.shutdown();
            }
            let states = actor.host.watches.borrow();
            assert_eq!(states.len(), 2);
            assert!(
                states
                    .iter()
                    .all(|(_, state, closing)| *closing && state.status == WatchStatus::Closed)
            );
            drop(states);
            actor.shutdown();
            assert_eq!(actor.host.watches.borrow().len(), 2);
        }
    }

    #[test]
    fn zero_timer_is_actor_owned_cancelled_and_fired_once() {
        use agent_core::TimerEffect;
        use std::time::Duration;
        let mut driver = Driver::new(config()).unwrap();
        let turn = opening_turn(&mut driver);
        let (timer, generation) = failed_offer_timer(&mut driver, turn);
        let retry = driver.handle_event(
            HostEvent::Timer(agent_core::TimerEvent::Fired { timer }),
            Duration::ZERO,
        );
        let (other, _) = failed_offer_timer(&mut driver, retry);
        assert_ne!(timer, other);
        let mut actor = Actor::new(config(), FakeHost::default()).unwrap();
        let publish = |actor: &mut Actor<FakeHost>, effects| {
            actor.publish_turn(super::Turn {
                effects,
                ..Default::default()
            });
        };
        publish(
            &mut actor,
            vec![
                Effect::Timer(TimerEffect::Schedule {
                    timer,
                    after: Duration::ZERO,
                }),
                Effect::Rtc(RtcEffect::Close { generation }),
            ],
        );
        assert_eq!(
            actor.host.effect_events(),
            vec![Effect::Rtc(RtcEffect::Close { generation })]
        );
        publish(
            &mut actor,
            vec![Effect::Timer(TimerEffect::Schedule {
                timer: other,
                after: Duration::ZERO,
            })],
        );
        assert_eq!(
            actor.core_wakes.iter().copied().collect::<Vec<_>>(),
            [timer, other]
        );
        publish(
            &mut actor,
            vec![Effect::Timer(TimerEffect::Cancel { timer })],
        );
        assert_eq!(actor.core_wakes.front(), Some(&other));
        assert!(actor.wake_core());
        assert!(!actor.wake_core());
        assert_eq!(
            actor.host.effect_events(),
            vec![Effect::Rtc(RtcEffect::Close { generation })]
        );
        publish(
            &mut actor,
            vec![Effect::Timer(TimerEffect::Schedule {
                timer,
                after: Duration::ZERO,
            })],
        );
        assert!(actor.wake_core()); // stale for this Core instance
        assert!(!actor.wake_core());
        publish(
            &mut actor,
            vec![Effect::Timer(TimerEffect::Schedule {
                timer,
                after: Duration::from_secs(1),
            })],
        );
        assert!(
            matches!(actor.host.effect_events().last(), Some(Effect::Timer(TimerEffect::Schedule { after, .. })) if *after == Duration::from_secs(1))
        );
        publish(
            &mut actor,
            vec![Effect::Timer(TimerEffect::Schedule {
                timer,
                after: Duration::ZERO,
            })],
        );
        actor.shutdown();
        assert!(!actor.wake_core());
    }

    #[test]
    fn pending_wake_precedes_queued_input_and_preserves_input_order() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};
        use std::time::Duration;

        let mut actor = Actor::new(config(), FakeHost::default()).unwrap();
        let (sender, receiver) = super::channel::mpsc::channel(4);
        let handle = actor.handle(sender);
        handle.join("room".into()).unwrap();
        let owner = declare_data(&handle);
        actor.process(receiver.try_recv().unwrap());
        let generation = actor.driver.snapshot().generation.unwrap();
        actor.event(HostEvent::Rtc(RtcEvent::Failed {
            generation,
            message: "offline".into(),
        }));
        let timer = actor
            .host
            .effect_events()
            .iter()
            .find_map(|effect| match effect {
                Effect::Timer(agent_core::TimerEffect::Schedule { timer, .. }) => Some(*timer),
                _ => None,
            })
            .unwrap();
        actor.publish_turn(super::Turn {
            effects: vec![Effect::Timer(agent_core::TimerEffect::Schedule {
                timer,
                after: Duration::ZERO,
            })],
            ..Default::default()
        });
        let enqueue = |command| {
            let (completion, result) = futures_channel::oneshot::channel();
            handle
                .sender
                .try_send(Message::Resource {
                    command,
                    completion,
                })
                .unwrap();
            result
        };
        let mut released = enqueue(ResourceCommand::Release { owner });
        let mut replacement = enqueue(data_command());
        drop(handle);
        let mut run = Box::pin(super::run_actor(actor, receiver));
        let Poll::Ready(actor) = run.as_mut().poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("closed mailbox should finish without wall time");
        };
        assert_eq!(
            *actor.host.offers_at_release.borrow(),
            [2],
            "the pending wake must fire before the first queued resource command"
        );
        released.try_recv().unwrap().unwrap().unwrap();
        let ResourceResult::Owned { owner: next } =
            replacement.try_recv().unwrap().unwrap().unwrap()
        else {
            panic!("queued release must precede replacement");
        };
        assert_ne!(next, owner);
    }

    #[test]
    fn driver_coalesces_unchanged_snapshots_and_drains_effects() {
        let mut driver = Driver::new(config()).unwrap();
        let first = opening_turn(&mut driver);
        assert!(first.error.is_none());
        assert!(first.agent_state.is_some());
        let generation = match first.effects.as_slice() {
            [Effect::Rtc(RtcEffect::CreateOffer { generation, .. })] => *generation,
            effects => panic!("expected one create-offer effect, got {effects:?}"),
        };
        assert!(!first.notifications.is_empty());
        assert_eq!(driver.snapshot().desired_revision, 1);

        let stale_close = driver.handle_event(
            HostEvent::Rtc(RtcEvent::Closed { generation }),
            Duration::ZERO,
        );
        assert!(stale_close.error.is_none());
        assert!(stale_close.agent_state.is_none());

        let unchanged = opening_turn(&mut driver);
        assert!(unchanged.error.is_none());
        assert!(unchanged.effects.is_empty());
        assert!(unchanged.agent_state.is_none());
    }

    #[test]
    fn driver_reports_malformed_host_input() {
        let mut driver = Driver::new(config()).unwrap();
        let opening = opening_turn(&mut driver);
        let generation = match opening.effects.as_slice() {
            [Effect::Rtc(RtcEffect::CreateOffer { generation, .. })] => *generation,
            effects => panic!("expected one create-offer effect, got {effects:?}"),
        };

        let rejected = driver.handle_event(
            HostEvent::Rtc(RtcEvent::OfferCreated {
                generation,
                offer: String::new(),
                resources: OfferResources {
                    reserved_mids: Vec::new(),
                    slots: Vec::new(),
                    signaling_channel: ChannelId::new(1).unwrap(),
                    data_channels: Vec::new(),
                },
            }),
            Duration::ZERO,
        );
        assert!(rejected.error.is_some());
    }

    #[test]
    fn host_completions_drive_recovery_through_a_full_command_mailbox() {
        let host = FakeHost::default();
        let mut actor = Actor::new(config(), host).unwrap();
        let (sender, receiver) = super::channel::mpsc::channel(1);
        let handle = actor.handle(sender);

        handle.join("room".into()).unwrap();
        actor.process(receiver.try_recv().unwrap());

        let effects = actor.host.effect_events();
        assert!(!effects.is_empty());
        let generation = effects
            .into_iter()
            .find_map(|effect| match effect {
                agent_core::Effect::Rtc(agent_core::RtcEffect::CreateOffer {
                    generation, ..
                }) => Some(generation),
                _ => None,
            })
            .expect("connection effect emitted");

        let deliver = |actor: &mut Actor<FakeHost>, event| {
            handle.set_log_level(agent_core::LogLevel::Off).unwrap();
            assert!(handle.set_log_level(agent_core::LogLevel::Off).is_err());
            let before = actor.host.effect_events();
            handle
                .handle_host_event(event, actor.host.monotonic_time())
                .unwrap();
            assert_eq!(actor.host.effect_events(), before);
            actor.process(receiver.try_recv().unwrap());
            assert!(receiver.try_recv().is_none());
        };
        deliver(
            &mut actor,
            HostEvent::Rtc(RtcEvent::Failed {
                generation,
                message: "offline".into(),
            }),
        );
        let timer = actor
            .host
            .effect_events()
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Timer(agent_core::TimerEffect::Schedule { timer, .. }) => Some(timer),
                _ => None,
            })
            .unwrap();
        deliver(
            &mut actor,
            HostEvent::Timer(agent_core::TimerEvent::Fired { timer }),
        );
        assert!(actor.host.effect_events().iter().any(|effect| matches!(
            effect, Effect::Rtc(RtcEffect::CreateOffer { generation: next, .. }) if *next != generation
        )));
        handle.abort();
        assert!(
            handle
                .handle_host_event(
                    HostEvent::Rtc(RtcEvent::Disconnected { generation }),
                    Duration::ZERO
                )
                .is_err()
        );
    }

    fn fail_core(actor: &mut Actor<FakeHost>) {
        actor
            .driver
            .control
            .agent
            .borrow_mut()
            .host_failed(Failure {
                class: FailureClass::Protocol,
                message: "boom".into(),
            })
            .unwrap();
        actor.flush_core();
    }

    #[test]
    fn host_failure_becomes_snapshot_failure_and_is_deduped() {
        let host = FakeHost::default();
        let mut actor = Actor::new(config(), host).unwrap();

        let before_version = actor.driver.snapshot().version;
        assert!(actor.host.states.borrow().is_empty());

        fail_core(&mut actor);

        let after = actor.driver.snapshot();
        assert_eq!(after.terminal_failure.as_ref().unwrap().message, "boom");
        assert!(after.version > before_version);
        assert_eq!(
            *actor.host.states.borrow(),
            [(after.version, (&after).into())]
        );
        assert_eq!(
            actor.driver.snapshot().connection,
            ConnectionState::TerminalFailure
        );

        fail_core(&mut actor);
        assert_eq!(actor.driver.snapshot(), after);
        assert_eq!(actor.host.states.borrow().len(), 1);
    }

    #[test]
    fn host_failure_rejects_owned_sends_and_explicit_connect_retries_core_state() {
        let mut actor = Actor::new(config(), FakeHost::default()).unwrap();
        let (sender, receiver) = super::channel::mpsc::channel(2);
        let handle = actor.handle(sender);
        handle.join("room".into()).unwrap();
        let owner = declare_data(&handle);
        actor.process(receiver.try_recv().unwrap());
        let mut pending = handle.send_owned_data(owner, vec![0, 255]).unwrap();
        actor.process(receiver.try_recv().unwrap());
        assert!(pending.try_recv().unwrap().is_none());
        fail_core(&mut actor);
        assert!(matches!(
            pending.try_recv().unwrap(),
            Some(Err(super::DataSendError::Delivery(
                agent_core::DataSendFailure::TerminalFailure { error }
            ))) if error == agent_core::ffi::AgentState::from(&actor.driver.snapshot()).error.unwrap()
        ));
        assert_eq!(
            actor.driver.snapshot().connection,
            ConnectionState::TerminalFailure
        );
        handle.intent(AgentCommand::Connect).unwrap();
        actor.process(receiver.try_recv().unwrap());
        assert!(actor.driver.snapshot().terminal_failure.is_none());
        assert!(matches!(
            actor.driver.snapshot().connection,
            ConnectionState::CreatingOffer
        ));
        assert!(actor.data_sends.is_empty());
    }

    #[test]
    fn abort_and_shutdown_are_idempotent() {
        let mut actor = Actor::new(config(), FakeHost::default()).unwrap();
        let (sender, _receiver) = super::channel::mpsc::channel(1);
        let handle = actor.handle(sender);
        handle.abort();
        handle.abort();
        assert!(actor.stop_if_aborted());
        actor.shutdown();
        assert_eq!(*actor.host.shutdowns.borrow(), 1);
    }
}
