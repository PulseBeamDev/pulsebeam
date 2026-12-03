#![allow(clippy::unwrap_used)]

use super::*;
use crate::{
    control::controller::SignalingProtocol,
    entity::{ConnectionId, RoomId},
};
use pulsebeam_runtime::time::Instant;

fn room_id(name: &str) -> RoomId {
    RoomId::new(name).unwrap()
}

fn commit(
    core: &mut ControllerCore,
    room: RoomId,
    participant: ParticipantId,
    slot: usize,
    shard: ShardId,
) {
    let transport = core.reserve_transport(shard, Instant::now());
    core.registry
        .commit_candidate(
            participant,
            ProjectRoomKey::fixture(room),
            shard,
            slot,
            transport,
            ConnectionId::new(),
            SignalingProtocol::State,
        )
        .unwrap();
}

fn admit_room(
    core: &ControllerCore,
    room: &RoomId,
    participant: &ParticipantId,
    shards: usize,
) -> Option<(usize, ShardId)> {
    admit(core, &ProjectRoomKey::fixture(*room), participant, shards)
}

#[test]
fn admission_uses_the_registry_preserves_bindings_and_reuses_empty_partitions() {
    let mut core = ControllerCore::with_shards(4, 2, RoomPartitionPlacement::Balanced);
    let room = room_id("placement");
    let mut participants = Vec::new();
    for index in 0..8 {
        let participant = crate::entity::fixture_participant_id();
        let (slot, shard) = admit_room(&core, &room, &participant, 4).unwrap();
        assert_eq!((slot, shard.index()), (index / 2, index / 2));
        commit(&mut core, room, participant, slot, shard);
        participants.push(participant);
    }
    assert_eq!(
        admit_room(&core, &room, &participants[0], 4),
        Some((0, ShardId::new(0)))
    );
    for participant in &participants[..2] {
        core.registry.remove_participant(participant);
    }
    for _ in 0..4 {
        core.registry.add_participant(
            crate::entity::fixture_participant_id(),
            room_id("other"),
            ShardId::new(0),
            None,
        );
    }
    assert_eq!(
        admit_room(&core, &room, &crate::entity::fixture_participant_id(), 4),
        Some((0, ShardId::new(1)))
    );
}

#[test]
fn uncommitted_admission_leaves_no_reservation_and_explicit_round_robin_is_preserved() {
    let mut core = ControllerCore::with_shards(3, 1, RoomPartitionPlacement::RoundRobin);
    let room = room_id("explicit");
    let first = admit_room(&core, &room, &crate::entity::fixture_participant_id(), 3);
    assert_eq!(
        first,
        admit_room(&core, &room, &crate::entity::fixture_participant_id(), 3)
    );
    assert_eq!(core.registry.connections().count(), 0);
    for index in 0..7 {
        let participant = crate::entity::fixture_participant_id();
        let (slot, shard) = admit_room(&core, &room, &participant, 3).unwrap();
        assert_eq!((slot, shard.index()), (index, index % 3));
        commit(&mut core, room, participant, slot, shard);
    }
    assert!(admit_room(&core, &room, &crate::entity::fixture_participant_id(), 0).is_none());
}
