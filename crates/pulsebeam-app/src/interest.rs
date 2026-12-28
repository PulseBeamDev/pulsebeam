use super::{Address, SubscriptionSelector};
use pulsebeam_core::{
    auth::grants::{Action, GrantSet, TrackFilter, TrackKind as GrantKind},
    fabric::{
        Profile,
        selector::{Selector, matches_segments},
    },
    identity::{ParticipantId, ProjectId, PublicationKey, RoomId, TrackId, TrackKind},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackRefusal {
    InvalidSelector,
    Denied,
    Capacity,
}

pub fn namespace(project: ProjectId, room: RoomId) -> String {
    format!("{project}/{room}")
}

fn kind_name(kind: TrackKind) -> &'static str {
    match kind {
        TrackKind::Audio => "audio",
        TrackKind::Video => "video",
        TrackKind::Data => "data",
    }
}

fn profile_kind(profile: Profile) -> Option<TrackKind> {
    match profile {
        Profile::Opus => Some(TrackKind::Audio),
        Profile::Av1 | Profile::H264 => Some(TrackKind::Video),
        Profile::Opaque => Some(TrackKind::Data),
        Profile::Vp8 | Profile::Vp9 | Profile::H264Independent | Profile::Av1Independent => None,
    }
}

impl Address {
    fn segments(&self) -> [&str; 3] {
        [
            self.participant.as_str(),
            kind_name(self.kind),
            self.track.as_str(),
        ]
    }

    pub fn publication_key(self, publication: PublicationKey, profile: Profile) -> Option<String> {
        (publication.kind() == self.kind && profile_kind(profile)? == self.kind)
            .then(|| self.segments().join("/"))
    }

    pub fn parse(room: RoomId, profile: Profile, key: &str) -> Option<Self> {
        let kind = profile_kind(profile)?;
        let mut parts = key.split('/');
        let participant = ParticipantId::new(parts.next()?).ok()?;
        if parts.next()? != kind_name(kind) {
            return None;
        }
        let track_id = TrackId::new(parts.next()?).ok()?;
        parts.next().is_none().then_some(Self {
            room,
            participant,
            kind,
            track: track_id,
        })
    }
}

#[derive(Clone, Copy, Default)]
pub struct Pattern {
    pub participant: Option<ParticipantId>,
    pub kind: Option<TrackKind>,
    pub track: Option<TrackId>,
}

impl SubscriptionSelector {
    pub fn pattern(self) -> Pattern {
        Pattern {
            participant: self.participant.literal(),
            kind: self.kind.literal(),
            track: self.track.literal(),
        }
    }
    pub fn matches(self, project: ProjectId, address: Address) -> bool {
        self.project.matches(project)
            && self.room.matches(address.room)
            && self.pattern().matches(address)
    }
}

#[derive(Clone)]
pub struct Interest {
    pub selectors: BTreeSet<Selector>,
    pub rooms: BTreeMap<String, RoomId>,
}

impl Pattern {
    fn segments(&self) -> [&str; 3] {
        [
            self.participant.as_ref().map_or("*", ParticipantId::as_str),
            self.kind.map_or("*", kind_name),
            self.track.as_ref().map_or("*", TrackId::as_str),
        ]
    }

    pub fn selector(
        self,
        project: ProjectId,
        room: RoomId,
        exact: Option<PublicationKey>,
    ) -> Option<Selector> {
        if exact.is_some_and(|p| Some(p.kind()) != self.kind) {
            return None;
        }
        Selector::new(
            namespace(project, room),
            self.segments().join("/"),
            exact.map(PublicationKey::publication_id),
        )
        .ok()
    }

    fn intersect(self, filter: TrackFilter<'_>) -> Option<Self> {
        fn narrow<T: Copy + Eq>(request: Option<T>, permit: Option<T>) -> Option<Option<T>> {
            match (request, permit) {
                (Some(a), Some(b)) if a != b => None,
                _ => Some(request.or(permit)),
            }
        }
        // Grant literals use a broader alphabet than application IDs. Never
        // interpret an unrepresentable literal as a wildcard.
        let participant = filter
            .participant
            .map(ParticipantId::new)
            .transpose()
            .ok()?;
        let track = filter.label.map(TrackId::new).transpose().ok()?;
        let kind = filter.kind.map(|kind| match kind {
            GrantKind::Audio => TrackKind::Audio,
            GrantKind::Video => TrackKind::Video,
            GrantKind::Data => TrackKind::Data,
        });
        Some(Self {
            participant: narrow(self.participant, participant)?,
            kind: narrow(self.kind, kind)?,
            track: narrow(self.track, track)?,
        })
    }

    pub fn matches(self, name: Address) -> bool {
        matches_segments(self.segments().into_iter(), name.segments().into_iter())
    }

    pub fn room(
        self,
        project: ProjectId,
        room: RoomId,
        exact: Option<PublicationKey>,
        grants: &GrantSet,
        action: Action,
    ) -> Result<Interest, TrackRefusal> {
        if exact.is_some() {
            self.selector(project, room, exact)
                .ok_or(TrackRefusal::InvalidSelector)?;
        }
        self.scoped(
            project,
            [room],
            exact,
            grants,
            action,
            pulsebeam_core::auth::grants::MAX_GRANTS,
        )
    }

    pub fn project<'a>(
        self,
        project: ProjectId,
        namespaces: impl Iterator<Item = &'a str>,
        limit: usize,
        grants: &GrantSet,
        action: Action,
    ) -> Result<Interest, TrackRefusal> {
        let prefix = format!("{project}/");
        let rooms = namespaces.filter_map(|name| RoomId::new(name.strip_prefix(&prefix)?).ok());
        self.scoped(project, rooms, None, grants, action, limit)
    }

    fn scoped(
        self,
        project: ProjectId,
        scope: impl IntoIterator<Item = RoomId>,
        exact: Option<PublicationKey>,
        grants: &GrantSet,
        action: Action,
        limit: usize,
    ) -> Result<Interest, TrackRefusal> {
        let mut selectors = BTreeSet::new();
        let mut rooms = BTreeMap::new();
        for room in scope {
            let before = selectors.len();
            for pattern in grants
                .track_filters(action, room.as_str())
                .filter_map(|filter| self.intersect(filter))
            {
                selectors.insert(
                    pattern
                        .selector(project, room, exact)
                        .ok_or(TrackRefusal::InvalidSelector)?,
                );
                if selectors.len() > limit {
                    return Err(TrackRefusal::Capacity);
                }
            }
            if selectors.len() != before {
                rooms.insert(namespace(project, room), room);
            }
        }
        if selectors.is_empty() {
            return Err(TrackRefusal::Denied);
        }
        Ok(Interest { selectors, rooms })
    }
}
