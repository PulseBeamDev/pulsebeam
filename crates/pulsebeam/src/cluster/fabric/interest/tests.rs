use super::*;
use crate::cluster::fabric::{
    Links, PublicationId,
    topology::{Attachment, Roster},
};

const P: PublicationId =
    PublicationId::from_bytes(0x019a01bd1e2770008000000000000001_u128.to_be_bytes());

fn publication(key: &str) -> Declare {
    Declare {
        declaration_id: 1,
        origin: 1,
        namespace_id: "a".into(),
        key: key.into(),
        primary_pt: 96,
        present: true,
        publication_id: P.as_bytes().to_vec(),
        ingress: 0,
    }
}
fn interested(owner: u64, present: bool) -> Interest {
    Interest {
        owner,
        present,
        namespace_id: "a".into(),
        expression: "robot/**/cam*".into(),
        publication_id: vec![],
    }
}
fn links(owner: u64, neighbor: Vec<u64>) -> Links {
    Links {
        owner,
        neighbor,
        incarnation: 1,
        serial: 1,
        ..Default::default()
    }
}

#[test]
fn whole_key_and_exact_publication_filters_are_independent() {
    for (pattern, key, expected) in [
        ("robot/**/cam*", "robot/cam", true),
        ("robot/**/cam*", "robot/42/front/camera", true),
        ("robot/*/cam*", "robot/42/front/camera", false),
        ("robot/**/cam*", "robot/camera/info", false),
        ("robot/**", "robot", true),
        ("**/**/cam*", "cam1", true),
        ("a*b*c", "a🐈b🐈b🐈c", true),
        ("a*b*c", "a🐈b/🐈c", false),
        ("robot/*", "Robot/cam", false),
        ("é", "e\u{301}", false),
        ("a%2Fb", "a/b", false),
    ] {
        let selector = Selector::new("a".into(), pattern.into(), None).unwrap();
        assert_eq!(
            publication(key).matches(&selector),
            expected,
            "{pattern} {key}"
        );
        assert!(
            !Declare {
                namespace_id: "A".into(),
                ..publication(key)
            }
            .matches(&selector)
        );
    }
    for invalid in ["", "/cam", "cam/", "a//b", "ab**c", "***", "a\0b"] {
        assert!(Selector::new("a".into(), invalid.into(), None).is_err());
    }
    assert!(Selector::new("a".into(), "robot/*".into(), Some(P)).is_err());
    assert!(Selector::new("a".repeat(129), "cam".into(), None).is_err());
    assert!(Selector::new("a".into(), "é".repeat(513), None).is_err());
    assert!(Selector::new("a".repeat(128), "é".repeat(512), None).is_ok());
    let exact = Selector::new("a".into(), "robot/cam".into(), Some(P)).unwrap();
    let p = publication("robot/cam");
    assert!(p.matches(&exact));
    assert!(
        !Declare {
            publication_id: vec![2; 16],
            ..p
        }
        .matches(&exact)
    );
}

#[test]
fn first_and_last_contributions_emit_once_and_replay_only_on_live_children() {
    let mut region = Region::new(
        Roster::new(&[1, 2], &[(1, 2)], &[]).unwrap(),
        1,
        NonZeroU64::MIN,
    )
    .unwrap();
    let (peer, _) = region.activate(2, 0).unwrap();
    let mut table = Interests::new(NonZeroUsize::new(2).unwrap());
    let selector = Selector::new("a".into(), "robot/**/cam*".into(), None).unwrap();
    let first = NonZeroU64::MIN;
    let second = NonZeroU64::new(2).unwrap();
    assert!(
        table
            .acquire(&mut region, first, selector.clone())
            .unwrap()
            .0
            .is_empty()
    );
    assert!(region.receive(peer, links(2, vec![1])).unwrap().changed);
    assert_eq!(
        table.reconcile(&mut region).0,
        [(Port::Peer(peer), interested(1, true))]
    );
    assert!(
        table
            .acquire(&mut region, second, selector.clone())
            .unwrap()
            .0
            .is_empty()
    );
    assert_eq!(
        table.acquire(&mut region, NonZeroU64::MAX, selector),
        Err(Error::Capacity)
    );
    assert!(table.release(&mut region, first).0.is_empty());
    assert!(region.disconnect(peer).unwrap().changed);
    assert!(table.reconcile(&mut region).0.is_empty());
    let (fresh, _) = region.activate(2, 0).unwrap();
    assert_eq!(
        table.reconcile(&mut region).0,
        [(Port::Peer(fresh), interested(1, true))]
    );
    assert_eq!(
        table.receive(&mut region, Port::Peer(peer), interested(2, true)),
        Err(Error::Retired)
    );
    assert_eq!(
        table.release(&mut region, second).0,
        [(Port::Peer(fresh), interested(1, false))]
    );
    assert!(table.matching_owners(&publication("robot/cam")).is_empty());
}

