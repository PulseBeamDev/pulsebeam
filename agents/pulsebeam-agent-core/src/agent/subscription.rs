use super::*;
use crate::ffi::{
    AudioSubscriptionState, DataPublicationState, DataSubscriptionState, EffectiveMediaFormat,
    ErrorInfo, PublicationAdmissionStatus, PublicationExecution, SubscriptionSourceStatus,
    VideoSubscriptionState,
};
use crate::webrtc_state::Resource;
use pulsebeam_proto::state as wire;

#[cfg(test)]
mod tests;

impl Agent {
    pub fn video_subscription_state(
        &self,
        owner: u64,
    ) -> Result<VideoSubscriptionState, AgentError> {
        let owner = crate::TrackOwner(owner);
        let (selector, configuration) = self
            .resources
            .video_view(owner)
            .ok_or(crate::TrackResourceError::Released)?;
        let intent_revision = self.resources.intent_revision(owner).unwrap_or(0);
        let receiver = ReceiverState::resolve(self, owner, selector, wire::TrackKind::Video);
        Ok(VideoSubscriptionState {
            observation_revision: 0,
            intent_revision,
            evaluated_revision: receiver.evaluated_revision,
            accepted_revision: receiver.accepted_revision,
            rejected_revision: receiver.rejected_revision,
            selector: selector.clone(),
            configuration: configuration.clone(),
            local_enabled: configuration.visible,
            closed: false,
            source_status: receiver.source_status,
            source_format: source_format(self, receiver.source_track_id.as_deref()),
            source_track_id: receiver.source_track_id,
            admission: receiver.admission,
            admission_pending: receiver.admission_pending,
            error: receiver.error,
            execution: receiver.execution,
            execution_error: receiver.execution_error,
        })
    }

    pub fn audio_subscription_state(
        &self,
        owner: u64,
    ) -> Result<AudioSubscriptionState, AgentError> {
        let owner = crate::TrackOwner(owner);
        let selector = self
            .resources
            .audio_view(owner)
            .ok_or(crate::TrackResourceError::Released)?;
        let intent_revision = self.resources.intent_revision(owner).unwrap_or(0);
        let receiver = ReceiverState::resolve(self, owner, selector, wire::TrackKind::Audio);
        Ok(AudioSubscriptionState {
            observation_revision: 0,
            intent_revision,
            evaluated_revision: receiver.evaluated_revision,
            accepted_revision: receiver.accepted_revision,
            rejected_revision: receiver.rejected_revision,
            selector: selector.clone(),
            local_enabled: true,
            closed: false,
            source_status: receiver.source_status,
            source_format: source_format(self, receiver.source_track_id.as_deref()),
            source_track_id: receiver.source_track_id,
            admission: receiver.admission,
            admission_pending: receiver.admission_pending,
            error: receiver.error,
            execution: receiver.execution,
            execution_error: receiver.execution_error,
        })
    }

    pub fn data_subscription_state(&self, owner: u64) -> Result<DataSubscriptionState, AgentError> {
        let owner = crate::TrackOwner(owner);
        if self.resources.has_data_set(owner) {
            return Ok(self.data_set_subscription_state(owner));
        }
        let (selector, requested_delivery, failure) = self
            .resources
            .data_receiver(owner)
            .ok_or(crate::TrackResourceError::Released)?;
        let intent_revision = self.resources.intent_revision(owner).unwrap_or(0);
        let receiver = ReceiverState::resolve(self, owner, &selector, wire::TrackKind::Data);
        let terminal_error = failure.and_then(receive_failure);
        let source_status = if receiver.source_status == SubscriptionSourceStatus::Pending
            && terminal_error.is_some()
        {
            SubscriptionSourceStatus::Rejected
        } else {
            receiver.source_status
        };
        Ok(DataSubscriptionState {
            observation_revision: 0,
            intent_revision,
            evaluated_revision: receiver.evaluated_revision,
            accepted_revision: receiver.accepted_revision,
            rejected_revision: receiver.rejected_revision,
            delivery: requested_delivery.or(receiver.hint),
            selector: Some(selector),
            local_enabled: true,
            closed: false,
            source_status,
            source_track_id: receiver.source_track_id,
            admission: receiver.admission,
            admission_pending: receiver.admission_pending,
            error: receiver.error,
            execution: receiver.execution,
            execution_error: receiver.execution_error,
            terminal_error,
        })
    }

