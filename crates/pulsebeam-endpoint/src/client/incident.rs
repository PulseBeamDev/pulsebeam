use pulsebeam_core::identity::{ConnectionId, ProjectId, PublicationId, TrackKind};
pub const INCIDENT: &str = "pulsebeam::incident";
pub fn subscription_event(
    (project, connection): (ProjectId, ConnectionId),
    owned: u64,
    kind: TrackKind,
    event: &'static str,
    publication: Option<PublicationId>,
    reason: Option<&'static str>,
) {
    tracing::info!(target: INCIDENT, event, %project, conn = %connection, owned, kind = kind_code(kind),
        "pub" = publication.as_ref().map(tracing::field::display), reason);
}
pub const fn kind_code(kind: TrackKind) -> &'static str {
    match kind {
        TrackKind::Audio => "audio",
        TrackKind::Video => "video",
        TrackKind::Data => "data",
    }
}
