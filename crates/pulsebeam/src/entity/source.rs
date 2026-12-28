//! Application names end here. Fabric treats the namespace and key as opaque UTF-8.
use super::{ParticipantId, ProjectId, ProjectRoomKey, PublicationKey, RoomId, TrackId, TrackKind};
use crate::cluster::fabric::{
    edge::{Grant, Publication, Target},
    routing::{Input, InterestScope},
};
use pulsebeam_core::fabric::selector::{Selector, matches_segments};
use pulsebeam_core::{
    auth::grants::{Action, GrantSet, TrackFilter, TrackKind as GrantKind},
    fabric::Profile,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackRefusal {
    InvalidSelector,
    Denied,
    Capacity,
}

impl From<TrackRefusal> for crate::cluster::fabric::interest::Error {
    fn from(refusal: TrackRefusal) -> Self {
        match refusal {
            TrackRefusal::InvalidSelector => Self::Invalid,
            TrackRefusal::Denied => Self::Denied,
            TrackRefusal::Capacity => Self::Capacity,
        }
    }
}

impl ProjectRoomKey {
    /// Application IDs exclude slash and star. No escaping or normalization is needed.
    pub fn fabric_namespace(self) -> String {
        format!("{}/{}", self.project, self.room)
    }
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

/// A logical name can identify multiple simultaneous publications.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourceName {
    pub room: ProjectRoomKey,
    pub participant: ParticipantId,
    pub kind: TrackKind,
    pub track_id: TrackId,
}

impl SourceName {
    fn segments(&self) -> [&str; 3] {
        [
            self.participant.as_str(),
            kind_name(self.kind),
            self.track_id.as_str(),
        ]
    }

    pub fn publish(self, publication: PublicationKey, profile: Profile) -> Option<Input<'static>> {
        if publication.kind() != self.kind || profile_kind(profile)? != self.kind {
            return None;
        }
        Some(Input::Publish {
            id: publication.publication_id(),
            namespace: self.room.fabric_namespace(),
            key: self.segments().join("/"),
            profile,
        })
    }

    /// Resolve only in the caller's exact room. An incoming namespace is not
    /// authority to select a different project or to canonicalize aliases.
    pub fn resolve(room: ProjectRoomKey, publication: &Publication) -> Option<Self> {
        if publication.namespace != room.fabric_namespace() {
            return None;
        }
        Self::parse(room, publication)
    }

    fn parse(room: ProjectRoomKey, publication: &Publication) -> Option<Self> {
        let kind = profile_kind(publication.profile)?;
        let mut parts = publication.key.split('/');
        let participant = ParticipantId::new(parts.next()?).ok()?;
        if parts.next()? != kind_name(kind) {
            return None;
        }
        let track_id = TrackId::new(parts.next()?).ok()?;
        parts.next().is_none().then_some(Self {
            room,
            participant,
            kind,
            track_id,
        })
    }
}

/// A missing application component spans exactly one segment, never a namespace.
#[derive(Clone, Copy, Default)]
pub struct TrackPattern {
    pub participant: Option<ParticipantId>,
    pub kind: Option<TrackKind>,
    pub track: Option<TrackId>,
}

/// A project-wide selector expands only over provisioned application rooms.
/// A publication-specific operation always requires one concrete room.
pub enum TrackScope<'a> {
    Room(ProjectRoomKey),
    Project(ProjectId, InterestScope<'a>),
}

impl TrackPattern {
    fn segments(&self) -> [&str; 3] {
        [
            self.participant.as_ref().map_or("*", ParticipantId::as_str),
            self.kind.map_or("*", kind_name),
            self.track.as_ref().map_or("*", TrackId::as_str),
        ]
    }

    pub fn selector(self, room: ProjectRoomKey, exact: Option<PublicationKey>) -> Option<Selector> {
        if exact.is_some_and(|p| Some(p.kind()) != self.kind) {
            return None;
        }
        Selector::new(
            room.fabric_namespace(),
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

    fn scoped(
        self,
        scope: TrackScope<'_>,
        exact: Option<PublicationKey>,
        grants: &GrantSet,
        action: Action,
        output: Option<(Target, u32)>,
        permits: impl Fn(SourceName, PublicationKey) -> bool + 'static,
    ) -> Result<Grant, TrackRefusal> {
        let mut selectors = BTreeSet::new();
        let mut rooms = BTreeMap::new();
        let mut include = |room: ProjectRoomKey, limit: usize| {
            let before = selectors.len();
            for pattern in grants
                .track_filters(action, room.room.as_str())
                .filter_map(|filter| self.intersect(filter))
            {
                selectors.insert(
                    pattern
                        .selector(room, exact)
                        .ok_or(TrackRefusal::InvalidSelector)?,
                );
                if selectors.len() > limit {
                    return Err(TrackRefusal::Capacity);
                }
            }
            if selectors.len() != before {
                rooms.insert(room.fabric_namespace(), room);
            }
            Ok(())
        };
        match scope {
            TrackScope::Room(room) => {
                // Permissions must not turn a wildcard request into a concrete exact-P key.
                if exact.is_some() {
                    self.selector(room, exact)
                        .ok_or(TrackRefusal::InvalidSelector)?;
                }
                include(room, pulsebeam_core::auth::grants::MAX_GRANTS)?;
            }
            TrackScope::Project(project, scope) => {
                if exact.is_some() {
                    return Err(TrackRefusal::InvalidSelector);
                }
                let prefix = format!("{project}/");
                for namespace in scope.namespaces() {
                    let Some(room) = namespace
                        .strip_prefix(&prefix)
                        .and_then(|s| RoomId::new(s).ok())
                    else {
                        continue;
                    };
                    include(ProjectRoomKey { project, room }, scope.capacity())?;
                }
            }
        }
        Grant::scoped(selectors, output, move |publication| {
            rooms
                .get(&publication.namespace)
                .and_then(|&room| SourceName::parse(room, publication))
                .is_some_and(|name| permits(name, PublicationKey::new(name.kind, publication.id)))
        })
        .ok_or(TrackRefusal::Denied)
    }

    /// The caller binds grants to this project and checks live authority on
    /// each match. Only the authorized intersection contributes interest.
    pub fn observe(
        self,
        scope: TrackScope<'_>,
        exact: Option<PublicationKey>,
        grants: &GrantSet,
        visible: impl Fn(SourceName, PublicationKey) -> bool + 'static,
    ) -> Result<Grant, TrackRefusal> {
        self.scoped(scope, exact, grants, Action::Discover, None, visible)
    }

    /// Resolve names under Subscribe authority without selecting packets.
    /// Each resulting receiver still needs a separately authorized exact P.
    pub fn pending(
        self,
        scope: TrackScope<'_>,
        grants: &GrantSet,
        visible: impl Fn(SourceName, PublicationKey) -> bool + 'static,
    ) -> Result<Grant, TrackRefusal> {
        self.scoped(scope, None, grants, Action::Subscribe, None, visible)
    }

    pub fn subscribe(
        self,
        scope: TrackScope<'_>,
        exact: Option<PublicationKey>,
        grants: &GrantSet,
        target: Target,
        selection: u32,
        deliver: impl Fn(SourceName, PublicationKey) -> bool + 'static,
    ) -> Result<Grant, TrackRefusal> {
        self.scoped(
            scope,
            exact,
            grants,
            Action::Subscribe,
            Some((target, selection)),
            deliver,
        )
    }

    pub(crate) fn matches(&self, name: &SourceName) -> bool {
        matches_segments(self.segments().into_iter(), name.segments().into_iter())
    }
}
