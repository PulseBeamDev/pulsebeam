use super::*;

macro_rules! source {
    ($name:ident) => {
        pub struct $name {
            runtime: crate::ProducerInput,
        }

        impl $name {
            pub fn is_closed(&self) -> bool {
                self.runtime.is_closed()
            }
            pub async fn submit(&self, frame: InputFrame) -> Result<(), WebRtcError> {
                self.runtime.submit(frame).await.map_err(Into::into)
            }
            pub async fn capture_time_us(&self) -> Result<i64, WebRtcError> {
                self.runtime.capture_time_us().await.map_err(Into::into)
            }
            pub async fn close(&self) -> Result<(), WebRtcError> {
                self.runtime.close().await.map_err(Into::into)
            }
        }
    };
}

source!(VideoSource);
source!(AudioSource);

impl VideoSource {
    pub fn pipe_to(&self, publication: &VideoPublication) -> Result<Arc<Pipe>, WebRtcError> {
        Ok(Arc::new(Pipe {
            runtime: self.runtime.pipe_to(&publication.runtime)?,
        }))
    }

    pub async fn set_limits(
        &self,
        limits: Vec<EncodingLimits>,
    ) -> Result<Vec<EncodingState>, WebRtcError> {
        self.runtime.set_limits(limits).await.map_err(Into::into)
    }
    pub fn feedback(&self) -> Arc<FeedbackStream> {
        Arc::new(FeedbackStream {
            updates: self.runtime.feedback(),
        })
    }
}

macro_rules! publication {
    ($name:ident) => {
        pub struct $name {
            runtime: RuntimePublication,
        }

        impl $name {
            pub fn is_closed(&self) -> bool {
                self.runtime.is_closed()
            }
            pub fn state(&self) -> core_ffi::PublicationState {
                self.runtime.state()
            }
            pub fn updates(&self) -> Result<Arc<PublicationUpdates>, WebRtcError> {
                let updates = self.runtime.updates()?;
                Ok(Arc::new(PublicationUpdates { runtime: updates }))
            }
            pub async fn configure(
                &self,
                configuration: core_ffi::PublicationConfig,
            ) -> Result<(), WebRtcError> {
                self.runtime
                    .configure(configuration)
                    .await
                    .map_err(Into::into)
            }
            pub async fn close(&self) -> Result<(), WebRtcError> {
                self.runtime.close().await.map_err(Into::into)
            }
        }

        impl $name {
            pub async fn ready(&self) -> Result<(), WebRtcError> {
                self.runtime.ready().await.map_err(Into::into)
            }
        }
    };
}

publication!(VideoPublication);
publication!(AudioPublication);

impl AudioSource {
    pub fn pipe_to(&self, publication: &AudioPublication) -> Result<Arc<Pipe>, WebRtcError> {
        Ok(Arc::new(Pipe {
            runtime: self.runtime.pipe_to(&publication.runtime)?,
        }))
    }
}

pub struct Pipe {
    runtime: crate::Pipe,
}

impl Pipe {
    pub fn state(&self) -> core_ffi::PipeState {
        self.runtime.state()
    }

    pub fn updates(&self) -> Result<Arc<PipeUpdates>, WebRtcError> {
        let updates = self.runtime.updates()?;
        Ok(Arc::new(PipeUpdates { runtime: updates }))
    }

    pub async fn close(&self) -> Result<(), WebRtcError> {
        self.runtime.close().await.map_err(Into::into)
    }
}

pub struct PipeUpdates {
    runtime: agent_core::observer::PipeUpdates,
}

impl PipeUpdates {
    pub async fn next(&self) -> Result<Option<core_ffi::PipeState>, WebRtcError> {
        Ok(self.runtime.next()?.await)
    }

    pub fn close(&self) {
        self.runtime.close();
    }
}

pub struct PublicationUpdates {
    runtime: crate::PublicationUpdates,
}

impl PublicationUpdates {
    pub async fn next(&self) -> Result<Option<core_ffi::PublicationState>, WebRtcError> {
        self.runtime.next().await.map_err(Into::into)
    }
    pub fn close(&self) {
        self.runtime.close();
    }
}

pub struct LocalVideoTrack {
    runtime: crate::LocalVideoTrack,
}

pub struct LocalAudioTrack {
    runtime: crate::LocalAudioTrack,
}

impl LocalVideoTrack {
    pub fn publish(
        &self,
        options: Option<core_ffi::VideoPublishOptions>,
    ) -> Result<Arc<VideoPublication>, WebRtcError> {
        Ok(Arc::new(VideoPublication {
            runtime: self.runtime.publish(options.unwrap_or_default())?,
        }))
    }
}

impl LocalAudioTrack {
    pub fn publish(
        &self,
        options: Option<core_ffi::PublicationConfig>,
    ) -> Result<Arc<AudioPublication>, WebRtcError> {
        Ok(Arc::new(AudioPublication {
            runtime: self.runtime.publish(options.unwrap_or_default())?,
        }))
    }
}

