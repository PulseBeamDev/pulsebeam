use super::{Agent, Arc, ErrorCode, ErrorInfo, WebAgentError, new_ffi_object};
use agent_core::ffi;

use crate::receiver_preference::JitterBufferTarget;

#[derive(Default, uniffi::Record)]
pub struct AudioSubscriptionOptions {
    #[uniffi(default = None)]
    pub jitter_buffer_target: Option<f64>,
}

impl AudioSubscriptionOptions {
    fn resolve(self) -> Result<Option<JitterBufferTarget>, ErrorInfo> {
        JitterBufferTarget::validate(self.jitter_buffer_target)
    }
}

#[derive(Default, uniffi::Record)]
pub struct VideoSubscriptionOptions {
    #[uniffi(default = None)]
    pub visible: Option<bool>,
    #[uniffi(default = None)]
    pub height: Option<u32>,
    #[uniffi(default = None)]
    pub min_height: Option<u32>,
    #[uniffi(default = None)]
    pub min_fps: Option<u32>,
    #[uniffi(default = None)]
    pub priority: Option<u32>,
    #[uniffi(default = None)]
    pub jitter_buffer_target: Option<f64>,
}

impl VideoSubscriptionOptions {
    fn resolve(
        self,
    ) -> Result<(agent_core::VideoObservation, Option<JitterBufferTarget>), ErrorInfo> {
        let target = JitterBufferTarget::validate(self.jitter_buffer_target)?;
        let observation = ffi::VideoObservation {
            visible: self.visible.unwrap_or(true),
            height: self.height.unwrap_or_default(),
            min_height: self.min_height.unwrap_or_default(),
            min_fps: self.min_fps.unwrap_or_default(),
            priority: self.priority.unwrap_or_default(),
        };
        Ok((observation.into(), target))
    }
}

fn invalid_address() -> ErrorInfo {
    ErrorInfo::new(ErrorCode::InvalidArgument, "Invalid remote source address")
}

#[derive(uniffi::Object)]
pub struct RoomRef {
    pub(super) agent: Arc<Agent>,
    pub(super) room: String,
}

impl RoomRef {
    pub(super) fn new(agent: Arc<Agent>, room: String) -> Result<Self, WebAgentError> {
        agent_core::validate_room_name(&room).map_err(|_| invalid_address())?;
        Ok(Self { agent, room })
    }
}

#[uniffi::export]
impl RoomRef {
    pub fn name(&self) -> String {
        self.room.clone()
    }

    pub fn participant(&self, id: String) -> Result<Arc<Participant>, WebAgentError> {
        agent_core::validate_participant_id(&id).map_err(|_| invalid_address())?;
        Ok(new_ffi_object(Participant {
            #[cfg(target_arch = "wasm32")]
            agent: self.agent.clone(),
            room: self.room.clone(),
            id,
        }))
    }
}

#[derive(uniffi::Object)]
pub struct Participant {
    #[cfg(target_arch = "wasm32")]
    pub(super) agent: Arc<Agent>,
    room: String,
    id: String,
}

#[uniffi::export]
impl Participant {
    pub fn id(&self) -> String {
        self.id.clone()
    }

    pub fn video(&self, label: String) -> Result<Arc<RemoteVideoTrack>, WebAgentError> {
        RemoteVideoTrack::new(self, label)
    }

    pub fn audio(&self, label: String) -> Result<Arc<RemoteAudioTrack>, WebAgentError> {
        RemoteAudioTrack::new(self, label)
    }
}

impl Participant {
    pub(super) fn selector(
        &self,
        label: String,
    ) -> Result<agent_core::TrackSelector, WebAgentError> {
        let selector = agent_core::TrackSelector {
            room: self.room.clone(),
            participant_id: self.id.clone(),
            track_id: label,
        };
        selector.validate().map_err(|_| invalid_address())?;
        Ok(selector)
    }
}

