use super::*;
use crate::cluster::fabric::{
    Budget, interest,
    routing::{Error, Input, Output, Routing, Updates},
    topology::{Region, Roster},
};
use pulsebeam_core::fabric::canonical::Dependencies;
use std::{cell::Cell, rc::Rc};

const P: PublicationId =
    PublicationId::from_bytes(0x019a01bd1e2770008000000000000001_u128.to_be_bytes());
const Q: PublicationId =
    PublicationId::from_bytes(0x019a01bd1e2770008000000000000003_u128.to_be_bytes());
const FIRST: NonZeroU64 = NonZeroU64::MAX;
const SECOND: NonZeroU64 = NonZeroU64::MIN;
const TARGET: Target = Target {
    connection: ConnectionId::from_bytes(0x019a01bd1e2770008000000000000001_u128.to_be_bytes()),
    receiver: Some(FIRST.get()),
};
const OTHER: Target = Target {
    connection: ConnectionId::from_bytes(0x019a01bd1e2870008000000000000001_u128.to_be_bytes()),
    ..TARGET
};
fn router(handles: usize) -> Routing {
    Routing::isolated(vec!["room".into()], handles, 2)
}
fn publish(id: PublicationId) -> Input<'static> {
    Input::Publish {
        id,
        namespace: "room".into(),
        key: "camera".into(),
        profile: Profile::Av1,
    }
}
fn selector(exact: Option<PublicationId>) -> Selector {
    Selector::new(
        "room".into(),
        if exact.is_some() { "camera" } else { "**" }.into(),
        exact,
    )
    .unwrap()
}
fn subscribe(handle: NonZeroU64, target: Target, selection: u32) -> Input<'static> {
    Input::Acquire(
        handle,
        Grant::subscribe(selector(None), target, selection, |_| true),
    )
}
fn available(changes: Updates) -> Match {
    let Some(Output::Local(Change::Available(ticket))) = changes.0.first() else {
        panic!("{changes:?}")
    };
    *ticket
}
fn mask(router: &Routing, p: PublicationId) -> u32 {
    router.demands().upstream(p).map_or(0, |(_, r)| r.selection)
}
fn deliver(router: &Routing, position: u32) -> Vec<Delivery> {
    let mut deliveries = vec![];
    router.edge().deliver(
        P,
        Original {
            position: position.into(),
            profile: Profile::Av1,
            marker: true,
            timestamp: 1,
            dd: Dependencies::NONE,
            payload: b"fragment",
        },
        |d| deliveries.push(d),
    );
    deliveries
}

#[test]
fn enumeration_ends_before_future_matches_and_never_discloses_denied_publications() {
    let mut router = router(3);
    assert!(router.apply(publish(P)).unwrap().0.is_empty());
    let updates = router
        .apply(Input::Acquire(
            FIRST,
            Grant::observe(selector(None), |p| p.id == P),
        ))
        .unwrap();
    let [
        Output::Local(Change::Available(seen)),
        Output::Local(Change::LocalComplete(FIRST)),
    ] = updates.0.as_slice()
    else {
        panic!("{updates:?}")
    };
    assert_eq!(router.edge().resolve(*seen).unwrap().key, "camera");
    assert!(matches!(
        router.apply(Input::Select(*seen, 5)),
        Err(Error::InvalidSelection)
    ));
    let second = router
        .apply(Input::Acquire(
            SECOND,
            Grant::observe(selector(None), |_| true),
        ))
        .unwrap();
    assert_eq!(available(second).publication, P);
    let updates = router.apply(publish(Q)).unwrap();
    let [Output::Local(Change::Available(future))] = updates.0.as_slice() else {
        panic!("{updates:?}")
    };
    assert_eq!((future.handle, future.publication), (SECOND, Q));
    assert_eq!((mask(&router, P), mask(&router, Q)), (0, 0));
    let publisher = router.declarations().publisher(P).unwrap();
    let updates = router.apply(Input::Unpublish(publisher)).unwrap();
    assert!(matches!(
        updates.0.as_slice(),
        [
            Output::Local(Change::Retired(_)),
            Output::Local(Change::Retired(_))
        ]
    ));
    assert!(router.edge().resolve(*seen).is_none());
    assert!(router.edge().resolve(*future).is_some());
}

