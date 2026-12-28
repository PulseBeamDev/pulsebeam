use super::*;
use owner::{Owner, Refusal};
use pulsebeam_core::{
    auth::{AuthorizationExpiry, VerifiedAuthorization},
    identity::ConnectionId,
};

pub(super) fn credential(
    project: ProjectId,
    actions: Vec<Action>,
    end: u64,
) -> VerifiedAuthorization {
    VerifiedAuthorization {
        project_id: project,
        participant_id: address().participant,
        room_id: None,
        expiry: AuthorizationExpiry::from_unix_seconds(end),
        token_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
        grants: GrantSet::new(vec![
            Grant::new(vec!["Studio".into()], actions, None, None, None).unwrap(),
        ])
        .unwrap(),
    }
}

fn wildcard() -> SubscriptionSelector {
    SubscriptionSelector {
        project: Component::Any,
        room: Component::Any,
        participant: Component::Any,
        kind: Component::Any,
        track: Component::Any,
    }
}

#[test]
fn concurrent_same_address_owners_do_not_displace_or_revoke_each_other() {
    let project = ProjectId::new();
    let auth = credential(project, vec![Action::Publish], 100);
    let mut a = Owner::bind(ConnectionId::new(), auth.clone(), 1).unwrap();
    let b = Owner::bind(ConnectionId::new(), auth, 1).unwrap();
    let left = a.publish(address(), Profile::Opus, 2).unwrap();
    let right = b.publish(address(), Profile::Opus, 2).unwrap();
    assert_eq!(left.namespace(), right.namespace());
    assert_eq!(left.key(), right.key());
    assert_ne!(left.binding().publication(), right.binding().publication());
    let queued = left.binding().guard();
    let previous = left.binding().publication();
    drop(left);
    let replacement = a.publish(address(), Profile::Opus, 3).unwrap();
    assert_ne!(previous, replacement.binding().publication());
    assert!(!queued.current(3));
    a.close();
    a.close();
    assert!(!replacement.binding().guard().current(4));
    assert!(right.binding().guard().current(4));
    assert!(a.publish(address(), Profile::Opus, 5).is_err());
}

#[test]
fn negotiated_slot_fences_failed_preparation_reuse_and_delayed_activation() {
    let project = ProjectId::new();
    let connection = ConnectionId::new();
    let grant = credential(project, vec![Action::Publish], 30);
    let mut owner = Owner::bind(connection, grant.clone(), 1).unwrap();
    let slot = owner.publisher(address(), 1).unwrap();
    assert!(slot.activate(ConnectionId::new(), address(), 1).is_err());
    assert!(
        slot.activate(
            connection,
            Address {
                track: TrackId::new("mic").unwrap(),
                ..address()
            },
            1
        )
        .is_err()
    );
    let first = slot.activate(connection, address(), 1).unwrap();
    let id = first.publication();
    let (parent, work) = first.guards();
    drop(first);
    assert!(parent.current(2) && !work.current(2));
    let second = slot.activate(connection, address(), 2).unwrap();
    assert_ne!(second.publication(), id);
    assert!(second.current(2));
    owner.close();
    assert!(!second.current(3));
    assert!(slot.activate(connection, address(), 3).is_err());
    let reused = Owner::bind(connection, grant, 3).unwrap();
    assert!(reused.publisher(address(), 3).is_ok());
    assert!(!parent.current(3));
}

#[test]
fn renewal_fences_pending_work_and_removed_rights_only() {
    let connection = ConnectionId::new();
    let project = ProjectId::new();
    let mut owner = Owner::bind(
        connection,
        credential(project, vec![Action::Subscribe, Action::Publish], 10),
        1,
    )
    .unwrap();
    let mut pending = owner.subscribe(wildcard(), 2).unwrap();
    let delayed = pending.pending(&owner, 2).unwrap();
    let publication = owner.publish(address(), Profile::Opus, 2).unwrap();
    let id = publication.binding().publication();
    assert!(
        pending
            .resolve(&owner, ProjectId::new(), address(), id, 2)
            .is_err()
    );
    let remove = pending.resolve(&owner, project, address(), id, 2).unwrap();
    let keep = publication.binding().guard();
    let next = credential(project, vec![Action::Publish], 20);
    assert_eq!(
        owner.renew(ConnectionId::new(), 1, next.clone(), 3),
        Err(Refusal::Denied)
    );
    assert_eq!(
        owner.renew(connection, 2, next.clone(), 3),
        Err(Refusal::Stale)
    );
    assert!(remove.current(3));
    assert_eq!(owner.renew(connection, 1, next, 4), Ok(2));
    assert!(!remove.current(4));
    let room = namespace(project, address().room);
    assert!(matches!(
        delayed.expand([room.as_str()].into_iter(), 1, 4),
        Err(TrackRefusal::Denied)
    ));
    assert!(matches!(
        pending.resolve(&owner, project, address(), id, 4),
        Err(Refusal::Stale)
    ));
    assert!(keep.current(19));
    assert!(!keep.current(20));
    assert_eq!(
        owner.renew(
            connection,
            2,
            credential(project, vec![Action::Subscribe], 40),
            20
        ),
        Err(Refusal::Expired)
    );
    pending.release();
    pending.release();
    assert!(!remove.current(4));
}

