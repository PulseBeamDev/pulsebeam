use crate::{
    entity::PublicationKey,
    keys::TrackHandle,
    rtp::fabric_ingress::RtpIngressShadow,
    shard::router::FabricSourceHandle,
    track::{MAX_SIMULCAST_LAYERS, Track, TrackMeta},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackRemoval {
    Withdrawn,
    SourceEnded,
}

#[derive(Debug, Clone)]
pub enum ParticipantEffect {
    TrackCandidateAdded {
        track: Box<Track>,
    },
    TrackCandidateRemoved {
        publication_id: crate::entity::PublicationKey,
        reason: TrackRemoval,
    },
    TrackSubscribed {
        publication_id: crate::entity::PublicationKey,
    },
    TrackUnsubscribed {
        publication_id: crate::entity::PublicationKey,
    },
    TrackPublished {
        publication_id: crate::entity::PublicationKey,
    },
    TrackUnpublished {
        publication_id: crate::entity::PublicationKey,
    },
}

impl ParticipantEffect {
    pub(crate) fn publication_id(&self) -> PublicationKey {
        match self {
            Self::TrackCandidateAdded { track } => track.id(),
            Self::TrackCandidateRemoved { publication_id, .. }
            | Self::TrackSubscribed { publication_id }
            | Self::TrackUnsubscribed { publication_id }
            | Self::TrackPublished { publication_id }
            | Self::TrackUnpublished { publication_id } => *publication_id,
        }
    }
}

pub(crate) struct ApplyEffect {
    pub(crate) effect: ParticipantEffect,
    pub(crate) track: TrackHandle,
}

pub(crate) type SimulcastIngress = arrayvec::ArrayVec<RtpIngressShadow, MAX_SIMULCAST_LAYERS>;

pub(crate) struct RtpPublicationOffers {
    pub(crate) track: TrackHandle,
    pub(crate) direct: Option<(TrackMeta, RtpIngressShadow)>,
    pub(crate) simulcast: Option<(TrackMeta, SimulcastIngress)>,
}

pub(crate) struct AttachRtpIngress {
    pub(crate) publication: PublicationKey,
    pub(crate) source: FabricSourceHandle,
    pub(crate) ingress: RtpIngressShadow,
}

pub(crate) struct AttachedRtpIngress {
    pub(crate) primary_ssrc: u32,
    pub(crate) sender_report: Option<pulsebeam_rtc::SenderReport>,
    pub(crate) authority: Option<super::publisher_authority::RtcPublisherAuthority>,
}