#[test]
fn observer_cuts_advance_only_for_visible_changes_and_close_on_release() {
    let mut router = router(2);
    let (writer, mut reader) = pulsebeam_runtime::sync::watch::channel(None);
    let visible = Rc::new(Cell::new(true));
    let permission = visible.clone();
    let grant = Grant::observe(selector(None), move |p| p.id == P && permission.get()).with_view(
        move |snapshot| {
            let Snapshot::Ready(view) = snapshot else {
                panic!("expected a complete projection")
            };
            writer.send_replace(Some((view.revision, view.get(P).map(|p| p.id))));
        },
    );
    let _ = router.apply(Input::Acquire(FIRST, grant)).unwrap();
    let (initial, empty) = reader.borrow_and_update().unwrap();
    assert!(empty.is_none());
    let _ = router.apply(publish(Q)).unwrap();
    assert!(!reader.has_changed().unwrap());
    let _ = router.apply(publish(P)).unwrap();
    let (next, contents) = reader.borrow_and_update().unwrap();
    assert!(next > initial);
    assert_eq!(contents, Some(P));
    assert_eq!(mask(&router, P), 0);
    visible.set(false);
    let _ = router.apply(Input::Reauthorize).unwrap();
    let (revoked, empty) = reader.borrow_and_update().unwrap();
    assert!(revoked > next);
    assert!(empty.is_none());
    let _ = router.apply(Input::Release(FIRST)).unwrap();
    assert!(reader.has_changed().is_err());
}

#[test]
fn overlap_resolves_one_choice_per_output_and_one_admission_per_consumer() {
    let mut router = router(4);
    let updates = router.apply(subscribe(FIRST, TARGET, 1)).unwrap();
    assert!(matches!(
        updates.0.as_slice(),
        [Output::Local(Change::LocalComplete(FIRST))]
    ));
    let first = available(router.apply(publish(P)).unwrap());
    let second = available(
        router
            .apply(Input::Acquire(
                SECOND,
                Grant::subscribe(selector(Some(P)), TARGET, 4, |_| true),
            ))
            .unwrap(),
    );
    assert_eq!(mask(&router, P), 1);
    let b = Target {
        receiver: Some(SECOND.get()),
        ..TARGET
    };
    let _ = router
        .apply(subscribe(NonZeroU64::new(2).unwrap(), b, 2))
        .unwrap();
    let _ = router
        .apply(subscribe(NonZeroU64::new(3).unwrap(), OTHER, 8))
        .unwrap();
    assert_eq!(mask(&router, P), 11);
    let sent = deliver(&router, 42);
    assert_eq!(sent.len(), 3);
    for d in &sent {
        assert_eq!(router.edge().cutoff(*d).unwrap().target(), d.target);
    }
    let held = *sent.iter().find(|d| d.target == TARGET).unwrap();
    assert_eq!(held.selected, first);
    assert!(router.edge().current(held));
    let installed = router.edge().cutoff(held).unwrap();
    let sibling = router
        .edge()
        .cutoff(*sent.iter().find(|d| d.target == b).unwrap())
        .unwrap();
    assert!(router.apply(Input::Select(first, 1)).unwrap().0.is_empty());
    assert!(installed.is_live());
    let explicit = Dependencies::new(3, &[0xc0, 0, 42, 0x22, 0x60])
        .unwrap()
        .selection();
    assert!(installed.allows(Some(explicit)));
    assert!(!sibling.allows(Some(explicit)));
    assert!(!sibling.allows(None));
    let changes = router.apply(Input::Select(first, 16)).unwrap();
    assert!(matches!(changes.0.as_slice(), [
        Output::Local(Change::Uninstall(old)),
        Output::Local(Change::Install(new)),
        Output::Publisher(P,26),
    ] if *old == held && new.selected == first && new.selection == 16 && router.edge().current(*new)));
    assert!(!router.edge().current(held));
    assert!(!installed.is_live());
    assert!(sibling.is_live());
    assert_eq!(mask(&router, P), 26);
    let _ = router.apply(Input::Select(first, 1)).unwrap();
    assert!(
        !router.edge().current(held),
        "reverting a mask revived held work"
    );
    assert!(router.edge().cutoff(held).is_none());
    assert!(!installed.is_live());
    let _ = router.apply(Input::Release(FIRST)).unwrap();
    assert!(router.edge().resolve(first).is_none());
    assert_eq!(mask(&router, P), 14);
    assert!(deliver(&router, 42).is_empty());
    assert!(deliver(&router, 43).iter().any(|d| d.selected == second));
    let _ = router.apply(publish(Q)).unwrap();
    assert_eq!(mask(&router, Q), 10);
    assert!(sibling.is_live());
    drop(router);
    assert!(!sibling.is_live());
}

