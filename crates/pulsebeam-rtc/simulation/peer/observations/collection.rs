use super::*;

macro_rules! media_collection {
    ($open:ident, $kind:ident, $reference:ident, $collection:ident, $state:ident, $updates:ident, $entry:ident, $track:ident, $frames:ident) => {
        impl RoomRef {
            pub fn $open(&self, filter: Option<agent_core::TrackFilter>) -> Arc<$reference> {
                Arc::new($reference {
                    room: self.runtime.clone(),
                    filter: filter.unwrap_or_default(),
                })
            }
        }

        pub struct $reference {
            room: crate::RoomRef,
            filter: agent_core::TrackFilter,
        }

        impl $reference {
            pub fn subscribe(&self) -> Result<Arc<$collection>, WebRtcError> {
                Ok(Arc::new($collection {
                    runtime: self.room.media_collection(
                        agent_core::SelectorTrackKind::$kind,
                        self.filter.clone(),
                    )?,
                    room: self.room.clone(),
                }))
            }
        }

        pub struct $collection {
            room: crate::RoomRef,
            runtime: crate::driver::MediaCollection,
        }

        impl $collection {
            pub fn state(&self) -> $state {
                $state::new(self.runtime.observer.state(), &self.room)
            }

            pub fn updates(&self) -> Result<Arc<$updates>, WebRtcError> {
                Ok(Arc::new($updates {
                    room: self.room.clone(),
                    runtime: self.runtime.observer.updates()?,
                }))
            }

            pub fn close(&self) {
                self.runtime.close();
            }
        }

        pub struct $state {
            pub observation_revision: u64,
            pub status: agent_core::CollectionStatus,
            pub tracks: Vec<$entry>,
            pub error: Option<core_ffi::ErrorInfo>,
        }

        pub struct $entry {
            pub participant_id: String,
            pub track_id: String,
            pub publication_id: String,
            pub track: Arc<$track>,
        }

        impl $state {
            fn new(state: agent_core::AdmittedMediaSnapshot, room: &crate::RoomRef) -> Self {
                Self {
                    observation_revision: state.observation_revision,
                    status: state.status,
                    tracks: state
                        .tracks
                        .into_iter()
                        .map(|admission| $entry {
                            participant_id: admission.participant_id().into(),
                            track_id: admission.track_id().into(),
                            publication_id: admission.publication_id().into(),
                            track: Arc::new($track {
                                room: room.clone(),
                                admission,
                            }),
                        })
                        .collect(),
                    error: state.error,
                }
            }
        }

        pub struct $track {
            room: crate::RoomRef,
            admission: agent_core::AdmittedMedia,
        }

        impl $track {
            pub fn frames(&self) -> Result<Arc<$frames>, WebRtcError> {
                Ok(Arc::new($frames::admitted(
                    self.room.clone(),
                    self.admission.clone(),
                )?))
            }

            pub async fn observe(
                &self,
                mode: ReceiveMode,
            ) -> Result<Arc<RemoteMediaReceiver>, WebRtcError> {
                Ok(Arc::new(RemoteMediaReceiver {
                    runtime: self
                        .room
                        .observe_admitted_media(self.admission.clone(), mode)
                        .await?,
                }))
            }
        }

        pub struct $updates {
            room: crate::RoomRef,
            runtime: agent_core::observer::MediaCollectionUpdates,
        }

        impl $updates {
            pub async fn next(&self) -> Result<Option<$state>, WebRtcError> {
                let next = self.runtime.next()?;
                Ok(next.await.map(|state| $state::new(state, &self.room)))
            }

            pub fn close(&self) {
                self.runtime.close();
            }
        }
    };
}

media_collection!(
    video,
    Video,
    VideoCollectionRef,
    VideoCollection,
    VideoCollectionState,
    VideoCollectionUpdates,
    VideoCollectionEntry,
    VideoTrack,
    VideoFrames
);
media_collection!(
    audio,
    Audio,
    AudioCollectionRef,
    AudioCollection,
    AudioCollectionState,
    AudioCollectionUpdates,
    AudioCollectionEntry,
    AudioTrack,
    AudioFrames
);
