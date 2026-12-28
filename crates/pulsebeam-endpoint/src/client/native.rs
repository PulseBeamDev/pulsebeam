use pulsebeam_core::identity::TrackKind;
use pulsebeam_proto::state as wire;

pub mod association;
pub mod operation;
pub mod replay;
pub mod rtp;
use pulsebeam_app::{Component, SubscriptionSelector};
pub fn selector(
    spec: &pulsebeam_proto::state::SubscriptionSelectorSpec,
) -> Option<SubscriptionSelector> {
    fn parse<T>(value: Option<&str>) -> Option<Component<T>>
    where
        T: std::str::FromStr,
    {
        match value {
            Some(value) => value.parse().ok().map(Component::Literal),
            None => Some(Component::Any),
        }
    }
    Some(SubscriptionSelector {
        project: parse(spec.project_id.as_deref())?,
        room: parse(spec.room.as_deref())?,
        participant: parse(spec.participant_id.as_deref())?,
        kind: match spec.kind {
            Some(kind) => Component::Literal(track_kind(kind)?),
            None => Component::Any,
        },
        track: parse(spec.track_id.as_deref())?,
    })
}

pub fn track_kind(kind: i32) -> Option<TrackKind> {
    match wire::TrackKind::try_from(kind).ok()? {
        wire::TrackKind::Audio => Some(TrackKind::Audio),
        wire::TrackKind::Video => Some(TrackKind::Video),
        wire::TrackKind::Data => Some(TrackKind::Data),
        wire::TrackKind::Unspecified => None,
    }
}

pub fn failure(code: wire::FailureCode) -> wire::Failure {
    wire::Failure {
        code: code as i32,
        diagnostic: String::new(),
    }
}
