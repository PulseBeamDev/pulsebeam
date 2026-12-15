use std::{
    cell::Cell,
    collections::BTreeMap,
    future::{Future, poll_fn},
    pin::Pin,
    rc::{Rc, Weak},
    task::Poll,
};

use agent_core::{
    MediaObservationControl, MediaObservationId, ResourceCommand, ResourceResult,
    ffi::{ErrorCode, ErrorInfo},
};
use futures_channel::oneshot;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::spawn_local;
#[cfg(feature = "uniffi")]
use web_sys::AbortController;
use web_sys::{AbortSignal, MediaStreamTrack};

use super::{RuntimeInner, input_is_live, same_js_object};

type Reply = oneshot::Sender<Result<BrowserMediaObservation, ErrorInfo>>;

struct AbortListener {
    signal: AbortSignal,
    callback: Closure<dyn FnMut()>,
}

impl AbortListener {
    fn new(signal: AbortSignal) -> Result<(Self, oneshot::Receiver<()>), JsValue> {
        let (sender, receiver) = oneshot::channel();
        let mut sender = Some(sender);
        let callback = Closure::wrap(Box::new(move || {
            if let Some(sender) = sender.take() {
                let _ = sender.send(());
            }
        }) as Box<dyn FnMut()>);
        signal.add_event_listener_with_callback("abort", callback.as_ref().unchecked_ref())?;
        Ok((Self { signal, callback }, receiver))
    }
}

impl Drop for AbortListener {
    fn drop(&mut self) {
        let _ = self
            .signal
            .remove_event_listener_with_callback("abort", self.callback.as_ref().unchecked_ref());
    }
}

#[derive(Default)]
pub(super) struct Observations {
    beginning: usize,
    early: BTreeMap<MediaObservationId, MediaObservationControl>,
    entries: BTreeMap<MediaObservationId, Entry>,
}

struct Entry {
    control: Option<MediaObservationControl>,
    reply: Option<Reply>,
    lease: Weak<Lease>,
    attempting: bool,
    suspended: bool,
}

struct Lease {
    inner: Weak<RuntimeInner>,
    control: MediaObservationControl,
    source: MediaStreamTrack,
    track: MediaStreamTrack,
    resume_enabled: Cell<bool>,
    closed: Cell<bool>,
}

impl Lease {
    fn suspend(&self, suspended: bool) {
        if suspended {
            self.resume_enabled.set(self.track.enabled());
            self.track.set_enabled(false);
        } else if self.resume_enabled.replace(false) {
            self.track.set_enabled(true);
        }
    }

    fn stop(&self) -> bool {
        if self.closed.replace(true) {
            return false;
        }
        self.track.stop();
        true
    }

    fn retire(&self) {
        if !self.stop() {
            return;
        }
        let inner = self.inner.clone();
        let control = self.control.clone();
        spawn_local(async move {
            if let Some(inner) = inner.upgrade() {
                inner.release_observation(control).await;
            }
        });
    }
}

pub(crate) struct BrowserMediaObservation {
    lease: Rc<Lease>,
}

impl BrowserMediaObservation {
    pub(crate) fn track(&self) -> Option<MediaStreamTrack> {
        (!self.lease.closed.get()).then(|| Clone::clone(&self.lease.track))
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.lease.closed.get()
    }
}

impl BrowserMediaObservation {
    pub(crate) fn close_local(&self) -> impl Future<Output = ()> + use<> {
        let first = self.lease.stop();
        let inner = self.lease.inner.clone();
        let control = self.lease.control.clone();
        async move {
            if first && let Some(inner) = inner.upgrade() {
                inner.release_observation(control).await;
            }
        }
    }
}

impl Drop for BrowserMediaObservation {
    fn drop(&mut self) {
        self.lease.retire();
    }
}

fn closed_error() -> ErrorInfo {
    ErrorInfo::new(ErrorCode::Closed, "Media observation is closed")
}

#[cfg(feature = "uniffi")]
struct AbortObservationOnDrop(AbortController);

