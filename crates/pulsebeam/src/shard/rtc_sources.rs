use pulsebeam_core::fabric::media_source::MediaIdentity;

use crate::{
    keys::TrackHandle,
    participant::{
        Connection,
        effect::{AttachRtpIngress, AttachedRtpIngress, RtpPublicationOffers},
    },
    route::fabric::{RtpSourceEncoding, local::Emission},
    track::{MAX_SIMULCAST_LAYERS, TrackMeta},
};

use super::router::FabricSourceHandle;

pub(super) type RtpSourceHandles = arrayvec::ArrayVec<FabricSourceHandle, MAX_SIMULCAST_LAYERS>;

pub(super) enum RtpOwnerEvent {
    Offered(Box<RtpPublicationOffers>),
    Attached(Box<RtpPublicationInstalled>),
}

pub(super) struct RtpSourceInstall {
    pub(super) command: AttachRtpIngress,
    pub(super) identity: MediaIdentity,
    pub(super) encoding: RtpSourceEncoding,
    pub(super) emission: Emission,
}

pub(super) struct RtpPublicationInstall {
    pub(super) track: TrackHandle,
    pub(super) meta: TrackMeta,
    pub(super) sources: arrayvec::ArrayVec<RtpSourceInstall, MAX_SIMULCAST_LAYERS>,
}

pub(super) struct RtpSourceInstalled {
    pub(super) source: FabricSourceHandle,
    pub(super) identity: MediaIdentity,
    pub(super) encoding: RtpSourceEncoding,
    pub(super) emission: Emission,
    pub(super) attachment: Option<AttachedRtpIngress>,
}

pub(super) struct RtpPublicationInstalled {
    pub(super) track: TrackHandle,
    pub(super) meta: TrackMeta,
    pub(super) sources: arrayvec::ArrayVec<RtpSourceInstalled, MAX_SIMULCAST_LAYERS>,
}

impl RtpPublicationInstall {
    pub(super) fn handles(&self) -> RtpSourceHandles {
        self.sources
            .iter()
            .map(|source| source.command.source)
            .collect()
    }

    pub(super) fn attach(self, owner: &mut Connection) -> RtpPublicationInstalled {
        let mut failed = false;
        let sources = self
            .sources
            .into_iter()
            .map(|install| {
                let source = install.command.source;
                let attachment = (!failed)
                    .then(|| owner.attach_fabric_media_source(install.command))
                    .flatten();
                failed |= attachment.is_none();
                RtpSourceInstalled {
                    source,
                    identity: install.identity,
                    encoding: install.encoding,
                    emission: install.emission,
                    attachment,
                }
            })
            .collect();
        RtpPublicationInstalled {
            track: self.track,
            meta: self.meta,
            sources,
        }
    }
}