#[test]
fn prepared_projections_coalesce_without_reinstalling_or_reviving_work() {
    let mut router = router(2);
    let _ = router.apply(publish(P)).unwrap();
    let acquire = || {
        Input::Acquire(
            FIRST,
            Grant::subscribe(selector(Some(P)), TARGET, 7, |_| true).with_local(|_| true),
        )
    };
    let ticket = available(router.apply(acquire()).unwrap());
    let _ = router.apply(subscribe(SECOND, OTHER, 8)).unwrap();
    let first = router.edge().active(TARGET, ticket).unwrap();
    let installed = router.edge().cutoff(first).unwrap();
    assert_eq!(deliver(&router, 42).len(), 2);
    let project = |mask| installed.project(NonZeroU32::new(mask).unwrap());
    project(2);
    project(17);
    assert_eq!(installed.demand(), Some(7));
    let changes = router.apply(Input::Reauthorize).unwrap();
    assert!(matches!(changes.0.as_slice(), [Output::Publisher(P, 9)]));
    assert_eq!(installed.demand(), Some(1));
    assert!(installed.is_live());
    assert!(deliver(&router, 42).is_empty());
    assert!(!router.edge().current(first));
    project(7);
    let _ = router.apply(Input::Reauthorize).unwrap();
    assert_eq!(mask(&router, P), 15);
    assert!(!router.edge().current(first));
    assert_eq!(router.edge().installed(&installed).unwrap().selection, 7);
    project(4);
    let _ = router.apply(Input::Release(FIRST)).unwrap();
    let next = available(router.apply(acquire()).unwrap());
    assert!(!installed.is_live());
    project(1);
    let _ = router.apply(Input::Reauthorize).unwrap();
    assert_eq!(router.edge().active(TARGET, next).unwrap().selection, 7);
    assert_eq!(mask(&router, P), 15);
}

#[test]
fn output_identity_keeps_connection_incarnations_and_optional_references_distinct() {
    let mut router = router(3);
    let _ = router.apply(publish(P)).unwrap();
    let whole = Target::from(TARGET.connection);
    let zero = Target {
        receiver: Some(0),
        ..whole
    };
    let other = Target {
        receiver: Some(0),
        ..OTHER
    };
    let third = NonZeroU64::new(3).unwrap();
    for (handle, target) in [(FIRST, whole), (SECOND, zero), (third, other)] {
        let _ = router.apply(subscribe(handle, target, 1)).unwrap();
    }
    let sent = deliver(&router, 1);
    assert_eq!(
        sent.iter().map(|d| d.target).collect::<Vec<_>>(),
        [whole, zero, other]
    );
    let installed = sent
        .iter()
        .map(|d| router.edge().cutoff(*d).unwrap())
        .collect::<Vec<_>>();
    let _ = router.apply(Input::Release(SECOND)).unwrap();
    assert!(installed[0].is_live());
    assert!(!installed[1].is_live());
    assert!(installed[2].is_live());
    let _ = router.apply(subscribe(SECOND, zero, 1)).unwrap();
    assert!(deliver(&router, 1).is_empty());
    assert_eq!(deliver(&router, 2).len(), 3);
    assert!(!installed[1].is_live());
}