#[cfg(feature = "uniffi")]
impl Drop for AbortObservationOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl RuntimeInner {
    #[cfg(feature = "uniffi")]
    pub(super) async fn observe_cancellable(
        self: &Rc<Self>,
        command: ResourceCommand,
    ) -> Result<BrowserMediaObservation, ErrorInfo> {
        let cancellation = AbortObservationOnDrop(AbortController::new().map_err(|_| {
            ErrorInfo::new(
                ErrorCode::Unsupported,
                "Media observation requires AbortController",
            )
        })?);
        let observation = self.observe_owned(command, Some(cancellation.0.signal()));
        let (send, receive) = oneshot::channel();
        // UniFFI can drop the caller future while Core is allocating the request.
        // Let the observation finish cancellation so Core can retire that request.
        spawn_local(async move {
            let _ = send.send(observation.await);
        });
        receive.await.map_err(|_| closed_error())?
    }

    async fn observation_resource(
        &self,
        command: ResourceCommand,
    ) -> Result<ResourceResult, ErrorInfo> {
        self.intent_actor()?
            .send_resource(command)
            .await
            .map_err(|_| closed_error())?
            .await
            .map_err(|_| closed_error())?
            .map_err(|error| ErrorInfo::from(&error))
    }

    fn observe_owned(
        self: &Rc<Self>,
        command: ResourceCommand,
        signal: Option<AbortSignal>,
    ) -> impl Future<Output = Result<BrowserMediaObservation, ErrorInfo>> + use<> {
        let weak = Rc::downgrade(self);
        async move {
            let inner = weak.upgrade().ok_or_else(closed_error)?;
            if inner.is_closed() || signal.as_ref().is_some_and(AbortSignal::aborted) {
                return Err(closed_error());
            }
            {
                let mut observations = inner.observations.borrow_mut();
                observations.beginning =
                    observations.beginning.checked_add(1).ok_or_else(|| {
                        ErrorInfo::new(
                            ErrorCode::CapacityExceeded,
                            "Too many pending media observations",
                        )
                    })?;
            }
            let result = inner.observation_resource(command).await;
            let (sender, mut receiver) = oneshot::channel();
            let result = {
                let mut observations = inner.observations.borrow_mut();
                debug_assert!(observations.beginning > 0);
                observations.beginning = observations.beginning.saturating_sub(1);
                let result = match result {
                    Ok(ResourceResult::MediaObservation(id)) => {
                        if inner.is_closed() {
                            let weak = Rc::downgrade(&inner);
                            spawn_local(async move {
                                if let Some(inner) = weak.upgrade() {
                                    let _ = inner
                                        .input_resource(ResourceCommand::Release {
                                            owner: id.request(),
                                        })
                                        .await;
                                }
                            });
                            Err(closed_error())
                        } else {
                            let control = observations.early.remove(&id);
                            observations.entries.insert(
                                id,
                                Entry {
                                    control: None,
                                    reply: Some(sender),
                                    lease: Weak::new(),
                                    attempting: false,
                                    suspended: false,
                                },
                            );
                            Ok((id, control))
                        }
                    }
                    Ok(_) => Err(ErrorInfo::new(
                        ErrorCode::Internal,
                        "Core did not begin a media observation",
                    )),
                    Err(error) => Err(error),
                };
                if observations.beginning == 0 {
                    observations.early.clear();
                }
                result
            };
            let (id, control) = result?;
            if let Some(control) = control {
                inner.observation_control(control);
            }
            let result = if let Some(signal) = signal {
                if signal.aborted() {
                    inner.cancel_observation(id).await;
                    return Err(closed_error());
                }
                let Ok((listener, mut aborted)) = AbortListener::new(signal.clone()) else {
                    inner.cancel_observation(id).await;
                    return Err(ErrorInfo::new(
                        ErrorCode::Internal,
                        "Could not observe cancellation",
                    ));
                };
                if signal.aborted() {
                    drop(listener);
                    inner.cancel_observation(id).await;
                    return Err(closed_error());
                }
                let Some(result) = poll_fn(|cx| {
                    if let Poll::Ready(result) = Pin::new(&mut receiver).poll(cx) {
                        return Poll::Ready(Some(result));
                    }
                    if Pin::new(&mut aborted).poll(cx).is_ready() {
                        return Poll::Ready(None);
                    }
                    Poll::Pending
                })
                .await
                else {
                    drop(listener);
                    inner.cancel_observation(id).await;
                    return Err(closed_error());
                };
                drop(listener);
                if signal.aborted() {
                    inner.cancel_observation(id).await;
                    return Err(closed_error());
                }
                result
            } else {
                receiver.await
            };
            result.map_err(|_| closed_error())?
        }
    }

