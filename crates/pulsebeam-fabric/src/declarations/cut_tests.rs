use super::*;

fn rev(value: u64) -> Revision {
    Revision::new(value).unwrap()
}

enum Op {
    Start(u64),
    Item(u64, Declaration),
    Final(u64, usize),
    Delta(u64, u64, Declaration, bool),
}

impl Op {
    fn apply(self, view: &mut Receive) -> Result<(), Error> {
        match self {
            Self::Start(r) => view.start(rev(r)),
            Self::Item(r, item) => view.item(rev(r), item),
            Self::Final(r, count) => view.finish(rev(r), count),
            Self::Delta(base, r, item, present) => view.delta(rev(base), rev(r), item, present),
        }
    }
}

#[test]
fn cut_model_owner_trace() {
    use Op::*;

    let a = Declaration {
        project: ProjectId::new(),
        room: RoomId::new("a").unwrap(),
        kind: Kind::Subscriber,
    };
    let b = Declaration {
        room: RoomId::new("b").unwrap(),
        ..a
    };
    let other_project = Declaration {
        project: ProjectId::new(),
        ..a
    };
    let other_kind = Declaration {
        kind: Kind::Queryable,
        ..a
    };
    let wildcard = Interest {
        project: a.project,
        room: None,
        kind: a.kind,
        mode: Mode::CurrentFuture,
    };
    let exact = Interest {
        mode: Mode::Current,
        room: Some(a.room),
        ..wildcard
    };
    let scripts = [
        (
            wildcard,
            [
                Start(1),
                Item(1, a),
                Final(2, 1),
                Final(1, 1),
                Delta(1, 2, b, true),
                Delta(1, 3, a, false),
                Start(3),
                Start(4),
                Final(4, 0),
            ],
        ),
        (
            exact,
            [
                Start(1),
                Item(1, a),
                Final(1, 1),
                Delta(1, 2, a, false),
                Start(2),
                Item(2, b),
                Final(2, 0),
                Start(3),
                Final(3, 0),
            ],
        ),
        (
            wildcard,
            [
                Start(1),
                Item(1, other_project),
                Final(1, 0),
                Start(2),
                Item(2, other_kind),
                Start(3),
                Item(3, a),
                Item(3, a),
                Final(3, 1),
            ],
        ),
    ];
    for (script, (scope, ops)) in (1..).zip(scripts) {
        let mut view = Receive::new(Role::Edge, Role::Router, scope).unwrap();
        let mut result = Ok(());
        for (step, op) in (0..).zip(ops.into_iter().map(Some).chain([None])) {
            let code = match result {
                Ok(()) => 0,
                Err(Error::Stale) => 1,
                Err(Error::Scope) => 2,
                Err(Error::Capacity) => 3,
                Err(Error::NeedsSnapshot) => 4,
            };
            let (revision, contents) = view.ready().map_or((0, 0), |(revision, ready)| {
                assert!(ready.iter().all(|item| *item == a || *item == b));
                (
                    revision.get(),
                    u64::from(ready.contains(&a)) + 2 * u64::from(ready.contains(&b)),
                )
            });
            println!(
                "CUT_ROW {}",
                script * 10_000 + step * 1000 + code * 100 + revision * 10 + contents
            );
            if let Some(op) = op {
                result = op.apply(&mut view);
            }
        }
    }
}

#[test]
fn exact_delta_capacity_keeps_noop_but_rejects_growth() {
    let project = ProjectId::new();
    let scope = Interest {
        project,
        room: None,
        kind: Kind::Subscriber,
        mode: Mode::CurrentFuture,
    };
    let item = |index| Declaration {
        project,
        room: RoomId::new(&format!("room-{index}")).unwrap(),
        kind: scope.kind,
    };
    let mut view = Receive::new(Role::Edge, Role::Router, scope).unwrap();
    view.start(rev(1)).unwrap();
    for index in 0..MAX_DECLARATIONS {
        view.item(rev(1), item(index)).unwrap();
    }
    view.finish(rev(1), MAX_DECLARATIONS).unwrap();
    view.delta(rev(1), rev(2), item(0), true).unwrap();
    assert_eq!(
        view.ready().map(|(r, set)| (r, set.len())),
        Some((rev(2), MAX_DECLARATIONS))
    );
    assert_eq!(
        view.delta(rev(2), rev(3), item(MAX_DECLARATIONS), true),
        Err(Error::Capacity)
    );
    assert!(view.ready().is_none());
    assert_eq!(view.start(rev(3)), Err(Error::Stale));
    view.start(rev(4)).unwrap();
    view.finish(rev(4), 0).unwrap();
    assert_eq!(view.ready(), Some((rev(4), &BTreeSet::new())));
}