#[test]
fn revocation_fences_queued_work_and_reacquisition_cannot_restore_old_authority() {
    let mut router = router(2);
    let _ = router.apply(publish(P)).unwrap();
    let allowed = Rc::new(Cell::new(true));
    let policy = allowed.clone();
    let grant = Grant::subscribe(selector(None), TARGET, 4, move |_| policy.get());
    let old = available(router.apply(Input::Acquire(FIRST, grant)).unwrap());
    let _ = router.apply(subscribe(SECOND, OTHER, 1)).unwrap();
    let sent = deliver(&router, 42);
    let held = *sent.iter().find(|d| d.target == TARGET).unwrap();
    let queued = router.edge().cutoff(held).unwrap();
    allowed.set(false);
    assert!(router.edge().resolve(old).is_none());
    assert!(router.edge().cutoff(held).is_none());
    assert!(!router.edge().current(held));
    assert_eq!(deliver(&router, 43).len(), 1);
    let changes = router.apply(Input::Reauthorize).unwrap();
    assert!(!queued.is_live());
    assert!(
        matches!(changes.0.as_slice(),[Output::Local(Change::Revoked(t)),Output::Local(Change::Uninstall(d)),Output::Publisher(P,1)] if *t==old && *d==held)
    );
    assert_eq!(mask(&router, P), 1);
    let _ = router.apply(Input::Release(FIRST)).unwrap();
    let new = available(router.apply(subscribe(FIRST, TARGET, 4)).unwrap());
    assert_ne!(new, old);
    assert!(!router.edge().current(held));
    assert!(matches!(
        router.apply(Input::Select(old, 8)),
        Err(Error::InvalidSelection)
    ));
}

#[test]
fn temporary_absence_preserves_selection_and_history_and_refuses_untracked_matches() {
    use crate::cluster::fabric::{routing::Handoff, topology::Attachment};
    let pair = Attachment {
        local: 1,
        remote: 2,
        boundary: NonZeroU64::MIN,
    };
    let region = Region::new(Roster::new(&[1], &[], &[pair]).unwrap(), 1, NonZeroU64::MIN).unwrap();
    let mut router = Routing::new(
        region,
        NonZeroUsize::MIN,
        NonZeroUsize::MIN,
        Budget::MAX,
        false,
        crate::cluster::fabric::provision::Transit::new(vec!["room".into()]).unwrap(),
    );
    let _ = router.apply(Input::Attachments(vec![2])).unwrap();
    let port = router.handoff(2).unwrap();
    let declare = |id: PublicationId, serial, present| {
        Input::Handoff(
            port,
            Handoff::Declare(Declare {
                publication_id: id.as_bytes().to_vec(),
                origin: 3,
                ingress: 2,
                namespace_id: "room".into(),
                key: "camera".into(),
                primary_pt: 97,
                declaration_id: serial,
                present,
            }),
        )
    };
    let _ = router.apply(subscribe(FIRST, TARGET, 4)).unwrap();
    let first = available(router.apply(declare(P, 1, true)).unwrap());
    let _ = router.apply(Input::Select(first, 2)).unwrap();
    let held = deliver(&router, 42)[0];
    let changes = router.apply(declare(P, 1, false)).unwrap();
    assert!(
        matches!(changes.0.as_slice(),[Output::Local(Change::Unavailable(m)),Output::Local(Change::Uninstall(d))] if *m==first && *d==held)
    );
    assert!(!router.edge().current(held));
    let overflow = router.apply(declare(Q, 2, true)).unwrap();
    assert!(matches!(
        overflow.0.as_slice(),
        [Output::Local(Change::Incomplete(FIRST))]
    ));
    assert_eq!(mask(&router, Q), 0);
    let _ = router.apply(declare(Q, 2, false)).unwrap();
    let replacement = available(router.apply(declare(P, 3, true)).unwrap());
    assert_ne!(first, replacement);
    assert_eq!(mask(&router, P), 2);
    assert!(deliver(&router, 42).is_empty());
    assert_eq!(deliver(&router, 43).len(), 1);
    assert!(!router.edge().current(held));
}