    pub(super) fn observation_control(self: &Rc<Self>, control: MediaObservationControl) {
        let id = control.observation;
        let mut observations = self.observations.borrow_mut();
        let Some(entry) = observations.entries.get_mut(&id) else {
            if observations.beginning != 0 && !self.is_closed() {
                observations.early.insert(id, control);
            }
            return;
        };
        if control.closed {
            let Some(mut entry) = observations.entries.remove(&id) else {
                return;
            };
            drop(observations);
            if let Some(lease) = entry.lease.upgrade() {
                lease.stop();
            }
            if let Some(reply) = entry.reply.take() {
                let _ = reply.send(Err(closed_error()));
            }
            let weak = Rc::downgrade(self);
            spawn_local(async move {
                if let Some(inner) = weak.upgrade() {
                    let _ = inner
                        .input_resource(ResourceCommand::Release {
                            owner: id.request(),
                        })
                        .await;
                }
            });
            return;
        }
        if entry.suspended != control.suspended {
            entry.suspended = control.suspended;
            if let Some(lease) = entry.lease.upgrade() {
                lease.suspend(control.suspended);
            }
            return;
        }
        entry.control = Some(control);
        drop(observations);
        self.progress_observations();
    }

    fn observation_track(&self, control: &MediaObservationControl) -> Option<MediaStreamTrack> {
        let target = control.target.as_ref()?;
        self.live_receiver(target.generation.get(), &target.binding)
            .map(|current| current.track)
    }

    fn observation_matches(
        &self,
        control: &MediaObservationControl,
        track: &MediaStreamTrack,
    ) -> bool {
        self.observation_track(control)
            .is_some_and(|current| same_js_object(&current, track))
    }

