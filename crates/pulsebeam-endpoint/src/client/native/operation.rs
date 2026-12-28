//! Decode declarations into typed operations without granting access.
use super::{track_kind, wire};
use pulsebeam_app::{Address, policy::Operation};
use pulsebeam_core::identity::{ParticipantId, RoomId, TrackId, TrackKind};

pub fn intent(spec: &wire::ResourceSpec) -> Option<Operation> {
    use wire::resource_spec::Declaration;
    match spec.declaration.as_ref()? {
        Declaration::Publication(spec) => publication(spec),
        Declaration::Subscription(spec) => Some(Operation::AwaitSource {
            room: RoomId::new(&spec.source_room).ok()?,
            kind: track_kind(spec.kind)?,
        }),
        _ => None,
    }
}

pub fn publication(spec: &wire::PublicationSpec) -> Option<Operation> {
    use wire::publication_spec::Kind;
    let kind = match spec.kind.as_ref()? {
        Kind::Audio(_) => TrackKind::Audio,
        Kind::Video(_) => TrackKind::Video,
        Kind::Data(_) => TrackKind::Data,
    };
    Some(Operation::Publish {
        kind,
        track: TrackId::new(&spec.track_id).ok()?,
    })
}

pub fn lookup(source: &wire::LogicalSourceAddress) -> Option<Operation> {
    Some(Operation::Subscribe(Address {
        room: RoomId::new(&source.room).ok()?,
        participant: ParticipantId::new(&source.participant_id).ok()?,
        track: TrackId::new(&source.track_id).ok()?,
        kind: track_kind(source.kind)?,
    }))
}

pub fn subscription(
    room: &str,
    participant: &wire::Participant,
    track: &wire::Track,
) -> Option<Operation> {
    use wire::track::Kind;
    if track.room_id != room
        || participant.room_id != room
        || participant.participant_id != track.participant_id
    {
        return None;
    }
    let kind = match track.kind.as_ref()? {
        Kind::Audio(_) => TrackKind::Audio,
        Kind::Video(_) => TrackKind::Video,
        Kind::Data(_) => TrackKind::Data,
    };
    Some(Operation::Subscribe(Address {
        room: RoomId::new(room).ok()?,
        participant: ParticipantId::new(&participant.participant_id).ok()?,
        track: TrackId::new(&track.track_id).ok()?,
        kind,
    }))
}