    fn data_set_subscription_state(&self, owner: TrackOwner) -> DataSubscriptionState {
        let status = self.subscription_selector_state(owner);
        let terminal_error = self.resources.data_set_error(owner).cloned();
        let complete = status
            .as_ref()
            .is_some_and(|state| state.status == SelectorStatus::Complete);
        let installed = status.as_ref().is_some_and(|state| {
            self.authorized_session().is_some_and(|active| {
                state.matches.iter().any(|source| {
                    let resource = Resource::LogicalData(source.address());
                    active
                        .state
                        .evaluation(&resource)
                        .and_then(data_delivery)
                        .is_some()
                        && super::webrtc::logical_payload_ready(active, &resource)
                })
            })
        });
        DataSubscriptionState {
            observation_revision: 0,
            intent_revision: self.resources.intent_revision(owner).unwrap_or(0),
            evaluated_revision: 0,
            accepted_revision: None,
            rejected_revision: None,
            selector: None,
            delivery: None,
            local_enabled: true,
            closed: false,
            source_status: if terminal_error.is_some() {
                SubscriptionSourceStatus::Rejected
            } else if installed {
                SubscriptionSourceStatus::Available
            } else if complete {
                SubscriptionSourceStatus::Unavailable
            } else {
                SubscriptionSourceStatus::Pending
            },
            source_track_id: None,
            admission: if terminal_error.is_some() {
                PublicationAdmissionStatus::Rejected
            } else if complete {
                PublicationAdmissionStatus::Admitted
            } else {
                PublicationAdmissionStatus::Pending
            },
            admission_pending: !complete && terminal_error.is_none(),
            error: None,
            execution: if installed {
                PublicationExecution::Installed
            } else {
                PublicationExecution::Unavailable
            },
            execution_error: None,
            terminal_error,
        }
    }

    pub fn data_publication_state(&self, owner: u64) -> Result<DataPublicationState, AgentError> {
        let owner = crate::TrackOwner(owner);
        let (track_id, delivery) = self
            .resources
            .data_publication(owner)
            .ok_or(crate::TrackResourceError::Released)?;
        let intent_revision = self.resources.intent_revision(owner).unwrap_or(0);
        let revisions;
        let outcome;
        if self.transport == super::Transport::Native {
            use wire::control_result::Outcome;
            let result = self
                .active
                .as_ref()
                .filter(|active| !active.signaling_terminal)
                .and_then(|active| {
                    let super::Session::Native(native) = active else {
                        return None;
                    };
                    native.data_publications.get(&owner)
                });
            let revision = result.map_or(0, |result| result.revision);
            (revisions, outcome) = match result.map(|result| &result.outcome) {
                Some(Outcome::Live(_)) => (
                    (revision, Some(revision), None),
                    (
                        PublicationAdmissionStatus::Admitted,
                        false,
                        None,
                        PublicationExecution::Installed,
                        None,
                    ),
                ),
                Some(Outcome::Failure(failure) | Outcome::Gone(failure)) => (
                    (revision, None, Some(revision)),
                    (
                        PublicationAdmissionStatus::Rejected,
                        false,
                        Some(super::publication::publication_failure(failure)),
                        PublicationExecution::Unavailable,
                        None,
                    ),
                ),
                _ => (
                    (0, None, None),
                    (
                        PublicationAdmissionStatus::Pending,
                        true,
                        None,
                        PublicationExecution::Unavailable,
                        None,
                    ),
                ),
            };
        } else {
            let resource = Resource::Publication {
                kind: wire::TrackKind::Data,
                track_id: track_id.into(),
            };
            revisions = self.authorized_session().map_or((0, None, None), |active| {
                installed_revisions(active, &resource)
            });
            let admission = self.publication_admission(&resource);
            outcome = (
                admission.status,
                admission.evaluation_pending,
                admission.error,
                admission.execution,
                admission.execution_error,
            );
        }
        let (evaluated_revision, accepted_revision, rejected_revision) = revisions;
        let (admission, admission_pending, error, execution, execution_error) = outcome;
        Ok(DataPublicationState {
            observation_revision: 0,
            intent_revision,
            evaluated_revision,
            accepted_revision,
            rejected_revision,
            track_id: track_id.into(),
            delivery,
            local_enabled: true,
            closed: false,
            admission,
            admission_pending,
            error,
            execution,
            execution_error,
            send_error: self
                .resources
                .data_send_error(track_id, self.snapshot.join_revision)
                .cloned(),
        })
    }

    pub(super) fn terminal_receiver_failure(&self) -> Option<ErrorInfo> {
        self.snapshot()
            .terminal_failure
            .as_ref()
            .filter(|failure| {
                !matches!(
                    failure.class,
                    super::FailureClass::Unsupported | super::FailureClass::Initialization
                )
            })
            .map(ErrorInfo::from)
    }

    pub(super) fn authorized_session(&self) -> Option<&super::WebRtcSession> {
        self.active
            .as_ref()
            .and_then(super::Session::webrtc)
            .filter(|active| {
                !active.signaling_terminal
                    && !active.state.terminal()
                    && active
                        .state
                        .session()
                        .is_some_and(|session| session.authorization.is_some())
            })
    }
}