#[test]
fn parent_flip_reuses_inactive_input_but_never_resurrects_a_withdrawal() {
    let roster = Roster::new(&[1, 2, 3], &[(1, 2), (2, 3), (1, 3)], &[]).unwrap();
    let mut region = Region::new(roster, 3, NonZeroU64::MIN).unwrap();
    let (one, _) = region.activate(1, 1).unwrap();
    let (two, _) = region.activate(2, 1).unwrap();
    let mut table = Interests::new(NonZeroUsize::new(3).unwrap());
    let p = publication("robot/camera");
    for (key, neighbors) in [(one, vec![2, 3]), (two, vec![1, 3])] {
        assert!(
            region
                .receive(
                    key,
                    Links {
                        cost: vec![1, 1],
                        ..links(key.peer(), neighbors)
                    }
                )
                .unwrap()
                .changed
        );
    }
    assert!(
        table
            .receive(&mut region, Port::Peer(two), interested(1, true))
            .unwrap()
            .0
            .is_empty()
    );
    assert!(table.matching_owners(&p).is_empty());
    assert!(region.costs(&[(1, 10)]).unwrap().changed);
    assert!(table.reconcile(&mut region).0.is_empty());
    assert_eq!(table.matching_owners(&p), BTreeSet::from([1]));
    assert!(region.costs(&[(1, 1)]).unwrap().changed);
    assert!(table.reconcile(&mut region).0.is_empty());
    assert!(table.matching_owners(&p).is_empty());
    assert!(
        table
            .receive(&mut region, Port::Peer(two), interested(1, false))
            .unwrap()
            .0
            .is_empty()
    );
    assert!(region.costs(&[(1, 10)]).unwrap().changed);
    assert!(table.reconcile(&mut region).0.is_empty());
    assert!(table.matching_owners(&p).is_empty());
}

#[test]
fn gateway_excludes_foreign_contributions_through_every_pair_on_that_boundary() {
    let south = NonZeroU64::MIN;
    let north = NonZeroU64::new(2).unwrap();
    let pairs = [
        Attachment {
            local: 1,
            remote: 11,
            boundary: south,
        },
        Attachment {
            local: 2,
            remote: 12,
            boundary: south,
        },
        Attachment {
            local: 1,
            remote: 21,
            boundary: north,
        },
    ];
    let mut region = Region::new(
        Roster::new(&[1, 2], &[(1, 2)], &pairs).unwrap(),
        1,
        NonZeroU64::MIN,
    )
    .unwrap();
    let (two, _) = region.activate(2, 0).unwrap();
    assert!(region.attachments(vec![11, 21]).unwrap().changed);
    let mut table = Interests::new(NonZeroUsize::new(8).unwrap());
    assert!(
        table
            .receive(&mut region, Port::Peer(two), interested(12, true))
            .unwrap()
            .0
            .is_empty()
    );
    assert!(
        region
            .receive(
                two,
                Links {
                    attachment: vec![12],
                    ..links(2, vec![1])
                }
            )
            .unwrap()
            .changed
    );
    assert_eq!(
        table.reconcile(&mut region).0,
        [(Port::Handoff(21), interested(1, true))]
    );
    let local = Selector::new("a".into(), "robot/**/cam*".into(), None).unwrap();
    let handle = NonZeroU64::MIN;
    assert_eq!(
        table.acquire(&mut region, handle, local).unwrap().0,
        [
            (Port::Peer(two), interested(1, true)),
            (Port::Handoff(11), interested(1, true))
        ]
    );
    assert_eq!(
        table.matching_owners(&publication("robot/cam")),
        BTreeSet::from([1, 12])
    );
    assert_eq!(
        table.release(&mut region, handle).0,
        [
            (Port::Peer(two), interested(1, false)),
            (Port::Handoff(11), interested(1, false))
        ]
    );
    assert!(region.disconnect(two).unwrap().changed);
    assert_eq!(
        table.reconcile(&mut region).0,
        [(Port::Handoff(21), interested(1, false))]
    );
    assert!(table.matching_owners(&publication("robot/cam")).is_empty());
}