#[test]
fn grant_revocation_skips_revoked_fallback_and_preserves_continuing_output() {
    let mut router = router(3);
    let third = NonZeroU64::new(3).unwrap();
    let _ = router.apply(publish(P)).unwrap();
    let first = available(router.apply(subscribe(FIRST, TARGET, 1)).unwrap());
    let second = available(router.apply(subscribe(SECOND, TARGET, 2)).unwrap());
    let continuing = available(router.apply(subscribe(third, TARGET, 4)).unwrap());
    let held = deliver(&router, 42)[0];
    let updates = router.apply(Input::Revoke([FIRST, SECOND].into())).unwrap();
    assert!(matches!(updates.0.as_slice(), [
        Output::Local(Change::Revoked(a)),
        Output::Local(Change::Revoked(b)),
        Output::Local(Change::Uninstall(old)),
        Output::Local(Change::Install(new)),
        Output::Publisher(P,4)
    ] if (*a,*b)==(first,second) && *old == held && new.selected == continuing));
    assert!(!router.edge().current(held));
    assert!(deliver(&router, 42).is_empty());
    assert_eq!(deliver(&router, 43)[0].selected, continuing);
    let future = router.apply(publish(Q)).unwrap();
    assert!(matches!(future.0.as_slice(), [
        Output::Local(Change::Available(t)),Output::Local(Change::Install(_)),Output::Publisher(Q,4)
    ] if t.handle == third));
    let _ = router.apply(subscribe(FIRST, TARGET, 1)).unwrap();
    let _ = router.apply(subscribe(SECOND, TARGET, 2)).unwrap();
}

#[test]
fn scoped_handle_projects_all_filters_atomically_and_enumerates_overlap_once() {
    use crate::cluster::fabric::{routing::Handoff, topology::Attachment};
    let pair = Attachment {
        local: 1,
        remote: 2,
        boundary: NonZeroU64::MIN,
    };
    let region = Region::new(Roster::new(&[1], &[], &[pair]).unwrap(), 1, NonZeroU64::MIN).unwrap();
    let mut router = Routing::new(
        region,
        NonZeroUsize::new(2).unwrap(),
        NonZeroUsize::MIN,
        Budget::MAX,
        false,
        crate::cluster::fabric::provision::Transit::new(vec!["room".into()]).unwrap(),
    );
    let _ = router.apply(Input::Attachments(vec![2])).unwrap();
    let _ = router.apply(publish(P)).unwrap();
    let _ = router
        .apply(Input::Acquire(
            FIRST,
            Grant::observe(selector(Some(P)), |_| true),
        ))
        .unwrap();
    let acquire = |namespace: &str| {
        let filters = ["cam*", "*era"]
            .map(|expression| Selector::new(namespace.into(), expression.into(), None).unwrap());
        Input::Acquire(
            SECOND,
            Grant::scoped(filters.into(), Some((TARGET, 2)), |_| true).unwrap(),
        )
    };
    assert!(matches!(
        router.apply(acquire("room")),
        Err(Error::Interest(interest::Error::Capacity))
    ));
    assert_eq!(mask(&router, P), 0);
    let _ = router.apply(Input::Release(FIRST)).unwrap();
    assert!(matches!(
        router.apply(acquire("other")),
        Err(Error::UnauthorizedNamespace)
    ));
    let added = router.apply(acquire("room")).unwrap();
    let [
        Output::Handoff(2, Handoff::Interest(a)),
        Output::Handoff(2, Handoff::Interest(b)),
        Output::Local(Change::Available(ticket)),
        Output::Local(Change::LocalComplete(SECOND)),
        Output::Local(Change::Install(installed)),
        Output::Publisher(P, 2),
    ] = added.0.as_slice()
    else {
        panic!("{added:?}")
    };
    assert_eq!(
        (a.expression.as_str(), b.expression.as_str()),
        ("*era", "cam*")
    );
    assert!(a.present && b.present);
    assert_eq!(ticket.publication, P);
    assert_eq!(deliver(&router, 1).len(), 1);
    let removed = router.apply(Input::Release(SECOND)).unwrap();
    let [
        Output::Handoff(2, Handoff::Interest(x)),
        Output::Handoff(2, Handoff::Interest(y)),
        Output::Local(Change::Uninstall(removed_output)),
        Output::Publisher(P, 0),
    ] = removed.0.as_slice()
    else {
        panic!("{removed:?}")
    };
    assert_eq!(installed, removed_output);
    assert_eq!(
        *x,
        crate::cluster::fabric::Interest {
            present: false,
            ..a.clone()
        }
    );
    assert_eq!(
        *y,
        crate::cluster::fabric::Interest {
            present: false,
            ..b.clone()
        }
    );
}

