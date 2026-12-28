use super::*;
use interest::{Pattern, TrackRefusal, namespace};
use pulsebeam_core::{
    auth::grants::Grant,
    fabric::Profile,
    identity::{PublicationId, PublicationKey},
};

fn address() -> Address {
    Address {
        room: RoomId::new("Studio").unwrap(),
        participant: ParticipantId::new("alice").unwrap(),
        kind: Kind::Audio,
        track: TrackId::new("Mic").unwrap(),
    }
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
