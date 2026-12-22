//! Application names end here. Fabric treats the namespace and key as opaque UTF-8.
use super::{ParticipantId, ProjectRoomKey, PublicationKey, TrackId, TrackKind};
use crate::cluster::fabric::{
    edge::{Grant, Publication, Target},
    interest::{Selector, matches_segments},
    routing::Input,
};
use pulsebeam_core::{
    auth::grants::{Action, GrantSet, TrackFilter, TrackKind as GrantKind},
    fabric::Profile,
};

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
        Profile::Vp8 | Profile::Vp9 => None,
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
        Self::parse(room, &room.fabric_namespace(), publication)
    }

    fn parse(room: ProjectRoomKey, namespace: &str, publication: &Publication) -> Option<Self> {
        if publication.namespace != namespace {
            return None;
        }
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
        room: ProjectRoomKey,
        exact: Option<PublicationKey>,
        grants: &GrantSet,
        output: Option<(Target, u32)>,
        permits: impl Fn(SourceName, PublicationKey) -> bool + 'static,
    ) -> Option<Grant> {
        // An exact-P request must already name a concrete key, independent
        // of how narrow today's permissions happen to be.
        if exact.is_some() {
            self.selector(room, exact)?;
        }
        let action = if output.is_some() {
            Action::Subscribe
        } else {
            Action::Discover
        };
        let selectors = grants
            .track_filters(action, room.room.as_str())
            .filter_map(|filter| self.intersect(filter))
            .map(|pattern| pattern.selector(room, exact))
            .collect::<Option<_>>()?;
        Grant::scoped(selectors, output, authorize(room, permits))
    }

    /// The caller binds grants to this project and checks live authority on
    /// each match. Only the authorized intersection contributes interest.
    pub fn observe(
        self,
        room: ProjectRoomKey,
        exact: Option<PublicationKey>,
        grants: &GrantSet,
        visible: impl Fn(SourceName, PublicationKey) -> bool + 'static,
    ) -> Option<Grant> {
        self.scoped(room, exact, grants, None, visible)
    }

    pub fn subscribe(
        self,
        room: ProjectRoomKey,
        exact: Option<PublicationKey>,
        grants: &GrantSet,
        target: Target,
        selection: u32,
        deliver: impl Fn(SourceName, PublicationKey) -> bool + 'static,
    ) -> Option<Grant> {
        self.scoped(room, exact, grants, Some((target, selection)), deliver)
    }

    pub(crate) fn matches(&self, name: &SourceName) -> bool {
        matches_segments(self.segments().into_iter(), name.segments().into_iter())
    }
}

fn authorize(
    room: ProjectRoomKey,
    permits: impl Fn(SourceName, PublicationKey) -> bool,
) -> impl Fn(&Publication) -> bool {
    let namespace = room.fabric_namespace();
    move |publication| {
        SourceName::parse(room, &namespace, publication)
            .is_some_and(|name| permits(name, PublicationKey::new(name.kind, publication.id)))
    }
}
