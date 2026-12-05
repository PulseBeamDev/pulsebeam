use std::num::NonZeroU32;

use pulsebeam_core::fabric::{Profile, wan::Window};
use pulsebeam_link::NodeRouteKey;

use crate::{
    control::{controller::ownership::ClaimRank, native::fixture::audio_track},
    entity::{ConnectionId, EndpointKey, ParticipantId, RoomId, TrackId, TrackKind},
    link::{
        routing::{
            CompiledPublisherSend,
            relay::{PeerRepairLookup, PublisherRepairLookup},
        },
        wan_host::SendFixture,
    },
    route::RoutePartition,
    route::publication::PublisherAnchor,
};
use pulsebeam_fabric::{
    media::fanout::{Emission, RepairFragment, RepairRequest},
    wan::relay::LiveNextHop,
};

use super::{fabric_data::*, *};

#[cfg(all(target_os = "linux", not(feature = "sim")))]
mod regional;

#[test]
fn local_claim_withdrawal_and_successor_publication_queue_bounded_image_refresh() {
    use crate::control::controller::ownership::observations::{EndpointFact, PublicationFact};

    let now = Instant::now();
    let mut refresh = WanRefresh::new(now);
    let endpoint = EndpointKey {
        room: ProjectRoomKey::fixture(RoomId::new("stage").unwrap()),
        participant: ParticipantId::new("owner").unwrap(),
    };
    let connection = |suffix| {
        ConnectionId::from_bytes([0, 0, 0, 0, 0, 0, 0x70, 0, 0x80, 0, 0, 0, 0, 0, 0, suffix])
    };
    let snapshot = |connection, publications| {
        let facts: Snapshot = Box::new([(
            endpoint,
            EndpointFact {
                claim: ClaimRank::root(connection),
                publications,
            },
        )]);
        LocalEndpoints::new(facts)
    };
    let send = |frame: Box<[u8]>| {
        assert!(matches!(
            transfer::Frame::decode(&frame),
            Some(transfer::Frame::WanImageChanged)
        ));
        true
    };
    let quiet = |_| panic!("unexpected ownership-image notification");

    // The canonical view still contains the predecessor until cutoff settles.
    assert!(!refresh.observe_local_endpoints(&snapshot(connection(1), Box::new([]))));
    assert!(!refresh.observe_local_endpoints(&snapshot(connection(1), Box::new([]))));
    refresh.flush_announcement(now, quiet);
    assert!(refresh.observe_local_endpoints(&LocalEndpoints::new(Box::new([]))));
    refresh.flush_announcement(now, send);
    refresh.flush_announcement(now, quiet);

    let successor = connection(2);
    assert!(!refresh.observe_local_endpoints(&snapshot(successor, Box::new([]))));
    let due = now + WAN_REFRESH_MIN_INTERVAL;
    refresh.flush_announcement(due, send);
    let publication = PublicationFact::from_track(&audio_track(crate::track::TrackMeta {
        room: endpoint.room,
        id: successor.fixture_publication(TrackKind::Audio, "microphone"),
        origin: endpoint.participant,
        connection_id: successor,
        track_id: Some(TrackId::new("microphone").unwrap()),
    }))
    .unwrap();
    let published = snapshot(successor, Box::new([publication]));
    assert!(!refresh.observe_local_endpoints(&published));
    let due = due + WAN_REFRESH_MIN_INTERVAL;
    refresh.flush_announcement(due - Duration::from_millis(1), quiet);
    refresh.flush_announcement(due, |frame| !send(frame));
    refresh.flush_announcement(due + transfer::RETRY, send);
    assert!(!refresh.observe_local_endpoints(&published));
    refresh.flush_announcement(due + REFRESH, quiet);
}

