use super::*;
use crate::{
    IdGenerator, TrackResources,
    native_state::{NativeState, Resource},
    observer::WatchStateObserver,
};
use pulsebeam_proto::{
    catalog::{CatalogPageMetadata, fragment_entry},
    state::codec,
};

fn native() -> NativeState {
    NativeState::new(
        64 * 1024 * 1024,
        wire::Participant {
            participant_id: "self".into(),

            room_id: "room".into(),
        },
    )
    .unwrap()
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

fn records(
    id: u64,
    revision: u64,
    participant: &str,
    tracks: usize,
) -> Vec<wire::CatalogPageRecord> {
    let entry = wire::CatalogParticipantEntry {
        participant: Some(wire::Participant {
            participant_id: participant.into(),

            room_id: "room".into(),
        }),
        tracks: (0..tracks)
            .map(|index| wire::Track {
                publication_id: format!("pub_00000000001R0100000000{index:04}0"),
                participant_id: participant.into(),
                room_id: "room".into(),
                track_id: format!("track-{index:030}"),
                kind: Some(wire::track::Kind::Data(wire::DataTrack {
                    byte_record: false,
                    capture_clock: None,
                    delivery: wire::DataDelivery::Latest as i32,
                    record_dd: false,
                })),
            })
            .collect(),
    };
    let metadata = CatalogPageMetadata {
        watch_id: id,
        room: "room".into(),
        revision,
        complete: true,
        partial: false,
        has_more: false,
        next_cursor: Vec::new(),
        cursor_expires_at_unix_seconds: 0,
    };
    let mut records = fragment_entry(&metadata, 0, &entry).unwrap();
    for record in &mut records {
        record.complete = false;
    }
    records.last_mut().unwrap().complete = true;
    records
}

fn page(record: wire::CatalogPageRecord) -> wire::CatalogServerRecord {
    wire::CatalogServerRecord {
        response: Some(wire::catalog_server_record::Response::Page(record)),
    }
}

#[test]
fn agent_emits_raw_open_observes_partial_page_and_closes_without_receive_demand() {
    use crate::tests::{RunReconciliation, native_connection::connected};
    use crate::{DataChannelEffect, DataChannelEvent, Effect, HostEvent};
    let (mut agent, generation, channel) = connected(crate::TopicRegistrations::default());
    let owner = agent
        .catalog_watch("room".into(), WatchConfig::default())
        .unwrap();
    let Some(Effect::DataChannel(DataChannelEffect::Send {
        payload, operation, ..
    })) = agent.next_effect_after_turn()
    else {
        panic!("catalog open was not signaled")
    };
    let batch = codec::decode_client(&payload).unwrap();
    assert!(batch.records.is_empty());
    let Some(wire::catalog_client_record::Command::Open(request)) =
        &batch.catalog_records[0].command
    else {
        panic!("open expected")
    };
    let id = request.watch_id;
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Sent {
            generation,
            channel,
            operation,
        }))
        .unwrap();
    let response = wire::ServerStateBatch {
        catalog_records: records(id, 1, "publisher", 1)
            .into_iter()
            .map(|mut record| {
                record.partial = true;
                page(record)
            })
            .collect(),
        ..Default::default()
    };
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Message {
            generation,
            channel,
            binary: true,
            payload: codec::encode_server(&response).unwrap(),
        }))
        .unwrap();
    let state = agent.catalog_watch_state(owner).unwrap();
    assert_eq!(state.status, WatchStatus::Partial);
    assert_eq!(
        state.page.as_ref().unwrap().participants()[0]
            .publications
            .len(),
        1
    );
    assert!(agent.snapshot().topics.subscribers.is_empty());
    let closed = agent.close_catalog_watch(owner).unwrap();
    assert_eq!(closed.status, WatchStatus::Closed);
    assert!(closed.page.is_none());
    let Some(Effect::DataChannel(DataChannelEffect::Send { payload, .. })) =
        agent.next_effect_after_turn()
    else {
        panic!("catalog close was not signaled")
    };
    let batch = codec::decode_client(&payload).unwrap();
    assert!(batch.records.is_empty());
    assert!(
        matches!(&batch.catalog_records[0].command, Some(wire::catalog_client_record::Command::Close(close)) if close.watch_id == id)
    );
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Message {
            generation,
            channel,
            binary: true,
            payload: codec::encode_server(&response).unwrap(),
        }))
        .unwrap();
    assert!(agent.catalog_watch_state(owner).is_none());
}

