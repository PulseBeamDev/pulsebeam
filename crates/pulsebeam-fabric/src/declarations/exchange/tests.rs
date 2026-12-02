use std::mem::size_of;

use pulsebeam_core::identity::{ProjectId, RoomId};

use super::*;
use crate::declarations::Kind;

#[test]
fn sparse_declaration_poll_is_bounded_and_drains_under_room_churn() {
    fn forward(frames: &mut Vec<Frame>, peer: &mut Exchange, now: Instant) -> usize {
        let count = frames.len();
        for frame in frames.drain(..) {
            peer.receive(frame, now);
        }
        count
    }

    let project = ProjectId::new();
    let declaration = |i| Declaration {
        project,
        room: RoomId::new(&format!("tiny-{i:08}")).unwrap(),
        kind: Kind::Queryable,
    };
    let idle = BTreeSet::new();
    for offered in [MAX_INTERESTS - 1, MAX_INTERESTS, MAX_INTERESTS + 1] {
        let (mut outgoing, mut incoming) = (Vec::new(), Vec::new());
        let mut requester = Exchange::new(Role::Edge, Role::Router);
        let mut responder = Exchange::new(Role::Router, Role::Edge);
        let desired: BTreeSet<_> = (0..offered).map(declaration).collect();
        let served = offered.min(MAX_INTERESTS);
        let mut now = Instant::now();
        let mut invalidations = 0;
        let mut peak_scope_items = 0;
        let mut peak_poll_checks = 0;
        let mut watch_revision = None;
        for epoch in 0..4 {
            // Change unrelated rooms every epoch, and alternate one watched
            // room between present and empty at the responder.
            let populated: BTreeSet<_> = (128 * (epoch + 1)..128 * (epoch + 2))
                .map(declaration)
                .chain((epoch % 2 == 0).then(|| declaration(0)))
                .collect();
            let queried = std::cell::RefCell::new(BTreeSet::new());
            let (mut sent, mut returned) = (0, 0);
            for _ in 0..3 {
                requester.step(
                    &desired,
                    |_| false,
                    now,
                    |frame| {
                        outgoing.push(frame);
                        true
                    },
                );
                sent += forward(&mut outgoing, &mut responder, now);
                let polls = std::cell::Cell::new(0);
                responder.step(
                    &idle,
                    |key| {
                        polls.set(polls.get() + 1);
                        queried.borrow_mut().insert(key);
                        populated.contains(&key)
                    },
                    now,
                    |frame| {
                        incoming.push(frame);
                        true
                    },
                );
                peak_poll_checks = peak_poll_checks.max(polls.get());
                assert!(polls.get() <= MAX_INTERESTS);
                returned += forward(&mut incoming, &mut requester, now);
            }
            assert_eq!(requester.requested.len(), served);
            assert_eq!(responder.published.len(), served);
            let queried = queried.into_inner();
            assert_eq!(queried.len(), served);
            assert!(queried.iter().all(|scope| desired.contains(scope)));
            assert_eq!(
                (sent, returned),
                if epoch == 0 { (served, served) } else { (0, 1) }
            );
            let revision = requester.ready(declaration(0), now).unwrap().changed_at;
            if let Some(previous) = watch_revision.replace(revision) {
                assert!(revision > previous);
                invalidations += 1;
            }
            for (i, room) in desired.iter().enumerate() {
                if let Some(entry) = requester.requested.get(room) {
                    let (_, items) = entry.view.ready().unwrap();
                    assert!(items.iter().all(|item| item == room));
                    peak_scope_items = peak_scope_items.max(items.len());
                }
                let observed = requester.ready(*room, now).map(|ready| ready.present);
                assert_eq!(
                    observed,
                    (i < served).then_some(*room == declaration(0) && epoch % 2 == 0)
                );
            }
            now += Duration::from_millis(100);
        }
        let mut withdrawn = 0;
        for _ in 0..3 {
            requester.step(
                &idle,
                |_| false,
                now,
                |frame| {
                    outgoing.push(frame);
                    true
                },
            );
            withdrawn += forward(&mut outgoing, &mut responder, now);
        }
        assert_eq!(withdrawn, served);
        assert!(requester.requested.is_empty() && responder.published.is_empty());
        responder.step(
            &idle,
            |_| panic!("polled a retired scope"),
            now,
            |_| panic!("sent for a retired scope"),
        );
        assert_eq!(peak_scope_items, 1);
        let request_entry_bytes = size_of::<(Declaration, Requested)>();
        let response_entry_bytes = size_of::<(Revision, Published)>();
        let peak_scope_item_bytes = peak_scope_items * size_of::<Declaration>();
        eprintln!(
            "declaration-scale offered={offered} retained_per_side={served} request_entry_bytes={request_entry_bytes} response_entry_bytes={response_entry_bytes} peak_scope_item_bytes={peak_scope_item_bytes} peak_poll_checks={peak_poll_checks} control_frames={} invalidations={invalidations} retained_after=0",
            3 * served + invalidations
        );
    }
}
