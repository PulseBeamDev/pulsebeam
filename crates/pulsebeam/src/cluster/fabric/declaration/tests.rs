use super::*;
use crate::cluster::fabric::{
    Interest, Links,
    topology::{Attachment, Roster},
};
use pulsebeam_core::fabric::selector::Selector;
use std::num::NonZeroU64;

const P: PublicationId =
    PublicationId::from_bytes(0x019a01bd1e2770008000000000000001_u128.to_be_bytes());
const Q: PublicationId =
    PublicationId::from_bytes(0x019a01bd1e2770008000000000000003_u128.to_be_bytes());
const KEY: &str = "robot/42/camera";

fn pair(local: u64, remote: u64) -> Attachment {
    Attachment {
        local,
        remote,
        boundary: NonZeroU64::MIN,
    }
}
fn interest(owner: u64) -> Interest {
    Interest {
        owner,
        namespace_id: "a".into(),
        expression: "robot/**".into(),
        publication_id: vec![],
        present: true,
    }
}
fn imported(ingress: u64, seq: u64) -> Declare {
    Declare {
        origin: 10,
        ingress,
        namespace_id: "a".into(),
        key: KEY.into(),
        primary_pt: 96,
        publication_id: P.as_bytes().to_vec(),
        declaration_id: seq,
        present: true,
    }
}
fn links(owner: u64, neighbors: &[u64], attachment: &[u64]) -> Links {
    Links {
        owner,
        incarnation: 1,
        serial: 1,
        neighbor: neighbors.into(),
        attachment: attachment.into(),
        cost: vec![],
    }
}

#[test]
fn optional_video_profiles_are_not_supplies_but_still_follow_session_order() {
    let roster = Roster::new(&[10, 11], &[(10, 11)], &[]).unwrap();
    let mut region = Region::new(roster, 11, NonZeroU64::MIN).unwrap();
    let (key, _) = region.activate(10, 1).unwrap();
    let _ = region.receive(key, links(10, &[11], &[])).unwrap();
    let port = Port::Peer(key);
    let mut interests = Interests::new(NonZeroUsize::MIN);
    let _ = interests
        .acquire(
            &mut region,
            NonZeroU64::MIN,
            Selector::new("a".into(), "**".into(), None).unwrap(),
        )
        .unwrap();
    let mut declarations = Declarations::new(NonZeroUsize::MIN);
    for (seq, profile) in [(1, Profile::Vp8), (2, Profile::Vp9)] {
        assert_eq!(
            declarations.publish(&mut region, &interests, P, "a".into(), KEY.into(), profile),
            Err(Error::Invalid)
        );
        let mut record = Declare {
            primary_pt: profile as u32,
            ..imported(0, seq)
        };
        let _ = declarations
            .receive(&mut region, &interests, port, record.clone())
            .unwrap();
        assert!(declarations.supply(P).is_none());
        record.present = false;
        let _ = declarations
            .receive(&mut region, &interests, port, record)
            .unwrap();
    }
    let _ = declarations
        .receive(&mut region, &interests, port, imported(0, 3))
        .unwrap();
    assert_eq!(declarations.available().next(), Some(&imported(0, 3)));
}

#[test]
fn rfc_equal_cost_crossings_follow_the_publication_not_the_key_or_arrival_order() {
    assert_eq!(score(P, 51), 0x72e7a507ad07e1a8);
    assert_eq!(score(P, 52), 0x5c73167f508b995b);
    assert_eq!(score(Q, 51), 0x2e77b5d438e8a987);
    assert_eq!(score(Q, 52), 0x4ea0a8c6c61e079a);
    let roster = Roster::new(
        &[10, 51, 52],
        &[(10, 51), (10, 52)],
        &[pair(51, 41), pair(52, 42)],
    )
    .unwrap();
    let mut region = Region::new(roster, 10, NonZeroU64::MIN).unwrap();
    let mut interests = Interests::new(NonZeroUsize::new(10).unwrap());
    let mut declarations = Declarations::new(NonZeroUsize::new(10).unwrap());
    for id in [P, Q] {
        assert!(
            declarations
                .publish(
                    &mut region,
                    &interests,
                    id,
                    "a".into(),
                    KEY.into(),
                    Profile::Opus
                )
                .unwrap()
                .0
                .is_empty()
        );
    }
    for (peer, owner) in [(52, 42), (51, 41)] {
        let (key, _) = region.activate(peer, 100).unwrap();
        assert!(
            region
                .receive(key, links(peer, &[10], &[owner]))
                .unwrap()
                .changed
        );
        let _ = interests
            .receive(&mut region, Port::Peer(key), interest(owner))
            .unwrap();
    }
    let a = Port::Peer(region.session(51).unwrap());
    let b = Port::Peer(region.session(52).unwrap());
    let first = declarations.reconcile(&mut region, &interests).unwrap();
    assert_eq!(first.0.len(), 2);
    let first_p = declarations.exported(a, P).unwrap().clone();
    let first_q = declarations.exported(b, Q).unwrap().clone();
    assert_eq!((first_p.declaration_id, first_q.declaration_id), (1, 1));
    assert!(declarations.exported(b, P).is_none());
    assert!(declarations.exported(a, Q).is_none());
    assert_eq!(declarations.available().count(), 0);
    assert!(region.costs(&[(51, 101)]).unwrap().changed);
    let _ = interests.reconcile(&mut region);
    let changes = declarations.reconcile(&mut region, &interests).unwrap();
    assert_eq!(
        changes.0,
        [
            (
                a,
                Declare {
                    present: false,
                    ..first_p.clone()
                }
            ),
            (
                b,
                Declare {
                    declaration_id: 2,
                    ..first_p
                }
            )
        ]
    );
    assert_eq!(declarations.exported(b, Q), Some(&first_q));
    assert!(
        declarations
            .reconcile(&mut region, &interests)
            .unwrap()
            .0
            .is_empty()
    );
    let publisher = declarations.publisher(P).unwrap();
    assert_eq!(
        declarations
            .unpublish(&mut region, &interests, &publisher)
            .unwrap()
            .unwrap()
            .0
            .len(),
        1
    );
    assert_eq!(declarations.greatest_issued(b), 2);
    assert_eq!(declarations.exported(b, Q), Some(&first_q));
}