#[test]
fn lookup_accepts_reordered_fragments_but_keeps_replay_and_cancel_fences() {
    let now = Instant::now();
    let frame = |id, index| RepairFrame {
        scope: Scope {
            key: NodeRouteKey::from_bytes([0, 0, 0, 1]),
            source: NonZeroU64::MIN,
        },
        branch: NonZeroU64::MIN,
        request: RepairRequest {
            fragment: RepairFragment { unit_seq: 1, index },
            id: NonZeroU64::new(id).unwrap(),
        },
        action: RepairAction::Lookup,
    };
    let mut book = RepairLookups::default();
    let cancel = |frame| RepairFrame {
        action: RepairAction::Cancel,
        ..frame
    };
    assert_eq!(book.cancel(cancel(frame(3, 1)), now), None);
    let mut admitted = Vec::new();
    for lookup in [frame(4, 2), frame(2, 0)] {
        book.lookup(lookup, now, || {
            admitted.push(lookup.request.id.get());
            vec![oneshot::channel().1]
        });
    }
    assert_eq!(admitted, [4, 2]);
    for lookup in [frame(4, 2), frame(2, 2), frame(3, 1)] {
        book.lookup(lookup, now, || {
            panic!("duplicate or cancelled lookup staged")
        });
    }
    let high = 1 + u64::from(pulsebeam_proto::data_record::MAX_FRAGMENTS);
    assert_eq!(book.cancel(cancel(frame(high, 0)), now), None);
    book.lookup(frame(1, 0), now, || panic!("stale lookup staged"));
}

#[test]
fn ready_requires_an_announced_exact_single_use_location() {
    let now = Instant::now();
    let expires = now + MAX_REPAIR_LIFETIME;
    let ssrc = NonZeroU32::MIN;
    let window = Window::new(Profile::Data, 0, 0, ssrc, 0).unwrap();
    let (_fixture, peer, tx) = SendFixture::new(window, expires);
    let connection = ConnectionId::from_bytes([7; 16]);
    let scope = Scope {
        key: NodeRouteKey::from_bytes(ssrc.get().to_be_bytes()),
        source: NonZeroU64::MIN,
    };
    let lookup = RepairFrame {
        scope,
        branch: NonZeroU64::MIN,
        request: RepairRequest {
            fragment: RepairFragment {
                unit_seq: 3,
                index: 0,
            },
            id: NonZeroU64::MIN,
        },
        action: RepairAction::Lookup,
    };
    let cancel = RepairFrame {
        action: RepairAction::Cancel,
        ..lookup
    };
    let ready = |sequence| WanRepairReady {
        scope,
        branch: lookup.branch,
        request: lookup.request,
        sequence,
        window: window
            .repair_window(sequence, NonZeroU32::new(2).unwrap())
            .unwrap(),
    };
    let mut book = RepairLookups::default();
    let mut cancelled = RepairLookups::default();
    assert_eq!(cancelled.cancel(cancel, now), None);
    cancelled.lookup(lookup, now, || panic!("cancelled lookup cannot be staged"));
    let (result, receipt) = oneshot::channel();
    book.lookup(lookup, now, || vec![receipt]);
    assert!(
        result
            .send(Some(LocatedRepair {
                lookup: Box::new(PeerRepairLookup::Publisher(PublisherRepairLookup {
                    route: CompiledPublisherSend {
                        publisher: PublisherAnchor {
                            publication: connection.fixture_publication(TrackKind::Data, "repair"),
                            connection,
                            incarnation: scope.source,
                            emission: Emission::data(false),
                        },
                        shard: RoutePartition::new(0),
                        next: LiveNextHop {
                            peer,
                            key: scope.key
                        },
                        tx: tx.clone(),
                    },
                    request: lookup.request,
                    branch: lookup.branch,
                })),
                sequence: 1,
                expires,
            }))
            .is_ok()
    );
    let reject = |_| panic!("unannounced or mismatched location cannot hand off");
    book.ready_matching(ready(1), now, |_| true, reject);
    let mut replies = Vec::new();
    book.flush(now, |reply| {
        replies.push(reply);
        true
    });
    assert_eq!(
        replies,
        [RepairFrame {
            action: RepairAction::Located { sequence: 1 },
            ..lookup
        }]
    );
    let stale = RepairRequest {
        id: NonZeroU64::MAX,
        ..lookup.request
    };
    book.ready_matching(
        WanRepairReady {
            request: stale,
            ..ready(1)
        },
        now,
        |_| true,
        reject,
    );
    assert_eq!(
        book.cancel(
            RepairFrame {
                request: stale,
                ..cancel
            },
            now
        ),
        None
    );
    book.ready_matching(ready(2), now, |_| true, reject);
    book.ready_matching(ready(1), now, |_| false, reject);
    book.ready_matching(
        ready(1),
        now,
        |_| true,
        |located| {
            assert_eq!(located.sequence, 1);
            Some(tx.cutoff().id())
        },
    );
    book.ready_matching(ready(1), now, |_| true, reject);
    assert_eq!(book.cancel(cancel, now), Some(tx.cutoff().id()));
}
