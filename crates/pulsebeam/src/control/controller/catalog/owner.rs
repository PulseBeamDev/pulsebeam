use super::{ControllerActor, ParticipantId, ReadScope, limits, wire};
use crate::control::topology::named_track;
use pulsebeam_app::owner::Discovery;
use pulsebeam_core::fabric::discovery::View;

/// One bounded read of the publication index. The wire groups by publisher
/// name, but every descriptor is checked against its own exact origin.
pub(super) struct RoomQuery<'a> {
    scope: ReadScope,
    controller: &'a ControllerActor,
    discovery: Discovery<'a>,
    member: Option<&'a View>,
}

impl<'a> RoomQuery<'a> {
    pub(super) fn authorized(
        controller: &'a ControllerActor,
        scope: ReadScope,
    ) -> Result<Self, wire::FailureCode> {
        let owner = controller
            .core
            .registry
            .owner(scope.viewer)
            .filter(|owner| owner.revision() == scope.authorization)
            .ok_or(wire::FailureCode::ResourceGone)?;
        let discovery = owner
            .discover(
                scope.room.project,
                scope.room.room,
                crate::clock::unix_now(),
            )
            .map_err(|_| wire::FailureCode::PermissionDenied)?;
        Ok(Self {
            scope,
            controller,
            discovery,
            member: None,
        })
    }

    pub(super) fn include(&mut self, view: &'a View) {
        self.member = Some(view);
    }

    pub(super) fn revision(&self) -> u64 {
        self.controller
            .lifecycle
            .room_catalog_version(self.scope.room)
    }

    fn visible(&self, track: &crate::track::Track) -> bool {
        let room = self.scope.room;
        named_track(track).is_some_and(|name| {
            self.discovery.allows(
                name.in_project(room.project).address(),
                crate::clock::unix_now(),
            )
        })
    }

    fn declared(&self, view: &View, track: &crate::track::Track) -> bool {
        view.get(track.id().publication_id())
            .and_then(|p| {
                self.controller
                    .lifecycle
                    .declared_source(self.scope.room, p)
            })
            .is_some_and(|candidate| candidate.id() == track.id())
    }

    // A peer's descriptor and its declaration arrive independently.
    pub(super) fn check_coverage(
        &self,
        view: &View,
        after: &mut Option<crate::entity::PublicationKey>,
        budget: &mut usize,
    ) -> std::task::Poll<bool> {
        use std::task::Poll;
        let lifecycle = &self.controller.lifecycle;
        for track in lifecycle.room_sources_after(self.scope.room, *after) {
            let Some(remaining) = budget.checked_sub(1) else {
                return Poll::Pending;
            };
            *budget = remaining;
            *after = Some(track.id());
            if lifecycle.member_import(track) && self.visible(track) && !self.declared(view, track)
            {
                return Poll::Ready(false);
            }
        }
        Poll::Ready(true)
    }

    pub(super) fn next(&self, after: Option<&str>) -> Result<Option<Candidate>, wire::FailureCode> {
        let room = self.scope.room;
        let lifecycle = &self.controller.lifecycle;
        let after = after
            .map(ParticipantId::new)
            .transpose()
            .map_err(|_| wire::FailureCode::ResourceGone)?;
        let Some((participant, sources)) = lifecycle.catalog_publishers(room, after) else {
            return Ok(None);
        };
        let mut tracks = Vec::new();
        for (index, track) in sources.enumerate() {
            if index >= limits::MAX_TRACKS_PER_PARTICIPANT {
                return Err(wire::FailureCode::CapacityExceeded);
            }
            if !self.visible(track) {
                continue;
            }
            if lifecycle.member_import(track) {
                if !self.member.is_some_and(|view| self.declared(view, track)) {
                    continue;
                }
            } else if lifecycle
                .network_source(room, track.id(), &self.controller.core.registry)
                .is_none()
            {
                continue;
            }
            tracks.push(
                crate::control::native::track_descriptor(track)
                    .ok_or(wire::FailureCode::InternalFailure)?,
            );
        }
        let canonical = participant.to_string();
        let entry =
            (!tracks.is_empty()).then(|| participant_entry(room.room.as_str(), &canonical, tracks));
        Ok(Some(Candidate { canonical, entry }))
    }
}

pub(super) struct Candidate {
    pub(super) canonical: String,
    pub(super) entry: Option<wire::CatalogParticipantEntry>,
}

fn participant_entry(
    literal: &str,
    participant: &str,
    mut tracks: Vec<wire::Track>,
) -> wire::CatalogParticipantEntry {
    tracks.sort_by(|left, right| left.publication_id.cmp(&right.publication_id));
    wire::CatalogParticipantEntry {
        participant: Some(wire::Participant {
            participant_id: participant.to_owned(),
            room_id: literal.to_owned(),
        }),
        tracks,
    }
}
