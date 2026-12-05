use std::collections::{HashSet, VecDeque};

use crate::{
    entity::{ConnectionId, PublicationKey},
    fabric_node::router::FabricSourceHandle,
    keys::TrackHandle,
    rtp::fabric_ingress::RtpIngressShadow,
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
            | Self::TrackPublished { publication_id }
            | Self::TrackUnpublished { publication_id } => *publication_id,
        }
    }
}

pub(crate) struct ApplyEffect {
    pub(crate) effect: ParticipantEffect,
    pub(crate) track: TrackHandle,
}

#[derive(Default)]
pub(crate) struct DeferredEffects(VecDeque<(ConnectionId, ParticipantEffect)>);

impl DeferredEffects {
    pub(crate) fn defer(&mut self, connection: ConnectionId, effect: ParticipantEffect) {
        self.0.push_back((connection, effect));
    }

    pub(crate) fn retry(&mut self, mut apply: impl FnMut(ConnectionId, ParticipantEffect) -> bool) {
        for _ in 0..self.0.len() {
            let Some((connection, effect)) = self.0.pop_front() else {
                break;
            };
            if !apply(connection, effect.clone()) {
                self.defer(connection, effect);
            }
        }
    }

    pub(crate) fn withdraw_candidates(&mut self, effects: &[(ConnectionId, ParticipantEffect)]) {
        if self.0.is_empty() {
            return;
        }
        let withdrawn = effects
            .iter()
            .filter_map(|(connection, effect)| {
                matches!(effect, ParticipantEffect::TrackCandidateRemoved { .. })
                    .then_some((*connection, effect.publication_id()))
            })
            .collect::<HashSet<_>>();
        if !withdrawn.is_empty() {
            self.0.retain(|(connection, effect)| {
                !matches!(effect, ParticipantEffect::TrackCandidateAdded { .. })
                    || !withdrawn.contains(&(*connection, effect.publication_id()))
            });
        }
    }

    pub(crate) fn end_publication(&mut self, publication: PublicationKey) {
        self.0
            .retain(|(_, effect)| effect.publication_id() != publication);
    }

    pub(crate) fn end_mirror(&mut self, publication: PublicationKey, publisher: ConnectionId) {
        self.0.retain(|(_, effect)| {
            !matches!(effect, ParticipantEffect::TrackCandidateAdded { track }
                if track.id() == publication && track.meta().connection_id == publisher)
        });
    }

    pub(crate) fn retire_connection(&mut self, connection: ConnectionId) {
        self.0.retain(|(owner, _)| *owner != connection);
    }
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
    pub(crate) authority: Option<super::media_authority::MediaAuthority>,
}