#[test]
fn selected_gateway_overwrites_ingress_and_never_returns_to_the_supplying_region() {
    let east = Attachment {
        local: 51,
        remote: 61,
        boundary: NonZeroU64::new(2).unwrap(),
    };
    let roster = Roster::new(&[51, 52], &[(51, 52)], &[pair(51, 41), pair(52, 42), east]).unwrap();
    let mut region = Region::new(roster, 51, NonZeroU64::MIN).unwrap();
    let (peer, _) = region.activate(52, 1).unwrap();
    assert!(region.attachments(vec![41, 61]).unwrap().changed);
    assert!(
        region
            .receive(peer, links(52, &[51], &[42]))
            .unwrap()
            .changed
    );
    let mut interests = Interests::new(NonZeroUsize::new(10).unwrap());
    let mut declarations = Declarations::new(NonZeroUsize::new(10).unwrap());
    let _ = interests
        .receive(&mut region, Port::Peer(peer), interest(42))
        .unwrap();
    let _ = interests
        .receive(&mut region, Port::Handoff(61), interest(61))
        .unwrap();
    let changes = declarations
        .receive(&mut region, &interests, Port::Handoff(41), imported(41, 1))
        .unwrap();
    assert_eq!(changes.0, [(Port::Handoff(61), imported(51, 1))]);
    assert!(region.attachments(vec![61]).unwrap().changed);
    let _ = interests.reconcile(&mut region);
    assert_eq!(
        declarations.reconcile(&mut region, &interests).unwrap().0,
        [(
            Port::Handoff(61),
            Declare {
                present: false,
                ..imported(51, 1)
            }
        )]
    );
    assert!(declarations.supply(P).is_none());
}

#[test]
fn observation_crosses_two_boundaries_and_release_drains_both_directions() {
    for (publisher, viewer) in [(10, 30), (30, 10)] {
        let endpoint = |id| {
            let mut region = Region::new(
                Roster::new(&[id], &[], &[pair(id, 20)]).unwrap(),
                id,
                NonZeroU64::MIN,
            )
            .unwrap();
            assert!(region.attachments(vec![20]).unwrap().changed);
            region
        };
        let mut home = endpoint(publisher);
        let mut leaf = endpoint(viewer);
        let pairs = [
            pair(20, 10),
            Attachment {
                boundary: NonZeroU64::new(2).unwrap(),
                ..pair(20, 30)
            },
        ];
        let mut middle = Region::new(
            Roster::new(&[20], &[], &pairs).unwrap(),
            20,
            NonZeroU64::MIN,
        )
        .unwrap();
        assert!(middle.attachments(vec![10, 30]).unwrap().changed);
        let [mut hi, mut mi, mut li] = std::array::from_fn(|_| Interests::new(NonZeroUsize::MIN));
        let [mut hd, mut md, mut ld] =
            std::array::from_fn(|_| Declarations::new(NonZeroUsize::MIN));
        let via = Port::Handoff(20);
        let from_home = Port::Handoff(publisher);
        let from_leaf = Port::Handoff(viewer);
        let handle = NonZeroU64::MIN;
        let selector = Selector::new("a".into(), "robot/**".into(), None).unwrap();
        assert!(
            hd.publish(&mut home, &hi, P, "a".into(), KEY.into(), Profile::Opus)
                .unwrap()
                .0
                .is_empty()
        );
        for present in [true, false] {
            let observation = if present {
                li.acquire(&mut leaf, handle, selector.clone()).unwrap()
            } else {
                li.release(&mut leaf, handle)
            };
            assert_eq!(
                observation.0,
                [(
                    via,
                    Interest {
                        present,
                        ..interest(viewer)
                    }
                )]
            );
            let projected = mi
                .receive(&mut middle, from_leaf, observation.0[0].1.clone())
                .unwrap();
            assert_eq!(
                projected.0,
                [(
                    from_home,
                    Interest {
                        present,
                        ..interest(20)
                    }
                )]
            );
            assert!(
                hi.receive(&mut home, via, projected.0[0].1.clone())
                    .unwrap()
                    .0
                    .is_empty()
            );

            let first = hd.reconcile(&mut home, &hi).unwrap();
            assert_eq!(first.0.len(), 1);
            let (port, record) = first.0.into_iter().next().unwrap();
            assert_eq!(
                (port, record.origin, record.ingress, record.present),
                (via, publisher, publisher, present)
            );
            let second = md
                .receive(&mut middle, &mi, from_home, record.clone())
                .unwrap();
            assert_eq!(
                second.0,
                [(
                    from_leaf,
                    Declare {
                        ingress: 20,
                        ..record
                    }
                )]
            );
            assert!(
                ld.receive(&mut leaf, &li, via, second.0[0].1.clone())
                    .unwrap()
                    .0
                    .is_empty()
            );
            assert_eq!(ld.available().count(), usize::from(present));
            assert_eq!(md.available().count(), 0);
            for table in [&hd, &md, &ld] {
                assert_eq!(table.supply(P).is_some(), present);
            }
        }
    }
}