#[test]
fn import_requires_the_exact_authorized_output_and_rechecks_its_immutable_publication() {
    let published = Publication {
        id: P,
        origin: 2,
        namespace: "room".into(),
        key: "camera".into(),
        profile: Profile::Av1,
    };
    let bind =
        |grant: Grant| grant.with_import(published.clone(), Some, |_, _| panic!("no supply"));
    for invalid in [
        Grant::observe(selector(Some(P)), |_| true),
        Grant::subscribe(selector(None), TARGET, 1, |_| true),
        Grant::subscribe(selector(Some(Q)), TARGET, 1, |_| true),
        Grant::subscribe(
            Selector::new("other".into(), "camera".into(), Some(P)).unwrap(),
            TARGET,
            1,
            |_| true,
        ),
        Grant::subscribe(
            Selector::new("room".into(), "mic".into(), Some(P)).unwrap(),
            TARGET,
            1,
            |_| true,
        ),
    ] {
        assert!(matches!(bind(invalid), Err(interest::Error::Invalid)));
    }
    let live = Rc::new(Cell::new(false));
    let grant = || {
        let live = live.clone();
        Grant::subscribe(selector(Some(P)), TARGET, 1, move |_| live.get())
    };
    assert!(matches!(bind(grant()), Err(interest::Error::Denied)));
    live.set(true);
    let exact = bind(grant()).unwrap();
    assert!(exact.permits(&published));
    assert!(!exact.permits(&Publication {
        origin: 3,
        ..published.clone()
    }));
    assert!(!exact.permits(&Publication {
        profile: Profile::H264,
        ..published.clone()
    }));
    live.set(false);
    assert!(!exact.permits(&published));
}

#[test]
fn refused_subscription_does_not_change_observation_or_install_partial_demand() {
    let mut router = router(1);
    let _ = router.apply(publish(P)).unwrap();
    let seen = available(
        router
            .apply(Input::Acquire(
                FIRST,
                Grant::observe(selector(None), |_| true),
            ))
            .unwrap(),
    );
    assert!(matches!(
        router.apply(subscribe(SECOND, TARGET, 1)),
        Err(Error::Interest(interest::Error::Capacity))
    ));
    assert_eq!(mask(&router, P), 0);
    assert!(router.edge().resolve(seen).is_some());
    let _ = router.apply(Input::Release(FIRST)).unwrap();
    let _ = router.apply(subscribe(SECOND, TARGET, 1)).unwrap();
    assert_eq!(mask(&router, P), 1);
    assert_eq!(deliver(&router, 42).len(), 1);
}