pub(super) fn permission_revoked(state: &wire::ConfirmedState) -> bool {
    matches!(state.value.as_ref(), Some(wire::confirmed_state::Value::Absent(absent))
        if absent.reason() == wire::AbsenceReason::PermissionRevoked)
}

struct ReceiverState {
    evaluated_revision: u64,
    accepted_revision: Option<u64>,
    rejected_revision: Option<u64>,
    source_status: SubscriptionSourceStatus,
    source_track_id: Option<String>,
    hint: Option<crate::DataDelivery>,
    admission: PublicationAdmissionStatus,
    admission_pending: bool,
    error: Option<ErrorInfo>,
    execution: PublicationExecution,
    execution_error: Option<ErrorInfo>,
}

impl ReceiverState {
    fn resolve(
        agent: &Agent,
        owner: TrackOwner,
        selector: &crate::TrackSelector,
        kind: wire::TrackKind,
    ) -> Self {
        let active = agent.authorized_session();
        let logical = active.and_then(|session| {
            super::webrtc::logical_resource(session, selector, kind).map(|key| (session, key))
        });
        let evaluation = logical.and_then(|(session, key)| session.state.evaluation(key));
        let confirmed = logical.and_then(|(session, key)| session.state.confirmed(key));
        let (source_status, source_track_id, error) = source_state(evaluation);
        let hint = evaluation.and_then(data_delivery);
        let rejected_revision = evaluation
            .filter(|state| state.rejection.is_some() || permission_revoked(state))
            .map(|state| state.evaluated_revision);
        let mut result = Self {
            evaluated_revision: evaluation
                .or(confirmed)
                .map_or(0, |state| state.evaluated_revision),
            accepted_revision: None,
            rejected_revision,
            source_status,
            source_track_id,
            hint,
            admission: PublicationAdmissionStatus::Pending,
            admission_pending: true,
            error,
            execution: PublicationExecution::Unavailable,
            execution_error: None,
        };
        let Some((session, resource)) = logical else {
            if active.is_none()
                && let Some(failure) = agent.terminal_receiver_failure()
            {
                result.admission_pending = false;
                result.execution = PublicationExecution::Failed;
                result.execution_error = Some(failure);
            }
            return result;
        };
        let Some((revision, state)) = confirmed.and_then(|value| {
            crate::webrtc_state::logical_state(value).map(|state| (value.evaluated_revision, state))
        }) else {
            if rejected_revision.is_some() {
                result.admission = PublicationAdmissionStatus::Rejected;
                result.admission_pending = false;
            }
            return result;
        };
        result.admission = PublicationAdmissionStatus::Admitted;
        result.accepted_revision = Some(revision);
        result.admission_pending = evaluation.is_none();
        result.execution_error = logical_execution_error(session, resource);
        // Logical admission discloses a source. Only its exact receiver proves execution.
        let installed = match resource {
            Resource::LogicalReception(_) => agent
                .exact_subscription_receiver(owner.0)
                .is_some_and(|target| {
                    Some(target.source.as_str()) == result.source_track_id.as_deref()
                }),
            Resource::LogicalData(_) => {
                (hint.is_some() || !agent.resources.is_inherited_data_reader(owner))
                    && super::webrtc::logical_payload_ready(session, resource)
            }
            _ => false,
        };
        result.execution = if result.execution_error.is_some() {
            PublicationExecution::Failed
        } else if installed {
            PublicationExecution::Installed
        } else if state
            .spec
            .as_ref()
            .and_then(|spec| spec.settings.as_ref())
            .is_some_and(|settings| settings.enabled == Some(false))
        {
            PublicationExecution::Disabled
        } else {
            PublicationExecution::Unavailable
        };
        result
    }
}

fn installed_revisions(
    active: &super::WebRtcSession,
    resource: &Resource,
) -> (u64, Option<u64>, Option<u64>) {
    let confirmed = active.state.confirmed(resource);
    let evaluation = active.state.evaluation(resource);
    let accepted = confirmed.filter(|state| {
        matches!(
            state.value.as_ref(),
            Some(wire::confirmed_state::Value::Owned(_))
        )
    });
    let rejected =
        evaluation.filter(|state| state.rejection.is_some() || permission_revoked(state));
    (
        evaluation
            .or(confirmed)
            .map_or(0, |state| state.evaluated_revision),
        accepted.map(|state| state.evaluated_revision),
        rejected.map(|state| state.evaluated_revision),
    )
}

fn source_format(agent: &Agent, publication_id: Option<&str>) -> Option<EffectiveMediaFormat> {
    let track = agent.authorized_session()?.state.source(publication_id?)?;
    EffectiveMediaFormat::from_track(track)
}

