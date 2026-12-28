//! Application names end here. Fabric treats the namespace and key as opaque UTF-8.
use super::{ParticipantId, ProjectId, ProjectRoomKey, PublicationKey, TrackId, TrackKind};
use crate::cluster::fabric::{
    edge::{Grant, Publication, Target},
    routing::{Input, InterestScope},
};
use pulsebeam_app::{
    Address,
    interest::{self, Pattern, TrackRefusal},
};
use pulsebeam_core::fabric::selector::Selector;
use pulsebeam_core::{
    auth::grants::{Action, GrantSet},
    fabric::Profile,
};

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
        interest::namespace(self.project, self.room)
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
    pub fn address(self) -> Address {
        Address {
            room: self.room.room,
            participant: self.participant,
            kind: self.kind,
            track: self.track_id,
        }
    }

    pub fn publish(self, publication: PublicationKey, profile: Profile) -> Option<Input<'static>> {
        Some(Input::Publish {
            id: publication.publication_id(),
            namespace: self.room.fabric_namespace(),
            key: self.address().publication_key(publication, profile)?,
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
        let address = Address::parse(room.room, publication.profile, &publication.key)?;
        Some(Self {
            room,
            participant: address.participant,
            kind: address.kind,
            track_id: address.track,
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

impl From<pulsebeam_app::SubscriptionSelector> for TrackPattern {
    fn from(selector: pulsebeam_app::SubscriptionSelector) -> Self {
        let Pattern {
            participant,
            kind,
            track,
        } = selector.pattern();
        Self {
            participant,
            kind,
            track,
        }
    }
}

impl TrackPattern {
    fn pattern(self) -> Pattern {
        Pattern {
            participant: self.participant,
            kind: self.kind,
            track: self.track,
        }
    }

    pub fn selector(self, room: ProjectRoomKey, exact: Option<PublicationKey>) -> Option<Selector> {
        self.pattern().selector(room.project, room.room, exact)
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
        let pattern = self.pattern();
        let (project, interest) = match scope {
            TrackScope::Room(room) => (
                room.project,
                pattern.room(room.project, room.room, exact, grants, action)?,
            ),
            TrackScope::Project(project, scope) if exact.is_none() => (
                project,
                pattern.project(
                    project,
                    scope.namespaces(),
                    scope.capacity(),
                    grants,
                    action,
                )?,
            ),
            TrackScope::Project(..) => return Err(TrackRefusal::InvalidSelector),
        };
        let interest::Interest { selectors, rooms } = interest;
        Grant::scoped(selectors, output, move |publication| {
            rooms
                .get(&publication.namespace)
                .and_then(|&room| SourceName::parse(ProjectRoomKey { project, room }, publication))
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
}