#[test]
fn crossed_withdrawals_cannot_revive_an_inactive_supply_or_reuse_its_id() {
    for withdraw_selected_first in [false, true] {
        let roster = Roster::new(
            &[41, 42, 63, 64],
            &[(41, 63), (42, 63), (63, 64)],
            &[pair(41, 51), pair(42, 52)],
        )
        .unwrap();
        let mut region = Region::new(roster, 63, NonZeroU64::MIN).unwrap();
        let mut interests = Interests::new(NonZeroUsize::new(10).unwrap());
        let mut declarations = Declarations::new(NonZeroUsize::new(10).unwrap());
        for (peer, attachment) in [(41, vec![51]), (42, vec![52]), (64, vec![])] {
            let (key, _) = region.activate(peer, 1).unwrap();
            assert!(
                region
                    .receive(key, links(peer, &[63], &attachment))
                    .unwrap()
                    .changed
            );
        }
        let a = Port::Peer(region.session(41).unwrap());
        let b = Port::Peer(region.session(42).unwrap());
        let child = Port::Peer(region.session(64).unwrap());
        let _ = interests.receive(&mut region, child, interest(64)).unwrap();
        let _ = interests
            .acquire(
                &mut region,
                NonZeroU64::MIN,
                Selector::new("a".into(), "**".into(), None).unwrap(),
            )
            .unwrap();
        let first = declarations
            .receive(&mut region, &interests, b, imported(52, 1))
            .unwrap();
        assert_eq!(first.0, [(child, imported(52, 1))]);
        assert_eq!(
            declarations.receive(
                &mut region,
                &interests,
                a,
                Declare {
                    key: "other".into(),
                    ..imported(51, 1)
                }
            ),
            Err(Error::Conflict)
        );
        let replacement = declarations
            .receive(&mut region, &interests, a, imported(51, 1))
            .unwrap();
        assert_eq!(
            replacement.0,
            [
                (
                    child,
                    Declare {
                        present: false,
                        ..imported(52, 1)
                    }
                ),
                (child, imported(51, 2))
            ]
        );
        assert_eq!(declarations.available().count(), 1);
        assert_eq!(declarations.supply(P).unwrap().source, Source::Remote(a));
        let mut order = [(b, 52), (a, 51)];
        if withdraw_selected_first {
            order.reverse();
        }
        for (port, ingress) in order {
            let _ = declarations
                .receive(
                    &mut region,
                    &interests,
                    port,
                    Declare {
                        present: false,
                        ..imported(ingress, 1)
                    },
                )
                .unwrap();
        }
        assert!(declarations.supply(P).is_none());
        assert!(declarations.exported(child, P).is_none());
        assert_eq!(
            declarations.receive(&mut region, &interests, a, imported(51, 1)),
            Err(Error::Invalid)
        );
        let _ = interests
            .receive(
                &mut region,
                child,
                Interest {
                    present: false,
                    ..interest(64)
                },
            )
            .unwrap();
        assert!(
            declarations
                .receive(&mut region, &interests, a, imported(51, 2))
                .unwrap()
                .0
                .is_empty()
        );
        assert_eq!(declarations.available().count(), 1);
        assert!(declarations.exported(child, P).is_none());
    }
}
