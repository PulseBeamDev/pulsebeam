use pulsebeam_core::fabric::media_source::MediaIdentity;

use crate::{
    fabric_node::fabric_owner::worker_media::RtpSourceEncoding,
    keys::TrackHandle,
    participant::{
        Connection,
        effect::{AttachRtpIngress, AttachedRtpIngress, RtpPublicationOffers},
    },
    track::{MAX_SIMULCAST_LAYERS, TrackMeta},
};
use pulsebeam_fabric::media::fanout::Emission;

use crate::fabric_node::router::FabricSourceHandle;

pub(crate) type RtpSourceHandles = arrayvec::ArrayVec<FabricSourceHandle, MAX_SIMULCAST_LAYERS>;

pub(crate) enum RtpOwnerEvent {
    Offered(Box<RtpPublicationOffers>),
    Attached(Box<RtpPublicationInstalled>),
}

pub(crate) struct RtpSourceInstall {
    pub(crate) command: AttachRtpIngress,
    pub(crate) identity: MediaIdentity,
    pub(crate) encoding: RtpSourceEncoding,
    pub(crate) emission: Emission,
}

pub(crate) struct RtpPublicationInstall {
    pub(crate) track: TrackHandle,
    pub(crate) meta: TrackMeta,
    pub(crate) sources: arrayvec::ArrayVec<RtpSourceInstall, MAX_SIMULCAST_LAYERS>,
}

pub(crate) struct RtpSourceInstalled {
    pub(crate) source: FabricSourceHandle,
    pub(crate) identity: MediaIdentity,
    pub(crate) encoding: RtpSourceEncoding,
    pub(crate) emission: Emission,
    pub(crate) attachment: Option<AttachedRtpIngress>,
}

pub(crate) struct RtpPublicationInstalled {
    pub(crate) track: TrackHandle,
    pub(crate) meta: TrackMeta,
    pub(crate) sources: arrayvec::ArrayVec<RtpSourceInstalled, MAX_SIMULCAST_LAYERS>,
}

impl RtpPublicationInstall {
    pub(crate) fn handles(&self) -> RtpSourceHandles {
        self.sources
            .iter()
            .map(|source| source.command.source)
            .collect()
    }

    pub(crate) fn attach(self, owner: &mut Connection) -> RtpPublicationInstalled {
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
