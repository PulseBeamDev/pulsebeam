use crate::entity::{ParticipantId, ProjectId, RoomId, SourceName, TrackId};
use crate::track::Track;
use pulsebeam_core::auth::grants::{Action, GrantSet, TrackKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Component<T> {
    Literal(T),
    Any,
}

impl<T: Copy + Eq> Component<T> {
    pub(super) fn literal(self) -> Option<T> {
        match self {
            Self::Literal(value) => Some(value),
            Self::Any => None,
        }
    }

    pub(super) fn matches(self, actual: T) -> bool {
        self.literal().is_none_or(|expected| expected == actual)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SubscriptionSelector {
    pub project: Component<ProjectId>,
    pub room: Component<RoomId>,
    pub participant: Component<ParticipantId>,
    pub kind: Component<crate::entity::TrackKind>,
    pub track: Component<TrackId>,
}

impl SubscriptionSelector {
    pub(super) fn pattern(self) -> crate::entity::TrackPattern {
        crate::entity::TrackPattern {
            participant: self.participant.literal(),
            kind: self.kind.literal(),
            track: self.track.literal(),
        }
    }
    pub(super) fn from_wire(
        spec: &pulsebeam_proto::state::SubscriptionSelectorSpec,
    ) -> Option<Self> {
        fn parse<T>(value: Option<&str>) -> Option<Component<T>>
        where
            T: std::str::FromStr,
        {
            match value {
                Some(value) => value.parse().ok().map(Component::Literal),
                None => Some(Component::Any),
            }
        }
        Some(Self {
            project: parse(spec.project_id.as_deref())?,
            room: parse(spec.room.as_deref())?,
            participant: parse(spec.participant_id.as_deref())?,
            kind: match spec.kind {
                Some(kind) => Component::Literal(super::native::track_kind(kind)?),
                None => Component::Any,
            },
            track: parse(spec.track_id.as_deref())?,
        })
    }
}

pub(super) fn grant_kind(kind: crate::entity::TrackKind) -> TrackKind {
    match kind {
        crate::entity::TrackKind::Audio => TrackKind::Audio,
        crate::entity::TrackKind::Video => TrackKind::Video,
        crate::entity::TrackKind::Data => TrackKind::Data,
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResourcePermissions {
    #[default]
    Denied,
    // Unrestricted unit-fixture policy is never an accepted credential profile.
    #[cfg(test)]
    RoomBound,
    Grants {
        joined_room: Option<RoomId>,
        grants: GrantSet,
    },
}

impl ResourcePermissions {
    pub(super) fn admits_selector(
        &self,
        project: ProjectId,
        selector: SubscriptionSelector,
    ) -> bool {
        if !selector.project.matches(project) {
            return false;
        }
        match self {
            Self::Denied => false,
            #[cfg(test)]
            Self::RoomBound => true,
            Self::Grants { grants, .. } => grants.may_match_subscription(
                selector.room.literal().as_ref().map(RoomId::as_str),
                selector
                    .participant
                    .literal()
                    .as_ref()
                    .map(ParticipantId::as_str),
                selector.kind.literal().map(grant_kind),
                selector.track.literal().as_ref().map(TrackId::as_str),
            ),
        }
    }

    pub(super) fn export_subscribe_scope(
        &self,
        project: ProjectId,
        selector: SubscriptionSelector,
    ) -> Option<pulsebeam_core::auth::grants::SubscribeScope> {
        if !selector.project.matches(project) {
            return None;
        }
        let Self::Grants { grants, .. } = self else {
            return None;
        };
        grants.subscribe_scope(
            selector.room.literal().as_ref().map(RoomId::as_str),
            selector
                .participant
                .literal()
                .as_ref()
                .map(ParticipantId::as_str),
            selector.kind.literal().map(grant_kind),
            selector.track.literal().as_ref().map(TrackId::as_str),
        )
    }

    pub(super) fn allows_selector_match(
        &self,
        project: ProjectId,
        selector: SubscriptionSelector,
        source: SourceName,
    ) -> bool {
        // Even Any project cannot escape the connection's authority.
        source.room.project == project
            && selector.project.matches(project)
            && selector.room.matches(source.room.room)
            && selector.pattern().matches(&source)
            && self.allows_at_room(
                Action::Subscribe,
                source.room.room.as_str(),
                Some(source.participant.as_str()),
                Some(grant_kind(source.kind)),
                Some(source.track_id.as_str()),
            )
    }

    pub(super) fn allows(
        &self,
        action: Action,
        participant: Option<&str>,
        kind: Option<TrackKind>,
        label: Option<&str>,
    ) -> bool {
        match self {
            Self::Denied => false,
            #[cfg(test)]
            Self::RoomBound => true,
            Self::Grants {
                joined_room,
                grants,
            } => joined_room
                .as_ref()
                .is_some_and(|room| grants.allows(action, room.as_str(), participant, kind, label)),
        }
    }

    pub(super) fn allows_join(&self, room: &RoomId) -> bool {
        self.allows_at_room(Action::Join, room.as_str(), None, None, None)
    }

    pub(super) fn allows_at_room(
        &self,
        action: Action,
        room: &str,
        participant: Option<&str>,
        kind: Option<TrackKind>,
        label: Option<&str>,
    ) -> bool {
        match self {
            Self::Denied => false,
            #[cfg(test)]
            Self::RoomBound => true,
            Self::Grants {
                joined_room,
                grants,
            } => {
                let scope_matches = !matches!(action, Action::Join | Action::Publish)
                    || joined_room
                        .as_ref()
                        .is_some_and(|joined| joined.as_str() == room);
                scope_matches && grants.allows(action, room, participant, kind, label)
            }
        }
    }

    pub(super) fn allows_source(
        &self,
        action: Action,
        publisher: Option<&str>,
        track: &Track,
    ) -> bool {
        let kind = match track {
            Track::Audio(_) => TrackKind::Audio,
            Track::Video(_) => TrackKind::Video,
            Track::Data(_) => TrackKind::Data,
        };
        self.allows(
            action,
            publisher,
            Some(kind),
            track
                .meta()
                .track_id
                .as_ref()
                .map(crate::entity::TrackId::as_str),
        )
    }

    pub(super) fn allows_source_at_room(
        &self,
        action: Action,
        room: &str,
        publisher: Option<&str>,
        track: &Track,
    ) -> bool {
        let kind = match track {
            Track::Audio(_) => TrackKind::Audio,
            Track::Video(_) => TrackKind::Video,
            Track::Data(_) => TrackKind::Data,
        };
        self.allows_at_room(
            action,
            room,
            publisher,
            Some(kind),
            track
                .meta()
                .track_id
                .as_ref()
                .map(crate::entity::TrackId::as_str),
        )
    }

    pub(super) fn has_subscription_kind_in_room(&self, room: &str, kind: TrackKind) -> bool {
        match self {
            Self::Denied => false,
            #[cfg(test)]
            Self::RoomBound => true,
            Self::Grants { grants, .. } => grants.may_subscribe(room, kind),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::{ProjectRoomKey, TrackRefusal, TrackScope};

    #[test]
    fn selector_wire_components_parse_as_typed_literals_or_any() {
        use pulsebeam_proto::state::{SubscriptionSelectorSpec, TrackKind as WireKind};

        let project = ProjectId::new();
        let spec = SubscriptionSelectorSpec {
            project_id: Some(project.to_string()),
            room: None,
            participant_id: Some("alice".into()),
            kind: Some(WireKind::Video as i32),
            track_id: None,
        };
        assert_eq!(
            SubscriptionSelector::from_wire(&spec),
            Some(SubscriptionSelector {
                project: Component::Literal(project),
                room: Component::Any,
                participant: Component::Literal(ParticipantId::new("alice").unwrap()),
                kind: Component::Literal(crate::entity::TrackKind::Video),
                track: Component::Any,
            })
        );
        for malformed in [
            SubscriptionSelectorSpec {
                project_id: Some("p_bad".into()),
                ..spec.clone()
            },
            SubscriptionSelectorSpec {
                room: Some("*".into()),
                ..spec.clone()
            },
            SubscriptionSelectorSpec {
                track_id: Some("camera*".into()),
                ..spec.clone()
            },
            SubscriptionSelectorSpec {
                kind: Some(WireKind::Unspecified as i32),
                ..spec
            },
        ] {
            assert!(SubscriptionSelector::from_wire(&malformed).is_none());
        }
    }

    #[test]
    fn wildcard_selector_does_not_widen_room_grants_or_project_authority() {
        let project = ProjectId::new();
        let room = ProjectRoomKey {
            project,
            room: RoomId::new("allowed").unwrap(),
        };
        let publisher = ParticipantId::new("alice").unwrap();
        let track = TrackId::new("camera").unwrap();
        let permissions = ResourcePermissions::Grants {
            joined_room: None,
            grants: serde_json::from_value(serde_json::json!([
                {"rooms": ["allowed"], "allow": ["subscribe"], "participant": "alice", "kind": "video", "label": "camera"}
            ])).unwrap(),
        };
        let selector = SubscriptionSelector {
            project: Component::Any,
            room: Component::Any,
            participant: Component::Any,
            kind: Component::Any,
            track: Component::Any,
        };
        let allows = |room, publisher| {
            permissions.allows_selector_match(
                project,
                selector,
                SourceName {
                    room,
                    participant: publisher,
                    kind: crate::entity::TrackKind::Video,
                    track_id: track,
                },
            )
        };
        assert!(permissions.admits_selector(project, selector));
        assert!(allows(room, publisher));
        assert!(!allows(
            ProjectRoomKey {
                project: ProjectId::new(),
                ..room
            },
            publisher
        ));
        assert!(!allows(
            ProjectRoomKey {
                room: RoomId::new("denied").unwrap(),
                ..room
            },
            publisher
        ));
        assert!(!allows(room, ParticipantId::new("bob").unwrap()));
        assert!(!permissions.admits_selector(
            project,
            SubscriptionSelector {
                project: Component::Literal(ProjectId::new()),
                ..selector
            }
        ));
        assert!(!permissions.admits_selector(
            project,
            SubscriptionSelector {
                track: Component::Literal(TrackId::new("other").unwrap()),
                ..selector
            }
        ));
    }

    #[test]
    fn typed_selector_and_fabric_share_exact_tenant_names_and_recheck_authority() {
        use crate::{
            cluster::fabric::{
                edge::{Change, Target},
                routing::{Input, Output, Routing},
            },
            entity::{PublicationId, PublicationKey, TrackKind},
        };
        use pulsebeam_core::fabric::Profile;
        use std::{cell::RefCell, num::NonZeroU64, rc::Rc};

        let project = ProjectId::new();
        let room = ProjectRoomKey {
            project,
            room: RoomId::new("stage").unwrap(),
        };
        let other = ProjectRoomKey {
            project: ProjectId::new(),
            ..room
        };
        let name = SourceName {
            room,
            participant: ParticipantId::new("Alice").unwrap(),
            kind: TrackKind::Video,
            track_id: TrackId::new("Main").unwrap(),
        };
        let grants: GrantSet = serde_json::from_value(serde_json::json!([
            {"rooms":["stage"],"allow":["subscribe","discover"],"participant":"Alice","kind":"video","label":"Main"}
        ])).unwrap();
        let policy = Rc::new(RefCell::new(ResourcePermissions::Grants {
            joined_room: None,
            grants: grants.clone(),
        }));
        let selector =
            SubscriptionSelector::from_wire(&pulsebeam_proto::state::SubscriptionSelectorSpec {
                participant_id: Some("Alice".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(policy.borrow().admits_selector(project, selector));
        let mut router = Routing::isolated(
            vec![room.fabric_namespace(), other.fabric_namespace()],
            2,
            5,
        );
        let live = policy.clone();
        let target = Target {
            connection: crate::entity::ConnectionId::new(),
            receiver: Some(NonZeroU64::MAX.get()),
        };
        let grant = selector
            .pattern()
            .subscribe(
                TrackScope::Room(room),
                None,
                &grants,
                target,
                1,
                move |s, p| {
                    assert_eq!(p.kind(), s.kind);
                    live.borrow().allows_selector_match(project, selector, s)
                },
            )
            .unwrap();
        let initial = router
            .submit(Input::Acquire(NonZeroU64::MIN, grant))
            .unwrap();
        assert!(matches!(
            initial.0.as_slice(),
            [Output::Local(Change::LocalComplete(_))]
        ));
        for denied in [
            SourceName {
                room: other,
                ..name
            },
            SourceName {
                participant: ParticipantId::new("alice").unwrap(),
                ..name
            },
            SourceName {
                track_id: TrackId::new("main").unwrap(),
                ..name
            },
        ] {
            let p = PublicationKey::Video(PublicationId::mint());
            assert!(
                router
                    .submit(denied.publish(p, Profile::Av1).unwrap())
                    .unwrap()
                    .0
                    .is_empty()
            );
        }
        let mut tickets = Vec::new();
        for profile in [Profile::Av1, Profile::H264] {
            let id = PublicationId::mint();
            let p = PublicationKey::Video(id);
            assert!(name.publish(p, Profile::Opus).is_none());
            assert!(name.publish(p, Profile::Vp8).is_none());
            assert!(selector.pattern().selector(room, Some(p)).is_none());
            let updates = router.submit(name.publish(p, profile).unwrap()).unwrap();
            let [
                Output::Local(Change::Available(ticket)),
                Output::Local(Change::Install(delivery)),
                Output::Publisher(pub_id, 1),
            ] = updates.0.as_slice()
            else {
                panic!("{updates:?}")
            };
            assert_eq!(*pub_id, id);
            assert_eq!(delivery.selected, *ticket);
            let publication = router.edge().resolve(*ticket).unwrap();
            assert_eq!(publication.key, "Alice/video/Main");
            assert!(SourceName::resolve(other, publication).is_none());
            tickets.push(*ticket);
        }
        let exact = crate::entity::TrackPattern {
            participant: Some(name.participant),
            kind: Some(name.kind),
            track: Some(name.track_id),
        };
        let first = PublicationKey::Video(tickets[0].publication);
        let observer = exact
            .observe(TrackScope::Room(room), Some(first), &grants, move |s, p| {
                s == name && p == first
            })
            .unwrap();
        let seen = router
            .submit(Input::Acquire(NonZeroU64::MAX, observer))
            .unwrap();
        assert!(
            matches!(seen.0.as_slice(),[Output::Local(Change::Available(ticket)),Output::Local(Change::LocalComplete(_))] if ticket.publication==first.publication_id())
        );
        *policy.borrow_mut() = ResourcePermissions::Denied;
        for &ticket in &tickets {
            assert!(router.edge().resolve(ticket).is_none());
        }
        let withdrawn = router.submit(Input::Reauthorize).unwrap();
        for ticket in tickets {
            assert!(
                withdrawn
                    .0
                    .iter()
                    .any(|o| matches!(o,Output::Local(Change::Revoked(t)) if *t==ticket))
            );
            assert!(
                withdrawn
                    .0
                    .iter()
                    .any(|o| matches!(o,Output::Publisher(id,0) if *id==ticket.publication))
            );
        }
    }

    #[test]
    fn scoped_interests_never_cross_multiply_distinct_grant_predicates() {
        use crate::{
            cluster::fabric::{
                edge::Target,
                routing::{Input, Routing},
            },
            entity::{PublicationId, PublicationKey, TrackKind, TrackPattern},
        };
        use pulsebeam_core::fabric::Profile;
        use std::num::NonZeroU64;
        let grants: GrantSet = serde_json::from_value(serde_json::json!([
            {"rooms":["stage"],"allow":["subscribe"],"participant":"Alice","label":"Main"},
            {"rooms":["stage"],"allow":["subscribe"],"participant":"Alice","label":"Main"},
            {"rooms":["stage"],"allow":["subscribe"],"participant":"Bob","label":"Desk"},
            {"rooms":["stage"],"allow":["subscribe"],"participant":"*"},
            {"rooms":["stage"],"allow":["discover"],"participant":"Carol"},
            {"rooms":["elsewhere"],"allow":["subscribe"]}
        ]))
        .unwrap();
        let room = ProjectRoomKey {
            project: ProjectId::new(),
            room: RoomId::new("stage").unwrap(),
        };
        let pattern = TrackPattern {
            kind: Some(TrackKind::Video),
            ..Default::default()
        };
        let target = Target {
            connection: crate::entity::ConnectionId::new(),
            receiver: Some(NonZeroU64::MIN.get()),
        };
        let subscription = || {
            pattern
                .subscribe(TrackScope::Room(room), None, &grants, target, 1, |_, _| {
                    true
                })
                .unwrap()
        };
        let mut router = Routing::isolated(vec![room.fabric_namespace()], 3, 6);
        let _ = router
            .submit(Input::Acquire(NonZeroU64::MIN, subscription()))
            .unwrap();
        let discovery = pattern
            .observe(TrackScope::Room(room), None, &grants, |_, _| true)
            .unwrap();
        let _ = router
            .submit(Input::Acquire(NonZeroU64::MAX, discovery))
            .unwrap();
        for (participant, label, kind, profile, visible, requested) in [
            ("Alice", "Main", TrackKind::Video, Profile::Av1, true, true),
            (
                "Alice",
                "Desk",
                TrackKind::Video,
                Profile::Av1,
                false,
                false,
            ),
            ("Bob", "Main", TrackKind::Video, Profile::Av1, false, false),
            ("Bob", "Desk", TrackKind::Video, Profile::Av1, true, true),
            ("Carol", "Main", TrackKind::Video, Profile::Av1, true, false),
            (
                "Alice",
                "Main",
                TrackKind::Audio,
                Profile::Opus,
                false,
                false,
            ),
        ] {
            let id = PublicationId::mint();
            let source = SourceName {
                room,
                participant: ParticipantId::new(participant).unwrap(),
                kind,
                track_id: TrackId::new(label).unwrap(),
            };
            let _ = router
                .submit(
                    source
                        .publish(PublicationKey::new(kind, id), profile)
                        .unwrap(),
                )
                .unwrap();
            assert_eq!(
                router
                    .declarations()
                    .supply(id)
                    .is_some_and(|s| s.local_match),
                visible
            );
            assert_eq!(router.demands().upstream(id).is_some(), requested);
        }
        let denied = TrackPattern {
            participant: Some(ParticipantId::new("Carol").unwrap()),
            ..pattern
        };
        assert!(matches!(
            denied.subscribe(TrackScope::Room(room), None, &grants, target, 1, |_, _| {
                true
            }),
            Err(TrackRefusal::Denied)
        ));
    }

    #[test]
    fn project_selector_expands_only_authorized_rooms_and_refuses_partial_scope() {
        use crate::{
            cluster::fabric::{
                edge::Target,
                routing::{Input, Routing},
            },
            entity::{PublicationId, PublicationKey, TrackKind, TrackPattern},
        };
        use pulsebeam_core::fabric::Profile;
        use std::num::NonZeroU64;

        let project = ProjectId::new();
        let room = |name| ProjectRoomKey {
            project,
            room: RoomId::new(name).unwrap(),
        };
        let stage = room("stage");
        let side = room("side");
        let denied = room("other");
        let foreign = ProjectRoomKey {
            project: ProjectId::new(),
            ..stage
        };
        let mut names = [stage, side, denied, foreign]
            .map(ProjectRoomKey::fabric_namespace)
            .to_vec();
        names.push(format!("{project}/stage/alias"));
        let grants: GrantSet = serde_json::from_value(serde_json::json!([
            {"rooms":["stage"],"allow":["subscribe"],"participant":"Alice"},
            {"rooms":["side"],"allow":["subscribe"],"participant":"Bob"},
            {"rooms":["other"],"allow":["discover"]}
        ]))
        .unwrap();
        let handle = NonZeroU64::MIN;
        let target = Target {
            connection: crate::entity::ConnectionId::new(),
            receiver: Some(handle.get()),
        };
        let pattern = TrackPattern::default();
        let subscription = |router: &Routing| {
            pattern.subscribe(
                TrackScope::Project(project, router.interest_scope()),
                None,
                &grants,
                target,
                1,
                move |source, _| {
                    assert!(source.room == stage || source.room == side);
                    true
                },
            )
        };
        assert!(matches!(
            subscription(&Routing::isolated(names.clone(), 1, 6)),
            Err(TrackRefusal::Capacity)
        ));
        assert!(matches!(
            pattern.observe(
                TrackScope::Project(
                    project,
                    Routing::isolated(names.clone(), 2, 6).interest_scope()
                ),
                Some(PublicationKey::new(TrackKind::Audio, PublicationId::mint())),
                &grants,
                |_, _| true
            ),
            Err(TrackRefusal::InvalidSelector)
        ));
        let mut router = Routing::isolated(names, 2, 6);
        let grant = subscription(&router).unwrap();
        let _ = router.submit(Input::Acquire(handle, grant)).unwrap();
        let mut active = vec![];
        for (room, name, expected) in [
            (stage, "Alice", true),
            (side, "Bob", true),
            (stage, "Bob", false),
            (side, "Alice", false),
            (denied, "Alice", false),
            (foreign, "Alice", false),
        ] {
            let source = SourceName {
                room,
                participant: ParticipantId::new(name).unwrap(),
                kind: TrackKind::Audio,
                track_id: TrackId::new("mic").unwrap(),
            };
            let id = PublicationId::mint();
            let _ = router
                .submit(
                    source
                        .publish(PublicationKey::new(source.kind, id), Profile::Opus)
                        .unwrap(),
                )
                .unwrap();
            assert_eq!(
                router
                    .declarations()
                    .supply(id)
                    .is_some_and(|s| s.local_match),
                expected
            );
            assert_eq!(router.demands().upstream(id).is_some(), expected);
            if expected {
                active.push(id);
            }
        }
        let _ = router.submit(Input::Release(handle)).unwrap();
        for id in active {
            assert!(router.demands().upstream(id).is_none());
        }
    }

    #[test]
    fn explicit_room_grants_do_not_grant_presence_or_publication() {
        let room = RoomId::new("stage").unwrap();
        let grants: GrantSet = serde_json::from_value(serde_json::json!([
            {"rooms": ["*"], "allow": ["join", "publish", "discover", "subscribe"]}
        ]))
        .unwrap();
        let listener = ResourcePermissions::Grants {
            joined_room: None,
            grants: grants.clone(),
        };
        assert!(!listener.allows_join(&room));
        assert!(!listener.allows(Action::Publish, None, Some(TrackKind::Data), Some("chat")));
        assert!(!listener.allows_at_room(
            Action::Publish,
            room.as_str(),
            None,
            Some(TrackKind::Data),
            Some("chat")
        ));
        assert!(listener.allows_at_room(
            Action::Discover,
            room.as_str(),
            Some("alice"),
            None,
            None
        ));
        assert!(listener.allows_at_room(
            Action::Subscribe,
            room.as_str(),
            Some("alice"),
            Some(TrackKind::Data),
            Some("chat")
        ));
        let publisher = ResourcePermissions::Grants {
            joined_room: Some(room),
            grants,
        };
        assert!(publisher.allows_join(&room));
        assert!(publisher.allows(Action::Publish, None, Some(TrackKind::Data), Some("chat")));
        assert!(!publisher.allows_at_room(
            Action::Publish,
            "other",
            None,
            Some(TrackKind::Data),
            Some("chat")
        ));
    }
}