fn data_delivery(evaluation: &wire::ConfirmedState) -> Option<crate::DataDelivery> {
    let value = evaluation.value.as_ref()?;
    let wire::confirmed_state::Value::LogicalSubscription(logical) = value else {
        return None;
    };
    let wire::track::Kind::Data(data) = logical.source.as_ref()?.kind.as_ref()? else {
        return None;
    };
    data.topic_delivery
        .and_then(crate::DataDelivery::from_delivery)
}

fn source_state(
    evaluation: Option<&wire::ConfirmedState>,
) -> (SubscriptionSourceStatus, Option<String>, Option<ErrorInfo>) {
    let Some(evaluation) = evaluation else {
        return (SubscriptionSourceStatus::Pending, None, None);
    };
    if let Some(failure) = evaluation.rejection.as_ref() {
        return (
            SubscriptionSourceStatus::Rejected,
            None,
            Some(super::publication::publication_failure(failure)),
        );
    }
    match evaluation.value.as_ref() {
        Some(wire::confirmed_state::Value::LogicalSubscription(state)) => {
            state.source.as_ref().map_or(
                (SubscriptionSourceStatus::Unavailable, None, None),
                |source| {
                    (
                        SubscriptionSourceStatus::Available,
                        Some(source.publication_id.clone()),
                        None,
                    )
                },
            )
        }
        Some(wire::confirmed_state::Value::Absent(absent)) => {
            if absent.reason() == wire::AbsenceReason::PermissionRevoked {
                (
                    SubscriptionSourceStatus::Rejected,
                    None,
                    Some(ErrorInfo::new(
                        crate::ffi::ErrorCode::PermissionDenied,
                        "Source subscription permission was revoked",
                    )),
                )
            } else {
                (SubscriptionSourceStatus::Unavailable, None, None)
            }
        }
        _ => (SubscriptionSourceStatus::Unavailable, None, None),
    }
}

fn logical_execution_error(
    active: &super::WebRtcSession,
    resource: &Resource,
) -> Option<ErrorInfo> {
    if let Some(error) = super::webrtc::receiver_preparation_error(active, resource) {
        return Some(error.clone());
    }
    let evaluation = match resource {
        Resource::LogicalData(_) => {
            let physical = super::webrtc::logical_payload(active, resource)?;
            active.state.evaluation(&physical.resource)?
        }
        Resource::LogicalReception(slot) => {
            let (_, lookup) = active.state.logical_offer(resource)?;
            let receiver = Resource::Reception(slot.clone());
            let spec = active.state.target_spec(&receiver)?;
            let Some(wire::resource_spec::Declaration::Subscription(subscription)) =
                &spec.declaration
            else {
                return None;
            };
            if subscription.publication_id != lookup.source.as_ref()?.publication_id {
                return None;
            }
            active.state.evaluation(&receiver)?
        }
        _ => return None,
    };
    let failure = match &evaluation.value {
        Some(wire::confirmed_state::Value::Owned(live)) => live.execution_failure.as_ref(),
        _ => evaluation.rejection.as_ref(),
    };
    failure.map(super::publication::publication_failure)
}

pub(super) fn collection_receiver_error(
    agent: &Agent,
    source: &super::SelectorMatch,
) -> Option<ErrorInfo> {
    let active = agent.authorized_session()?;
    let kind = match source.kind {
        super::SelectorTrackKind::Audio => wire::TrackKind::Audio,
        super::SelectorTrackKind::Video => wire::TrackKind::Video,
        super::SelectorTrackKind::Data => return None,
    };
    let resource = super::webrtc::logical_resource(active, &source.address(), kind)?;
    logical_execution_error(active, resource)
}

impl From<wire::ExecutionStatus> for PublicationExecution {
    fn from(status: wire::ExecutionStatus) -> Self {
        match status {
            wire::ExecutionStatus::Disabled => PublicationExecution::Disabled,
            wire::ExecutionStatus::Installed => PublicationExecution::Installed,
            wire::ExecutionStatus::Failed => PublicationExecution::Failed,
            wire::ExecutionStatus::WaitingForSource | wire::ExecutionStatus::Unspecified => {
                PublicationExecution::Unavailable
            }
        }
    }
}

fn receive_failure(failure: &crate::TrackResourceError) -> Option<ErrorInfo> {
    match failure {
        crate::TrackResourceError::ReceiveFailed(error) => Some(error.clone()),
        crate::TrackResourceError::ReceiveOverflow => Some(ErrorInfo::new(
            crate::ffi::ErrorCode::CapacityExceeded,
            "Data receive buffer capacity was exceeded",
        )),
        _ => None,
    }
}