macro_rules! subscription {
    ($track:ident, $subscription:ident, $state:ident, $observer:ident, $cursor:ident,
     $claim:ident, $options:ident, $configure:ident) => {
        #[derive(uniffi::Object)]
        pub struct $track {
            #[cfg(target_arch = "wasm32")]
            agent: Arc<Agent>,
            selector: agent_core::TrackSelector,
        }

        impl $track {
            fn new(participant: &Participant, label: String) -> Result<Arc<Self>, WebAgentError> {
                let selector = participant.selector(label)?;
                Ok(Arc::new(Self {
                    #[cfg(target_arch = "wasm32")]
                    agent: participant.agent.clone(),
                    selector,
                }))
            }
        }

        #[uniffi::export]
        impl $track {
            pub fn selector(&self) -> ffi::TrackSelector {
                self.selector.clone().into()
            }

            #[uniffi::method(default(options = None))]
            pub fn subscribe(
                &self,
                options: Option<$options>,
            ) -> Result<Arc<$subscription>, WebAgentError> {
                let options = options.unwrap_or_default().resolve()?;
                #[cfg(target_arch = "wasm32")]
                {
                    let (owner, observer) =
                        self.agent.runtime.$claim(self.selector.clone(), options)?;
                    Ok(Arc::new($subscription {
                        agent: self.agent.clone(),
                        owner,
                        observer,
                    }))
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let _ = options;
                    Err(super::browser_required())
                }
            }
        }

        #[derive(uniffi::Object)]
        pub struct $subscription {
            #[cfg(target_arch = "wasm32")]
            agent: Arc<Agent>,
            #[cfg(target_arch = "wasm32")]
            owner: u64,
            #[cfg(target_arch = "wasm32")]
            observer: std::rc::Rc<agent_core::observer::$observer>,
        }

        #[uniffi::export]
        impl $subscription {
            #[uniffi::method(default(options = None))]
            pub fn configure(&self, options: Option<$options>) -> Result<(), WebAgentError> {
                let options = options.unwrap_or_default().resolve()?;
                #[cfg(target_arch = "wasm32")]
                {
                    self.agent.runtime.$configure(self.owner, options)?;
                    Ok(())
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let _ = options;
                    Err(super::browser_required())
                }
            }

            pub fn state(&self) -> Result<ffi::$state, WebAgentError> {
                #[cfg(target_arch = "wasm32")]
                {
                    Ok(self.observer.state())
                }
                #[cfg(not(target_arch = "wasm32"))]
                Err(super::browser_required())
            }

            pub fn updates(&self) -> Result<Arc<$cursor>, WebAgentError> {
                #[cfg(target_arch = "wasm32")]
                {
                    let cursor = self.observer.updates().map_err(|_| {
                        ErrorInfo::new(ErrorCode::CapacityExceeded, "Observer capacity exceeded")
                    })?;
                    Ok(Arc::new($cursor { cursor }))
                }
                #[cfg(not(target_arch = "wasm32"))]
                Err(super::browser_required())
            }

            pub async fn close(&self) -> Result<(), WebAgentError> {
                #[cfg(target_arch = "wasm32")]
                if !self.observer.state().closed {
                    self.agent.runtime.release_media_owner(self.owner)?;
                }
                Ok(())
            }
        }

        state_cursor!($cursor, $state);
    };
}

subscription!(
    RemoteVideoTrack,
    VideoSubscription,
    VideoSubscriptionState,
    VideoSubscriptionStateObserver,
    VideoSubscriptionUpdates,
    claim_video,
    VideoSubscriptionOptions,
    configure_owned_video
);
subscription!(
    RemoteAudioTrack,
    AudioSubscription,
    AudioSubscriptionState,
    AudioSubscriptionStateObserver,
    AudioSubscriptionUpdates,
    claim_audio,
    AudioSubscriptionOptions,
    configure_owned_audio
);

#[cfg(target_arch = "wasm32")]
mod playback {
    use super::{ErrorCode, ErrorInfo, WebAgentError};
    use crate::{
        browser::media_observation::BrowserMediaObservation, ffi::retained_track::RetainedTrack,
    };
    use std::cell::RefCell;

    pub(super) struct Output {
        observation: BrowserMediaObservation,
        handle: RefCell<Option<RetainedTrack>>,
    }

    impl Output {
        pub(super) fn new(observation: BrowserMediaObservation) -> Result<Self, WebAgentError> {
            let track = observation
                .track()
                .ok_or_else(|| ErrorInfo::new(ErrorCode::Closed, "Playback output is closed"))?;
            let handle = RetainedTrack::new(&track)?;
            Ok(Self {
                observation,
                handle: RefCell::new(Some(handle)),
            })
        }

        pub(super) fn track(&self) -> Option<crate::ffi::WebMediaTrack> {
            if self.observation.is_closed() {
                self.handle.take();
            }
            self.handle.borrow().as_ref().map(RetainedTrack::handle)
        }

        pub(super) async fn close(&self) {
            self.handle.take();
            self.observation.close_local().await;
        }
    }
}

macro_rules! playback_output {
    ($subscription:ident, $output:ident) => {
        #[uniffi::export]
        impl $subscription {
            pub async fn playback_output(&self) -> Result<Arc<$output>, WebAgentError> {
                #[cfg(target_arch = "wasm32")]
                {
                    let observation = self
                        .agent
                        .runtime
                        .observe_exact_media(self.owner)
                        .await
                        .map_err(|_| {
                            if self.observer.state().closed {
                                ErrorInfo::new(ErrorCode::Closed, "Media subscription is closed")
                            } else {
                                ErrorInfo::new(
                                    ErrorCode::NotReady,
                                    "Playback output is unavailable",
                                )
                            }
                        })?;
                    Ok(Arc::new($output {
                        output: playback::Output::new(observation)?,
                    }))
                }
                #[cfg(not(target_arch = "wasm32"))]
                Err(super::browser_required())
            }
        }

        media_output!($output);
    };
}

macro_rules! media_output {
    ($output:ident) => {
        #[derive(uniffi::Object)]
        pub struct $output {
            #[cfg(target_arch = "wasm32")]
            output: playback::Output,
        }

        #[uniffi::export]
        impl $output {
            pub fn track(&self) -> Option<super::WebMediaTrack> {
                #[cfg(target_arch = "wasm32")]
                {
                    self.output.track()
                }
                #[cfg(not(target_arch = "wasm32"))]
                None
            }

            pub async fn close(&self) {
                #[cfg(target_arch = "wasm32")]
                self.output.close().await;
            }
        }
    };
}

mod collection;

playback_output!(VideoSubscription, WebVideoOutput);
playback_output!(AudioSubscription, WebAudioOutput);
