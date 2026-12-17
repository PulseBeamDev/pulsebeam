use super::*;
use crate::{
    TrackResources,
    observer::WatchStateObserver,
    resource_control::CatalogView,
    tests::{RunReconciliation, control},
};
use wire::control_catalog_result::Outcome;

#[test]
fn shared_pagination_stays_within_the_completed_room_and_cut() {
    use wire::control_catalog_record::Value;
    let view = CatalogView {
        view_revision: 7,
        records: ["alice", "bob", "carol"]
            .into_iter()
            .map(|participant| wire::ControlCatalogRecord {
                value: Some(Value::Participant(wire::Participant {
                    participant_id: participant.into(),
                    room_id: "room".into(),
                })),
            })
            .collect(),
    };
    let mut catalogs = Catalogs::default();
    let mut resources = TrackResources::default();
    let first = resources.new_owner().unwrap();
    let follow = resources.new_owner().unwrap();
    let wrong = resources.new_owner().unwrap();
    catalogs
        .open(
            first,
            "room".into(),
            WatchConfig {
                limit: 1,
                cursor: Vec::new(),
            },
        )
        .unwrap();
    catalogs.apply_shared(
        "room",
        CatalogSnapshot {
            completed: None,
            stale: false,
            collecting: Some(&view),
        },
        None,
    );
    let partial = catalogs.state(first).unwrap();
    assert_eq!(partial.status, WatchStatus::Partial);
    assert!(partial.page.unwrap().next_cursor().is_empty());
    let complete = || CatalogSnapshot {
        completed: Some(&view),
        stale: false,
        collecting: None,
    };
    catalogs.apply_shared("room", complete(), None);
    let page = catalogs.state(first).unwrap().page.unwrap();
    assert_eq!(page.participants()[0].id, "alice");
    assert!(page.has_more());
    let cursor = page.next_cursor();
    catalogs
        .open(
            follow,
            "room".into(),
            WatchConfig {
                limit: 2,
                cursor: cursor.clone(),
            },
        )
        .unwrap();
    catalogs
        .open(wrong, "another".into(), WatchConfig { limit: 2, cursor })
        .unwrap();
    catalogs.apply_shared("room", complete(), None);
    let page = catalogs.state(follow).unwrap().page.unwrap();
    assert_eq!(
        page.participants()
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>(),
        ["bob", "carol"]
    );
    assert!(!page.has_more());
    assert_eq!(
        catalogs.apply_shared("another", complete(), None)[0]
            .1
            .status,
        WatchStatus::ResetRequired
    );
    // A refresh prefix cannot shift offsets in the previous completed cut.
    let prefix = CatalogView {
        view_revision: 8,
        records: vec![participant("aaron")],
    };
    for collecting in [None, Some(&prefix)] {
        catalogs.apply_shared(
            "room",
            CatalogSnapshot {
                completed: Some(&view),
                stale: true,
                collecting,
            },
            None,
        );
        let retained = catalogs.state(follow).expect("refresh is not a reset");
        assert_eq!(retained.status, WatchStatus::Stale);
        let retained = retained.page.unwrap();
        assert_eq!(retained.participants(), page.participants());
        assert!(!retained.has_more());
    }
    catalogs.apply_shared("room", complete(), None);
    assert_eq!(catalogs.state(follow).unwrap().status, WatchStatus::Live);
    let settled = catalogs.apply_shared(
        "room",
        CatalogSnapshot {
            completed: Some(&prefix),
            stale: false,
            collecting: None,
        },
        None,
    );
    assert!(
        settled
            .iter()
            .any(|(owner, state)| *owner == follow && state.status == WatchStatus::ResetRequired)
    );
    assert!(catalogs.state(follow).is_none());
    catalogs.apply_shared("room", complete(), None);
    let follow = resources.new_owner().unwrap();
    catalogs
        .open(
            follow,
            "room".into(),
            WatchConfig {
                limit: 2,
                cursor: catalogs.state(first).unwrap().page.unwrap().next_cursor(),
            },
        )
        .unwrap();
    catalogs.disconnect();
    let settled = catalogs.apply_shared("room", complete(), None);
    assert!(
        settled
            .iter()
            .any(|(owner, state)| *owner == follow && state.status == WatchStatus::ResetRequired)
    );
    let failed = catalogs.apply_shared("room", complete(), Some(&CatalogProblem::Capacity));
    let [(owner, state)] = failed.as_slice() else {
        panic!("capacity must settle the remaining watch")
    };
    assert_eq!(*owner, first);
    assert_eq!(state.status, WatchStatus::Failed);
    assert_eq!(
        state.error.as_ref().unwrap().code,
        ErrorCode::CapacityExceeded
    );
    assert!(state.page.is_none());
    assert!(catalogs.state(first).is_none());
}

fn open(catalogs: &mut Catalogs, resources: &mut TrackResources, room: &str) -> TrackOwner {
    let owner = resources.new_owner().unwrap();
    let state = catalogs
        .open(owner, room.into(), WatchConfig::default())
        .unwrap();
    assert_eq!(state.status, WatchStatus::Loading);
    assert!(state.page.is_none());
    owner
}