#[test]
fn failed_watch_projection_survives_until_terminal_notification_transfer_without_slot_history() {
    use crate::tests::{RunReconciliation, native_connection::connected};
    use crate::{DataChannelEffect, DataChannelEvent, Effect, HostEvent};
    let (mut agent, generation, channel) = connected(crate::TopicRegistrations::default());
    let owner = agent
        .catalog_watch("room".into(), WatchConfig::default())
        .unwrap();
    let Some(Effect::DataChannel(DataChannelEffect::Send { payload, .. })) =
        agent.next_effect_after_turn()
    else {
        panic!("catalog open expected")
    };
    let batch = codec::decode_client(&payload).unwrap();
    let Some(wire::catalog_client_record::Command::Open(request)) =
        &batch.catalog_records[0].command
    else {
        panic!("open expected")
    };
    let response = wire::ServerStateBatch {
        catalog_records: vec![wire::CatalogServerRecord {
            response: Some(wire::catalog_server_record::Response::Error(
                wire::CatalogWatchError {
                    watch_id: request.watch_id,
                    failure: Some(wire::Failure {
                        code: wire::FailureCode::PermissionDenied as i32,
                        diagnostic: "private authority".into(),
                    }),
                },
            )),
        }],
        ..Default::default()
    };
    agent
        .handle(HostEvent::DataChannel(DataChannelEvent::Message {
            generation,
            channel,
            binary: true,
            payload: codec::encode_server(&response).unwrap(),
        }))
        .unwrap();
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
    assert!(catalogs.pending.is_empty());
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

#[test]
fn partial_is_not_live_and_terminal_errors_fence_committed_and_staged_pages() {
    use wire::FailureCode;
    for (failure, status, code) in [
        (
            FailureCode::ResourceGone,
            WatchStatus::ResetRequired,
            ErrorCode::Closed,
        ),
        (
            FailureCode::CapacityExceeded,
            WatchStatus::ResetRequired,
            ErrorCode::CapacityExceeded,
        ),
        (
            FailureCode::PermissionDenied,
            WatchStatus::Failed,
            ErrorCode::PermissionDenied,
        ),
    ] {
        let mut catalogs = Catalogs::default();
        let mut resources = TrackResources::default();
        let owner = open(&mut catalogs, &mut resources, "room");
        catalogs
            .reconcile(IdGenerator::new().generation(), &mut native())
            .unwrap();
        let id = catalogs.watches[&owner].wire.unwrap();
        let empty = |revision, partial| {
            page(wire::CatalogPageRecord {
                watch_id: id,
                room: "room".into(),
                revision,
                complete: true,
                partial,
                ..Default::default()
            })
        };
        let (_, partial) = catalogs.apply(empty(1, true)).unwrap();
        assert_eq!(partial.status, WatchStatus::Partial);
        assert!(partial.page.unwrap().participants().is_empty());
        let (_, live) = catalogs.apply(empty(2, false)).unwrap();
        assert_eq!(live.status, WatchStatus::Live);
        assert_eq!(live.page.as_ref().unwrap().revision(), 2);
        assert!(catalogs.apply(empty(1, true)).is_none());
        let staged = records(
            id,
            3,
            "publisher",
            pulsebeam_proto::catalog::MAX_TRACKS_PER_PARTICIPANT,
        );
        let (first, tail) = staged.split_first().unwrap();
        assert!(!tail.is_empty());
        assert!(catalogs.apply(page(first.clone())).is_none());
        assert_eq!(catalogs.state(owner).unwrap(), live);
        let (_, terminal) = catalogs
            .apply(wire::CatalogServerRecord {
                response: Some(wire::catalog_server_record::Response::Error(
                    wire::CatalogWatchError {
                        watch_id: id,
                        failure: Some(wire::Failure {
                            code: failure as i32,
                            ..Default::default()
                        }),
                    },
                )),
            })
            .unwrap();
        assert_eq!(terminal.status, status);
        assert!(terminal.status.is_terminal() && terminal.page.is_none());
        assert_eq!(terminal.error.unwrap().code, code);
        for record in tail {
            assert!(catalogs.apply(page(record.clone())).is_none());
        }
        assert!(catalogs.apply(empty(4, false)).is_none());
        assert!(catalogs.state(owner).is_none());
    }
}

#[test]
fn atomic_replacements_ignore_stale_fragments_and_share_the_published_page() {
    let mut catalogs = Catalogs::default();
    let mut resources = TrackResources::default();
    let owner = open(&mut catalogs, &mut resources, "room");
    let mut ids = IdGenerator::new();
    catalogs.reconcile(ids.generation(), &mut native()).unwrap();
    let id = catalogs.watches[&owner].wire.unwrap();
    for record in records(id, 1, "a", 0) {
        catalogs.apply(page(record));
    }
    let published = catalogs.state(owner).unwrap();
    assert_eq!(published.status, WatchStatus::Live);
    assert!(!published.page.as_ref().unwrap().has_more());
    let replacement = records(
        id,
        2,
        "b",
        pulsebeam_proto::catalog::MAX_TRACKS_PER_PARTICIPANT,
    );
    assert!(replacement.len() > 1);
    assert!(catalogs.apply(page(replacement[0].clone())).is_none());
    assert!(core::ptr::eq(
        published.page.as_deref().unwrap(),
        catalogs.state(owner).unwrap().page.as_deref().unwrap()
    ));
    for record in records(id, 3, "c", 0) {
        catalogs.apply(page(record));
    }
    for record in replacement.into_iter().skip(1) {
        assert!(catalogs.apply(page(record)).is_none());
    }
    let current = catalogs.state(owner).unwrap();
    assert_eq!(current.page.as_ref().unwrap().participants()[0].id, "c");
    assert_eq!(published.page.as_ref().unwrap().participants()[0].id, "a");
    let observer = WatchStateObserver::new(current.clone());
    let mut observers = Vec::new();
    for _ in 0..crate::observer::MAX_OBSERVERS {
        observers.push(observer.updates().unwrap());
    }
    assert!(observer.updates().is_err());
    assert!(core::ptr::eq(
        current.page.as_deref().unwrap(),
        observer.state().page.as_deref().unwrap()
    ));
    observer.close(current).unwrap();
    assert!(observer.state().page.is_none());
    catalogs.disconnect();
    assert_eq!(catalogs.state(owner).unwrap().status, WatchStatus::Stale);
    assert!(catalogs.state(owner).unwrap().page.is_none());
    catalogs.reconcile(ids.generation(), &mut native()).unwrap();
    assert_eq!(catalogs.state(owner).unwrap().status, WatchStatus::Stale);
    let id = catalogs.watches[&owner].wire.unwrap();
    for record in records(id, 1, "d", 0) {
        catalogs.apply(page(record));
    }
    assert_eq!(catalogs.state(owner).unwrap().status, WatchStatus::Live);
}

#[test]
fn raw_catalog_commands_share_resource_budgets_and_reconnect_reissues_pinned_scope() {
    let mut catalogs = Catalogs::default();
    let mut resources = TrackResources::default();
    let mut native = native();
    let mut ids = IdGenerator::new();
    let generation = ids.generation();
    let owners = (0..8)
        .map(|_| open(&mut catalogs, &mut resources, "room"))
        .collect::<Vec<_>>();
    catalogs.reconcile(generation, &mut native).unwrap();
    for index in 0..12 {
        let label = format!("publication-{index}");
        native
            .stage(
                Resource::Publication {
                    kind: wire::TrackKind::Data,
                    track_id: label.clone(),
                },
                Some(wire::ResourceSpec {
                    settings: Some(wire::ResourceSettings {
                        enabled: Some(true),
                        receive: None,
                    }),
                    declaration: Some(wire::resource_spec::Declaration::Publication(
                        wire::PublicationSpec {
                            track_id: label,
                            kind: Some(wire::publication_spec::Kind::Data(wire::DataPublication {
                                capture_clock: None,
                                delivery: wire::DataDelivery::Latest as i32,
                                binding: Some(wire::TrackBinding {
                                    transport: Some(wire::track_binding::Transport::SctpDataV1(
                                        wire::SctpDataV1Parameters {
                                            stream_id: Some(index + 1),
                                            packet_format:
                                                pulsebeam_proto::data_endpoint::FABRIC_PACKET,
                                            channel_incarnation: u64::from(index + 1),
                                            rtp_ssrc: 3,
                                            delivery: wire::DataV1Delivery::Latest as i32,
                                        },
                                    )),
                                }),
                            })),
                        },
                    )),
                }),
            )
            .unwrap();
    }
    let bytes = native.next_frame().unwrap().unwrap();
    let batch = codec::decode_client(&bytes).unwrap();
    assert_eq!(batch.catalog_records.len(), 8);
    assert_eq!(batch.records.len(), 8);
    assert!(bytes.len() <= codec::MAX_FRAME_SIZE);
    let old_id = catalogs.watches[&owners[0]].wire.unwrap();
    catalogs.close(owners[0]).unwrap();
    let next = open(&mut catalogs, &mut resources, "room");
    catalogs.reconcile(generation, &mut native).unwrap();
    assert!(catalogs.watches[&next].wire.unwrap() > old_id);
    let failure = wire::CatalogServerRecord {
        response: Some(wire::catalog_server_record::Response::Error(
            wire::CatalogWatchError {
                watch_id: catalogs.watches[&next].wire.unwrap(),
                failure: Some(wire::Failure {
                    code: wire::FailureCode::PermissionDenied as i32,
                    diagnostic: "private detail".into(),
                }),
            },
        )),
    };
    let (_, failed) = catalogs.apply(failure).unwrap();
    assert_eq!(failed.status, WatchStatus::Failed);
    assert!(failed.page.is_none());
    assert_eq!(failed.error.unwrap().code, ErrorCode::PermissionDenied);
    assert!(catalogs.state(next).is_none());
    catalogs.disconnect();
    let mut replacement = self::native();
    catalogs
        .reconcile(ids.generation(), &mut replacement)
        .unwrap();
    let batch = codec::decode_client(&replacement.next_frame().unwrap().unwrap()).unwrap();
    assert!(batch.records.is_empty());
    assert_eq!(batch.catalog_records.len(), 7);
    assert!(batch.catalog_records.into_iter().all(|record| matches!(record.command, Some(wire::catalog_client_record::Command::Open(request)) if request.room == "room")));
}