pub struct RemoteVideoTrack {
    runtime: crate::RemoteVideoTrack,
}

impl RemoteVideoTrack {
    pub fn subscribe(
        &self,
        configuration: Option<core_ffi::VideoObservation>,
    ) -> Result<Arc<VideoSubscription>, WebRtcError> {
        let configuration = configuration.unwrap_or_else(|| core_ffi::VideoObservation {
            visible: true,
            ..Default::default()
        });
        let runtime = self.runtime.subscribe(configuration)?;
        let observer = runtime.video_observer()?;
        Ok(Arc::new(VideoSubscription { runtime, observer }))
    }
}

pub struct RemoteAudioTrack {
    runtime: crate::RemoteAudioTrack,
}

impl RemoteAudioTrack {
    pub fn subscribe(&self) -> Result<Arc<AudioSubscription>, WebRtcError> {
        let runtime = self.runtime.subscribe()?;
        let observer = runtime.audio_observer()?;
        Ok(Arc::new(AudioSubscription { runtime, observer }))
    }
}

macro_rules! subscription {
    ($name:ident, $state:ident, $observer:ident, $updates:ident) => {
        pub struct $name {
            runtime: RuntimeSubscription,
            observer: agent_core::observer::$observer,
        }

        impl $name {
            pub fn state(&self) -> core_ffi::$state {
                self.runtime.refresh_state();
                self.observer.state()
            }
            pub fn updates(&self) -> Result<Arc<$updates>, WebRtcError> {
                self.state();
                Ok(Arc::new($updates {
                    runtime: self.observer.updates()?,
                }))
            }
            pub fn is_closed(&self) -> bool {
                self.runtime.is_closed()
            }
            pub async fn observe(
                &self,
                mode: ReceiveMode,
            ) -> Result<Arc<RemoteMediaReceiver>, WebRtcError> {
                Ok(Arc::new(RemoteMediaReceiver {
                    runtime: self.runtime.observe(mode).await?,
                }))
            }
            pub async fn close(&self) -> Result<(), WebRtcError> {
                self.runtime.close().await.map_err(Into::into)
            }
        }
    };
}

subscription!(
    VideoSubscription,
    VideoSubscriptionState,
    VideoSubscriptionStateObserver,
    VideoSubscriptionUpdates
);
subscription!(
    AudioSubscription,
    AudioSubscriptionState,
    AudioSubscriptionStateObserver,
    AudioSubscriptionUpdates
);

impl VideoSubscription {
    pub fn frames(&self) -> Result<Arc<VideoFrames>, WebRtcError> {
        Ok(Arc::new(VideoFrames::new(
            self.runtime.clone(),
            self.observer.clone(),
        )?))
    }

    pub async fn configure(
        &self,
        configuration: core_ffi::VideoObservation,
    ) -> Result<(), WebRtcError> {
        self.runtime
            .configure_video(configuration)
            .await
            .map_err(Into::into)
    }
}

impl AudioSubscription {
    pub fn frames(&self) -> Result<Arc<AudioFrames>, WebRtcError> {
        Ok(Arc::new(AudioFrames::new(
            self.runtime.clone(),
            self.observer.clone(),
        )?))
    }
}

impl Agent {
    pub fn video(&self, track_id: String) -> Result<Arc<LocalVideoTrack>, WebRtcError> {
        Ok(Arc::new(LocalVideoTrack {
            runtime: self.0.video(track_id)?,
        }))
    }
    pub fn audio(&self, track_id: String) -> Result<Arc<LocalAudioTrack>, WebRtcError> {
        Ok(Arc::new(LocalAudioTrack {
            runtime: self.0.audio(track_id)?,
        }))
    }
    pub async fn create_video_input(
        &self,
        configuration: crate::VideoSourceConfig,
    ) -> Result<Arc<VideoSource>, WebRtcError> {
        Ok(Arc::new(VideoSource {
            runtime: self.0.create_video_input(configuration).await?,
        }))
    }
    pub async fn create_audio_input(&self) -> Result<Arc<AudioSource>, WebRtcError> {
        Ok(Arc::new(AudioSource {
            runtime: self.0.create_audio_input().await?,
        }))
    }
}

impl Participant {
    pub fn video(&self, track_id: String) -> Result<Arc<RemoteVideoTrack>, WebRtcError> {
        Ok(Arc::new(RemoteVideoTrack {
            runtime: self.runtime.video(track_id)?,
        }))
    }
    pub fn audio(&self, track_id: String) -> Result<Arc<RemoteAudioTrack>, WebRtcError> {
        Ok(Arc::new(RemoteAudioTrack {
            runtime: self.runtime.audio(track_id)?,
        }))
    }
}
