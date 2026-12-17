//! Short, authenticated viewer-edge assertions on the direct ownership lane.

use std::time::{Duration, SystemTime};

use pulsebeam_runtime::time::Instant;
use serde::{Deserialize, Serialize};

use crate::{
    control::controller::{ControllerActor, native_service::DirectInterestCursor},
    entity::{ConnectionId, ProjectId, ProjectRoomKey, PublicationKey, RoomId},
};

const TAG: &[u8] = &[1, 0x17, 0];
pub(in crate::control::controller) const TTL: Duration = Duration::from_secs(3);
pub(in crate::control::controller) const BATCH: usize = 3;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::control::controller) struct Assertion {
    project: ProjectId,
    room: RoomId,
    publication: PublicationKey,
    connection: ConnectionId,
    expires_ms: u64,
}

pub(in crate::control::controller) fn millis(wall: SystemTime) -> Option<u64> {
    wall.duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

impl Assertion {
    pub(in crate::control::controller) fn for_track(
        actor: &ControllerActor,
        track: &crate::track::Track,
        wall: SystemTime,
        limit_ms: u64,
        cursor: &mut Option<DirectInterestCursor>,
        remaining: &mut usize,
    ) -> Option<Self> {
        let source = track.meta();
        Some(Self {
            project: source.room.project,
            room: source.room.room,
            publication: source.id,
            connection: source.connection_id,
            expires_ms: actor
                .direct_media_interest_expiry(track, wall, limit_ms, cursor, remaining)?,
        })
    }

    pub(in crate::control::controller) fn renew(
        self,
        actor: &ControllerActor,
        now: Instant,
        wall_ms: u64,
    ) {
        let ttl = Duration::from_millis(self.expires_ms.saturating_sub(wall_ms));
        if !ttl.is_zero()
            && ttl <= TTL
            && let Some(expires) = now.checked_add(ttl)
            && let Some(publisher) = actor.lifecycle.network_publisher(
                ProjectRoomKey {
                    project: self.project,
                    room: self.room,
                },
                self.publication,
                &actor.core.registry,
            )
            && publisher.anchor.connection == self.connection
        {
            publisher.renew(expires);
        }
    }
}

pub(in crate::control::controller) fn encode(assertions: &[Assertion]) -> Option<Box<[u8]>> {
    if assertions.is_empty() || assertions.len() > BATCH {
        return None;
    }
    let mut bytes = TAG.to_vec();
    serde_json::to_writer(&mut bytes, assertions).ok()?;
    (bytes.len() <= pulsebeam_link::CONTROL_FRAME_BYTES).then(|| bytes.into_boxed_slice())
}

pub(in crate::control::controller) fn decode(bytes: &[u8]) -> Option<Vec<Assertion>> {
    if bytes.len() > pulsebeam_link::CONTROL_FRAME_BYTES {
        return None;
    }
    let assertions: Vec<Assertion> = serde_json::from_slice(bytes.strip_prefix(TAG)?).ok()?;
    (!assertions.is_empty() && assertions.len() <= BATCH).then_some(assertions)
}
