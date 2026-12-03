use super::core::{ControllerCore, RoomPartitionPlacement};
use crate::{
    entity::{EndpointKey, ParticipantId, ProjectRoomKey},
    id::ShardId,
};

/// Select the existing application partition adapter, not a runtime worker.
pub(super) fn admit(
    core: &ControllerCore,
    room: &ProjectRoomKey,
    participant: &ParticipantId,
    shards: usize,
) -> Option<(usize, ShardId)> {
    let (slot, mode) = core.next_room_partition(room, participant);
    if let Some(current) = core.registry.get_endpoint(EndpointKey {
        room: *room,
        participant: *participant,
    }) {
        return Some((slot, current.shard_id));
    }
    if let Some(owner) = core
        .registry
        .get_room_shard(room)
        .and_then(|room| room.partition_owner(slot))
    {
        return Some((slot, owner));
    }
    if mode == RoomPartitionPlacement::RoundRobin {
        return Some((slot, ShardId::new(slot.checked_rem(shards)?)));
    }
    admit_without_partition(core, shards).map(|shard| (slot, shard))
}

pub(super) fn admit_without_partition(core: &ControllerCore, shards: usize) -> Option<ShardId> {
    let mut counts = vec![0usize; shards];
    for connection in core.registry.connections() {
        if let Some(count) = counts.get_mut(connection.shard_id.index()) {
            *count = count.saturating_add(1);
        }
    }
    counts
        .into_iter()
        .enumerate()
        .min_by_key(|&(_, count)| count)
        .map(|(index, _)| ShardId::new(index))
}

#[cfg(test)]
mod tests;