use interest::{Pattern, TrackRefusal, namespace};
use pulsebeam_core::{
    auth::grants::Grant,
    fabric::Profile,
    identity::{PublicationId, PublicationKey},
};

#[test]
fn revocation_requires_exact_owner_and_revision_and_fences_before_return() {
    let project = ProjectId::new();
    let connection = ConnectionId::new();
    let mut auth = credential(project, vec![Action::Publish], 100);
    auth.room_id = Some(RoomId::new("Elsewhere").unwrap());
    let mut owner = Owner::bind(connection, auth.clone(), 1).unwrap();
    let publication = owner.prepare_publication(address(), 1).unwrap();
    let pending = owner.admission(1).unwrap();
    auth.grants = GrantSet::default();
    assert_eq!(
        owner.renew(connection, 2, auth.clone(), 2),
        Err(Refusal::Stale)
    );
    assert_eq!(
        owner.renew(ConnectionId::new(), 1, auth.clone(), 2),
        Err(Refusal::Denied)
    );
    assert!(pending.current(2) && publication.guard().current(2));
    assert_eq!(owner.renew(connection, 1, auth, 2), Err(Refusal::Revoked));
    assert!(!pending.current(2) && !publication.guard().current(2));
    assert!(matches!(owner.admission(2), Err(Refusal::Closed)));
}

#[test]
fn independent_watch_and_overlapping_pending_subscriptions_release_locally() {
    let project = ProjectId::new();
    let connection = ConnectionId::new();
    let auth = credential(project, vec![Action::Discover, Action::Subscribe], 100);
    let owner = Owner::bind(connection, auth.clone(), 1).unwrap();
    let watch = owner
        .observe(address().room, Pattern::default(), 1)
        .unwrap();
    let callback = watch.guard();
    let mut first = owner.subscribe(wildcard(), 1).unwrap();
    let mut exact = owner
        .subscribe(
            SubscriptionSelector {
                track: Component::Literal(address().track),
                ..wildcard()
            },
            1,
        )
        .unwrap();
    let publication = PublicationKey::Audio(PublicationId::mint());
    let reused = Owner::bind(connection, auth, 1).unwrap();
    assert!(matches!(
        first.resolve(&reused, project, address(), publication, 2),
        Err(Refusal::Denied)
    ));
    let a = first
        .resolve(&owner, project, address(), publication, 2)
        .unwrap();
    let b = exact
        .resolve(&owner, project, address(), publication, 2)
        .unwrap();
    let other = reused
        .delivery(project, address(), publication, None, 2)
        .unwrap();
    let independent = owner
        .delivery(project, address(), publication, Some(7), 2)
        .unwrap();
    assert!(!independent.owns(&a));
    assert!(!other.owns(&a));
    let held = owner
        .delivery(project, address(), publication, None, 2)
        .unwrap();
    assert!(held.owns(&a) && held.owns(&b));
    drop(held);
    first.release();
    first.release();
    assert!(a.current(2) && b.current(2));
    let next = PublicationKey::Audio(PublicationId::mint());
    let replacement = exact.resolve(&owner, project, address(), next, 2).unwrap();
    exact.detach(publication);
    assert!(!a.current(2) && !b.current(2));
    assert!(independent.guard().current(2) && other.guard().current(2) && replacement.current(2));
    drop(exact);
    assert!(!replacement.current(2));
    assert!(callback.current(2));
    watch.release();
    assert!(!callback.current(2));
    assert!(owner.admission(2).is_ok());
}

fn address() -> Address {
    Address {
        room: RoomId::new("Studio").unwrap(),
        participant: ParticipantId::new("alice").unwrap(),
        kind: Kind::Audio,
        track: TrackId::new("Mic").unwrap(),
    }
}