    pub(super) fn progress_observations(self: &Rc<Self>) {
        if self.is_closed() {
            return;
        }
        let candidates: Vec<_> = self
            .observations
            .borrow()
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                if entry.reply.is_none() || entry.attempting {
                    return None;
                }
                let control = entry.control.clone()?;
                Some((*id, control))
            })
            .collect();
        for (id, control) in candidates {
            let Some(track) = self.observation_track(&control) else {
                continue;
            };
            let mut observations = self.observations.borrow_mut();
            let Some(entry) = observations.entries.get_mut(&id) else {
                continue;
            };
            if entry.attempting || entry.control.as_ref() != Some(&control) {
                continue;
            }
            entry.attempting = true;
            drop(observations);
            let weak = Rc::downgrade(self);
            spawn_local(async move {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                inner.attempt_observation(control, track).await;
            });
        }
    }

    fn attempt_current(&self, control: &MediaObservationControl, track: &MediaStreamTrack) -> bool {
        let current = self
            .observations
            .borrow()
            .entries
            .get(&control.observation)
            .is_some_and(|entry| entry.reply.is_some() && entry.control.as_ref() == Some(control));
        !self.is_closed()
            && current
            && self.observation_matches(control, track)
            && !self.is_closed()
            && self
                .observations
                .borrow()
                .entries
                .get(&control.observation)
                .is_some_and(|entry| {
                    entry.reply.is_some() && entry.control.as_ref() == Some(control)
                })
    }

    fn finish_attempt(
        self: &Rc<Self>,
        control: &MediaObservationControl,
        source: &MediaStreamTrack,
    ) {
        let mut observations = self.observations.borrow_mut();
        let changed = if let Some(entry) = observations.entries.get_mut(&control.observation) {
            entry.attempting = false;
            entry.control.as_ref() != Some(control)
        } else {
            false
        };
        drop(observations);
        if changed
            || self
                .observation_track(control)
                .is_some_and(|current| !same_js_object(&current, source))
        {
            self.progress_observations();
        }
    }

    async fn attempt_observation(
        self: Rc<Self>,
        control: MediaObservationControl,
        source: MediaStreamTrack,
    ) {
        let authorized = self
            .observation_resource(ResourceCommand::AuthorizeMediaObservation {
                control: control.clone(),
            })
            .await;
        match authorized {
            Err(error) => {
                self.fail_observation(control, error).await;
                return;
            }
            Ok(ResourceResult::Updated) => {}
            Ok(_) => {
                self.finish_attempt(&control, &source);
                return;
            }
        }
        if !self.attempt_current(&control, &source) {
            self.finish_attempt(&control, &source);
            return;
        }
        // This is the WebIDL clone operation, not a clone of the Rust JS handle.
        let track = source.clone();
        let succeeded = input_is_live(&track);
        let completed = self
            .observation_resource(ResourceCommand::CompleteMediaObservation {
                control: control.clone(),
                succeeded,
            })
            .await;
        match completed {
            Err(error) => {
                track.stop();
                self.fail_observation(control, error).await;
                return;
            }
            Ok(ResourceResult::Updated) => {}
            Ok(_) => {
                track.stop();
                self.finish_attempt(&control, &source);
                return;
            }
        }
        if !succeeded || !self.attempt_current(&control, &source) {
            track.stop();
            let error = if self.observation_matches(&control, &source) && !succeeded {
                ErrorInfo::new(
                    ErrorCode::PlaybackFailed,
                    "Could not borrow the media track for playback",
                )
            } else {
                ErrorInfo::new(ErrorCode::Replaced, "Media observation target changed")
            };
            self.fail_observation(control, error).await;
            return;
        }
        let lease = Rc::new(Lease {
            inner: Rc::downgrade(&self),
            control: control.clone(),
            source,
            track,
            resume_enabled: Cell::new(false),
            closed: Cell::new(false),
        });
        let mut observations = self.observations.borrow_mut();
        let Some(entry) = observations.entries.get_mut(&control.observation) else {
            drop(observations);
            lease.retire();
            return;
        };
        entry.attempting = false;
        if entry.suspended {
            lease.suspend(true);
        }
        entry.lease = Rc::downgrade(&lease);
        let reply = entry.reply.take();
        drop(observations);
        if let Some(reply) = reply {
            let _ = reply.send(Ok(BrowserMediaObservation { lease }));
        } else {
            lease.retire();
        }
    }

    async fn cancel_observation(&self, id: MediaObservationId) {
        let entry = self.observations.borrow_mut().entries.remove(&id);
        if let Some(entry) = entry {
            if let Some(lease) = entry.lease.upgrade() {
                lease.stop();
            }
            if let Some(control) = entry.control {
                self.release_observation(control).await;
                return;
            }
        }
        let _ = self
            .input_resource(ResourceCommand::Release {
                owner: id.request(),
            })
            .await;
    }

    async fn fail_observation(&self, control: MediaObservationControl, error: ErrorInfo) {
        let entry = self
            .observations
            .borrow_mut()
            .entries
            .remove(&control.observation);
        if let Some(reply) = entry.and_then(|entry| entry.reply) {
            let _ = reply.send(Err(error));
        }
        self.release_observation(control).await;
    }

    async fn release_observation(&self, control: MediaObservationControl) {
        self.observations
            .borrow_mut()
            .entries
            .remove(&control.observation);
        let _ = self
            .input_resource(ResourceCommand::EndMediaObservation {
                control: control.clone(),
            })
            .await;
        let _ = self
            .input_resource(ResourceCommand::Release {
                owner: control.observation.request(),
            })
            .await;
    }

    pub(super) fn retire_observation_tracks(self: &Rc<Self>) {
        #[cfg(feature = "uniffi")]
        if let Ok(actor) = self.intent_actor() {
            let _ = actor.schedule_core_change();
        }
        let leases: Vec<_> = self
            .observations
            .borrow()
            .entries
            .values()
            .filter_map(|entry| entry.lease.upgrade())
            .collect();
        for lease in leases {
            if !self.observation_matches(&lease.control, &lease.source) {
                lease.retire();
            }
        }
        self.progress_observations();
    }

    pub(super) fn close_observations(&self) {
        let mut observations = self.observations.borrow_mut();
        observations.early.clear();
        let entries = std::mem::take(&mut observations.entries);
        drop(observations);
        let actor = self.actor.borrow().clone();
        for (id, mut entry) in entries {
            if let Some(lease) = entry.lease.upgrade() {
                lease.stop();
            }
            if let Some(reply) = entry.reply.take() {
                let _ = reply.send(Err(closed_error()));
            }
            if let Some(actor) = actor.clone() {
                spawn_local(async move {
                    if let Some(control) = entry.control
                        && let Ok(completion) = actor
                            .send_resource(ResourceCommand::EndMediaObservation { control })
                            .await
                    {
                        let _ = completion.await;
                    }
                    if let Ok(completion) = actor
                        .send_resource(ResourceCommand::Release {
                            owner: id.request(),
                        })
                        .await
                    {
                        let _ = completion.await;
                    }
                });
            }
        }
    }
}
