use super::{NativeSession, wire};
use crate::{
    entity::{ConnectionId, ProjectId, PublicationId},
    log::subscription_event,
};

impl NativeSession {
    pub(in crate::control) fn identify(&mut self, project: ProjectId, connection: ConnectionId) {
        self.connection_identity = Some((project, connection));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Bound(PublicationId),
    Waiting(&'static str),
}

fn phase(value: &wire::ConfirmedState, spec: &wire::SubscriptionSpec) -> Option<Phase> {
    let wire::confirmed_state::Value::Owned(live) = value.value.as_ref()? else {
        return None;
    };
    match live.execution() {
        wire::ExecutionStatus::Installed => Some(Phase::Bound(spec.publication_id.parse().ok()?)),
        wire::ExecutionStatus::WaitingForSource => Some(Phase::Waiting("source_unavailable")),
        wire::ExecutionStatus::Disabled => Some(Phase::Waiting("disabled")),
        _ => None,
    }
}

pub(super) fn subscription_changed(
    context: (ProjectId, ConnectionId),
    owned: u64,
    row: &super::Row,
    next: &wire::ConfirmedState,
) {
    let Some(spec) = row.subscription() else {
        return;
    };
    let Some(kind) = super::super::track_kind(spec.kind) else {
        return;
    };
    let previous = phase(&row.value, spec);
    let current = phase(next, spec);
    if current == previous {
        return;
    }
    let Some(phase) = current else {
        if let (Some(_), Some(wire::confirmed_state::Value::Absent(absent))) =
            (previous, &next.value)
        {
            let reason = match absent.reason() {
                wire::AbsenceReason::Removed => "removed",
                wire::AbsenceReason::SourceEnded => "source_ended",
                wire::AbsenceReason::PermissionRevoked => "permission_revoked",
                _ => "gone",
            };
            subscription_event(
                context,
                owned,
                kind,
                "subscription_retired",
                None,
                Some(reason),
            );
        }
        return;
    };
    if previous.is_none() {
        subscription_event(context, owned, kind, "subscription_admitted", None, None);
    }
    match phase {
        Phase::Bound(publication) => {
            let event = if matches!(previous, Some(Phase::Bound(_))) {
                "subscription_replaced"
            } else {
                "subscription_bound"
            };
            subscription_event(context, owned, kind, event, Some(publication), None);
        }
        Phase::Waiting(reason) => {
            subscription_event(
                context,
                owned,
                kind,
                "subscription_waiting",
                None,
                Some(reason),
            );
        }
    }
}
