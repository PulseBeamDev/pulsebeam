use super::{ControllerActor, ParticipantId, ProjectRoomKey, ReadScope, limits, wire};
use crate::control::{permissions::ResourcePermissions, registry::ParticipantMeta};
use pulsebeam_core::auth::grants::Action;
use std::time::SystemTime;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::control::controller) struct Revision {
    pub(in crate::control::controller) presence: u64,
    pub(in crate::control::controller) publications: u64,
}

/// An authorized read of this node's materialized room, independent of media
/// routes. Holding the controller borrow fixes which state a scan step reads.
pub(in crate::control::controller) struct RoomQuery<'a> {
    scope: ReadScope,
    local: LocalRead<'a>,
    member: Option<&'a super::member::View>,
}

struct LocalRead<'a> {
    controller: &'a ControllerActor,
    room: ProjectRoomKey,
    permissions: &'a ResourcePermissions,
}

impl<'a> RoomQuery<'a> {
    pub(super) fn include(&mut self, view: &'a super::member::View) {
        self.member = Some(view);
    }

    // Ownership and Declare travel independently. A live, authorized
    // ownership fact without its declaration means coverage is incomplete.
    pub(super) fn check_coverage(
        &self,
        view: &super::member::View,
        after: &mut Option<crate::entity::PublicationKey>,
        budget: &mut usize,
    ) -> std::task::Poll<bool> {
        use std::task::Poll;
        let local = &self.local;
        let lifecycle = &local.controller.lifecycle;
        for track in lifecycle.room_sources_after(local.room, *after) {
            let Some(remaining) = budget.checked_sub(1) else {
                return Poll::Pending;
            };
            *budget = remaining;
            *after = Some(track.id());
            let publisher = track.meta().origin.as_str();
            if lifecycle.member_import(track)
                && local.permissions.allows_source_at_room(
                    Action::Discover,
                    local.room.room.as_str(),
                    Some(publisher),
                    track,
                )
                && !view.records(publisher).iter().any(|p| {
                    p.id == track.id().publication_id()
                        && lifecycle.declared_source(local.room, p).is_some()
                })
            {
                return Poll::Ready(false);
            }
        }
        Poll::Ready(true)
    }

    pub(in crate::control::controller) fn authorized(
        controller: &'a ControllerActor,
        scope: ReadScope,
        permissions: &'a ResourcePermissions,
    ) -> Result<Self, wire::FailureCode> {
        Ok(Self {
            scope,
            local: LocalRead::authorized(controller, scope.room, permissions)?,
            member: None,
        })
    }
}

impl<'a> LocalRead<'a> {
    fn authorized(
        controller: &'a ControllerActor,
        room: ProjectRoomKey,
        permissions: &'a ResourcePermissions,
    ) -> Result<Self, wire::FailureCode> {
        let allowed = match permissions {
            ResourcePermissions::Grants { grants, .. } => grants.may_discover(room.room.as_str()),
            #[cfg(test)]
            ResourcePermissions::RoomBound => true,
            _ => false,
        };
        if !allowed {
            return Err(wire::FailureCode::PermissionDenied);
        }
        Ok(Self {
            controller,
            room,
            permissions,
        })
    }

    fn revision(&self) -> Revision {
        Revision {
            presence: self
                .controller
                .core
                .registry
                .room_catalog_version(self.room),
            publications: self.controller.lifecycle.room_catalog_version(self.room),
        }
    }

    fn next(&self, after: Option<&str>) -> Result<Option<Candidate>, wire::FailureCode> {
        let Some((canonical, participant, publisher)) = self
            .controller
            .core
            .registry
            .ordered_participants_in_room(&self.room, after)
            .next()
        else {
            return Ok(None);
        };
        let entry = catalog_entry(
            self.controller,
            self.permissions,
            self.room,
            self.room.room.as_str(),
            participant,
            publisher,
        )?;
        Ok(Some(Candidate {
            canonical: canonical.to_owned(),
            entry,
        }))
    }
}

impl RoomQuery<'_> {
    pub(super) fn revision(&self) -> Revision {
        self.local.revision()
    }
    pub(super) fn next(&self, after: Option<&str>) -> Result<Option<Candidate>, wire::FailureCode> {
        let local = self.local.next(after)?;
        if let Some((canonical, publications)) = self.member.and_then(|view| view.next(after))
            && local
                .as_ref()
                .is_none_or(|row| canonical < row.canonical.as_str())
        {
            let room = self.scope.room;
            let mut tracks = Vec::new();
            for publication in publications {
                // Neither ownership metadata alone nor a declaration with the
                // wrong origin, PT or key is sufficient to expose a track.
                let Some(track) = self
                    .local
                    .controller
                    .lifecycle
                    .declared_source(room, publication)
                else {
                    continue;
                };
                if self.local.permissions.allows_source_at_room(
                    Action::Discover,
                    room.room.as_str(),
                    Some(canonical),
                    track,
                ) {
                    if tracks.len() >= limits::MAX_TRACKS_PER_PARTICIPANT {
                        return Err(wire::FailureCode::CapacityExceeded);
                    }
                    tracks.push(
                        crate::control::native::track_descriptor(track)
                            .ok_or(wire::FailureCode::InternalFailure)?,
                    );
                }
            }
            let entry = (!tracks.is_empty())
                .then(|| participant_entry(room.room.as_str(), canonical, tracks));
            return Ok(Some(Candidate {
                canonical: canonical.to_owned(),
                entry,
            }));
        }
        Ok(local)
    }
}

#[derive(Clone)]
pub(in crate::control::controller) struct Candidate {
    pub(in crate::control::controller) canonical: String,
    pub(in crate::control::controller) entry: Option<wire::CatalogParticipantEntry>,
}

fn catalog_entry(
    controller: &ControllerActor,
    permissions: &ResourcePermissions,
    room: ProjectRoomKey,
    literal: &str,
    participant: ParticipantId,
    publisher: &ParticipantMeta,
) -> Result<Option<wire::CatalogParticipantEntry>, wire::FailureCode> {
    let presence = permissions.allows_at_room(
        Action::Discover,
        literal,
        Some(participant.as_str()),
        None,
        None,
    );
    let mut tracks = Vec::new();
    for (index, track) in controller
        .lifecycle
        .publisher_sources(room, participant, publisher.connection_id)
        .enumerate()
    {
        if index >= limits::MAX_TRACKS_PER_PARTICIPANT {
            return Err(wire::FailureCode::CapacityExceeded);
        }
        if !publisher.can_publish(track, SystemTime::now()) {
            continue;
        }
        if permissions.allows_source_at_room(
            Action::Discover,
            literal,
            Some(participant.as_str()),
            track,
        ) {
            tracks.push(
                crate::control::native::track_descriptor(track)
                    .ok_or(wire::FailureCode::InternalFailure)?,
            );
        }
    }
    if !presence && tracks.is_empty() {
        return Ok(None);
    }
    Ok(Some(participant_entry(
        literal,
        participant.as_str(),
        tracks,
    )))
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