#[test]
fn discovery_distinguishes_incomplete_from_empty_and_rechecks_delayed_reads() {
    use pulsebeam_core::fabric::discovery::{Publication, Snapshot};
    let project = ProjectId::new();
    let connection = ConnectionId::new();
    let auth = credential(project, vec![Action::Discover], 10);
    let mut owner = Owner::bind(connection, auth.clone(), 1).unwrap();
    let name = address();
    let discovery = owner.discover(project, name.room, 1).unwrap();
    assert!(discovery.allows(name, 1));
    assert!(!discovery.allows(
        Address {
            room: RoomId::new("studio").unwrap(),
            ..name
        },
        1
    ));
    assert!(owner.discover(ProjectId::new(), name.room, 1).is_err());
    let watch = owner.observe(name.room, Pattern::default(), 1).unwrap();
    let (selectors, visible) = watch.observation().into_parts();
    let guard = watch.guard();
    let left = Publication {
        id: PublicationId::mint(),
        origin: 1,
        namespace: namespace(project, name.room),
        key: "alice/audio/Mic".into(),
        profile: Profile::Opus,
    };
    let right = Publication {
        id: PublicationId::mint(),
        ..left.clone()
    };
    let other = Publication {
        namespace: namespace(ProjectId::new(), name.room),
        id: PublicationId::mint(),
        ..left.clone()
    };
    let malformed = Publication {
        profile: Profile::Av1,
        id: PublicationId::mint(),
        ..left.clone()
    };
    let allowed = |p: &&Publication| {
        selectors
            .iter()
            .any(|s| s.matches(&p.namespace, &p.key, p.id.as_bytes()))
            && visible(p, 1)
    };
    let incomplete = Snapshot::project(None, [&left].into_iter().filter(allowed));
    assert!(matches!(
        guard.read(&incomplete, 1),
        Ok(Snapshot::Incomplete)
    ));
    let empty = Snapshot::project(Some(1), std::iter::empty());
    assert!(matches!(guard.read(&empty,1),Ok(Snapshot::Ready(view)) if view.is_empty()));
    let available = Snapshot::project(
        Some(2),
        [&left, &right, &other, &malformed]
            .into_iter()
            .filter(allowed),
    );
    assert!(
        matches!(&available,Snapshot::Ready(view) if view.get(other.id).is_none() && view.get(malformed.id).is_none())
    );
    assert!(
        matches!(guard.read(&available,1),Ok(Snapshot::Ready(view)) if view.get(left.id)==Some(&left) && view.get(right.id)==Some(&right))
    );
    let remaining = Snapshot::project(Some(3), [&right, &other].into_iter().filter(allowed));
    assert!(
        matches!(guard.read(&remaining,2),Ok(Snapshot::Ready(view)) if view.get(left.id).is_none() && view.get(right.id)==Some(&right))
    );
    assert!(guard.read(&remaining, 10).is_err());
    owner.renew(connection, 1, auth, 3).unwrap();
    assert!(guard.read(&available, 3).is_err());
    assert!(!visible(&left, 3));
}

#[test]
fn key_preserves_case_and_does_not_identify_a_publication_lifetime() {
    let name = address();
    let first = PublicationKey::Audio(PublicationId::mint());
    let later = PublicationKey::Audio(PublicationId::mint());
    let key = name.publication_key(first, Profile::Opus).unwrap();
    assert_eq!(key, "alice/audio/Mic");
    assert_eq!(Address::parse(name.room, Profile::Opus, &key), Some(name));
    assert_eq!(
        name.publication_key(later, Profile::Opus).as_ref(),
        Some(&key)
    );
    assert!(name.publication_key(first, Profile::Av1).is_none());
    for invalid in ["alice/audio/*", "alice/audio/Mic/extra", "alice/video/Mic"] {
        assert!(Address::parse(name.room, Profile::Opus, invalid).is_none());
    }
    let project = ProjectId::new();
    let exact = Pattern {
        participant: Some(name.participant),
        kind: Some(name.kind),
        track: Some(name.track),
    }
    .selector(project, name.room, Some(first))
    .unwrap();
    let ns = namespace(project, name.room);
    assert!(exact.matches(&ns, &key, first.as_bytes()));
    assert!(!exact.matches(&ns, &key, later.as_bytes()));
}

#[test]
fn wildcard_expansion_preserves_whole_grants_or_fails_without_partial_scope() {
    let project = ProjectId::new();
    let name = address();
    let grant = |participant: &str, track: &str| {
        Grant::new(
            vec!["Studio".into()],
            vec![Action::Subscribe],
            Some(participant.into()),
            Some(TrackKind::Audio),
            Some(track.into()),
        )
        .unwrap()
    };
    let grants = GrantSet::new(vec![grant("alice", "Mic"), grant("bob", "Other")]).unwrap();
    let ns = namespace(project, name.room);
    let foreign = namespace(ProjectId::new(), name.room);
    let expand = |limit| {
        Pattern::default().project(
            project,
            [foreign.as_str(), ns.as_str()].into_iter(),
            limit,
            &grants,
            Action::Subscribe,
        )
    };
    assert!(matches!(expand(1), Err(TrackRefusal::Capacity)));
    let interest = expand(2).unwrap();
    let id = PublicationId::mint();
    let matches = |namespace: &str, key: &str| {
        interest
            .selectors
            .iter()
            .any(|selector| selector.matches(namespace, key, id.as_bytes()))
    };
    assert!(matches(&ns, "alice/audio/Mic"));
    assert!(matches(&ns, "bob/audio/Other"));
    assert!(!matches(&ns, "alice/audio/Other"));
    assert!(!matches(&foreign, "alice/audio/Mic"));
    assert!(!name.permitted(&grants, Action::Discover));
}