#[test]
fn agent_observes_partial_catalog_without_receive_demand() {
    let (mut agent, control) = control::connected();
    let owner = agent
        .catalog_watch("room".into(), WatchConfig::default())
        .unwrap();
    let wire::datagram::Request::Catalog(request) = control.next(&mut agent) else {
        panic!("one catalog request")
    };
    let result = wire::ControlCatalogResult {
        query: request.query,
        request: request.request,
        outcome: Some(Outcome::Page(wire::ControlCatalogPage {
            room: request.room,
            view_revision: 1,
            records: vec![participant("publisher")],
            progress: Some(wire::control_catalog_page::Progress::NextCursor(vec![1])),
        })),
    };
    let payload =
        wire::datagram::encode_catalog_result(&result, wire::datagram::MAX_CONTROL_BYTES).unwrap();
    control.reply(&mut agent, payload.clone());
    let state = agent.catalog_watch_state(owner).unwrap();
    assert_eq!(state.status, WatchStatus::Partial);
    assert_eq!(state.page.unwrap().participants()[0].id, "publisher");
    assert!(agent.snapshot().topics.subscribers.is_empty());
    let closed = agent.close_catalog_watch(owner).unwrap();
    assert_eq!(closed.status, WatchStatus::Closed);
    assert!(closed.page.is_none());
    while let Some(effect) = agent.next_effect_after_turn() {
        assert!(
            matches!(effect, crate::Effect::Timer(_)),
            "unexpected work after close: {effect:?}"
        );
    }
    control.reply(&mut agent, payload);
    assert!(agent.catalog_watch_state(owner).is_none());
}

#[test]
fn failed_watch_projection_survives_until_terminal_notification_transfer_without_slot_history() {
    let (mut agent, control) = control::connected();
    let owner = agent
        .catalog_watch("room".into(), WatchConfig::default())
        .unwrap();
    let wire::datagram::Request::Catalog(request) = control.next(&mut agent) else {
        panic!("one catalog request")
    };
    let result = wire::ControlCatalogResult {
        query: request.query,
        request: request.request,
        outcome: Some(Outcome::Failure(wire::Failure {
            code: wire::FailureCode::PermissionDenied as i32,
            diagnostic: "private authority".into(),
        })),
    };
    let payload =
        wire::datagram::encode_catalog_result(&result, wire::datagram::MAX_CONTROL_BYTES).unwrap();
    control.reply(&mut agent, payload);
    let failed = agent.catalog_watch_state(owner).unwrap();
    assert_eq!(failed.status, WatchStatus::Failed);
    assert_eq!(
        failed.error.as_ref().unwrap().code,
        ErrorCode::PermissionDenied
    );
    assert!(
        !failed
            .error
            .as_ref()
            .unwrap()
            .message
            .contains("private authority")
    );
    assert!(failed.page.is_none());
    let mut transferred = false;
    while let Some(notification) = agent.next_notification() {
        if let crate::Notification::CatalogWatchTerminated {
            owner: ended,
            state,
        } = notification
        {
            assert_eq!(ended, owner.id());
            assert_eq!(state, failed);
            transferred = true;
        }
    }
    assert!(transferred);
    assert!(agent.catalog_watch_state(owner).is_none());
    for _ in 0..8 {
        agent
            .catalog_watch("room".into(), WatchConfig::default())
            .unwrap();
    }
}

#[test]
fn pre_admission_watch_scope_capacity_and_close_have_no_closed_owner_history() {
    let mut catalogs = Catalogs::default();
    let mut resources = TrackResources::default();
    let owners = (0..8)
        .map(|_| open(&mut catalogs, &mut resources, "room"))
        .collect::<Vec<_>>();
    let ninth = resources.new_owner().unwrap();
    assert_eq!(
        catalogs
            .open(ninth, "remote".into(), WatchConfig::default())
            .unwrap_err()
            .code,
        ErrorCode::CapacityExceeded
    );
    assert!(catalogs.state(owners[0]).unwrap().page.is_none());
    let final_state = catalogs.close(owners[0]).unwrap();
    assert_eq!(final_state.status, WatchStatus::Closed);
    assert!(final_state.page.is_none());
    assert!(catalogs.close(owners[0]).is_none());
    catalogs
        .open(ninth, "remote".into(), WatchConfig::default())
        .unwrap();
    assert_eq!(catalogs.watches.len(), 8);
    assert_eq!(catalogs.state(ninth).unwrap().room, "remote");
}

fn participant(id: &str) -> wire::ControlCatalogRecord {
    wire::ControlCatalogRecord {
        value: Some(wire::control_catalog_record::Value::Participant(
            wire::Participant {
                participant_id: id.into(),
                room_id: "room".into(),
            },
        )),
    }
}

#[test]
fn shared_page_is_immutable_and_observers_are_bounded() {
    let mut catalogs = Catalogs::default();
    let mut resources = TrackResources::default();
    let owner = open(&mut catalogs, &mut resources, "room");
    let mut publish = |revision, id| {
        let view = CatalogView {
            view_revision: revision,
            records: vec![participant(id)],
        };
        catalogs.apply_shared(
            "room",
            CatalogSnapshot {
                completed: Some(&view),
                collecting: None,
                stale: false,
            },
            None,
        );
        catalogs.state(owner).unwrap()
    };
    let published = publish(1, "alice");
    let current = publish(2, "bob");
    assert_eq!(current.page.as_ref().unwrap().participants()[0].id, "bob");
    assert_eq!(
        published.page.as_ref().unwrap().participants()[0].id,
        "alice"
    );
    let observer = WatchStateObserver::new(current.clone());
    let observers = (0..crate::observer::MAX_OBSERVERS)
        .map(|_| observer.updates().unwrap())
        .collect::<Vec<_>>();
    assert!(observer.updates().is_err());
    assert!(core::ptr::eq(
        current.page.as_deref().unwrap(),
        observer.state().page.as_deref().unwrap()
    ));
    observer.prepare(current, true).unwrap().notify();
    assert!(observer.state().page.is_none());
    drop(observers);
    catalogs.disconnect();
    let stale = catalogs.state(owner).unwrap();
    assert_eq!(stale.status, WatchStatus::Stale);
    assert!(stale.page.is_none());
}
