use core::time::Duration;

use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
use pulsebeam_proto::{
    native_lite::{Direction, WebResourceBootstrap},
    state::{
        control_intent::Action,
        control_result::Outcome,
        datagram::{MAX_CONTROL_BYTES, is_web_resource_key},
        resource_request::Attachment,
        resource_spec::Declaration,
    },
};

use super::*;
use crate::lite_control::{LiteControl, Update};

pub(super) struct WebResources {
    generation: u64,
    bootstrap: WebResourceBootstrap,
    control: LiteControl,
    sequence: u16,
}

fn intent(
    bootstrap: &WebResourceBootstrap,
    spec: &wire::ResourceSpec,
    binding_id: Option<u64>,
) -> Result<(Action, Option<Attachment>), SignalingError> {
    use wire::{publication_spec::Kind, track_binding::Transport};
    let invalid = SignalingError::Invalid("media does not match an applied Web profile");
    let (binding, direction) = match spec.declaration.as_ref() {
        Some(Declaration::Publication(publication)) => {
            let binding = match publication.kind.as_ref() {
                Some(Kind::Audio(value)) => value.binding.as_ref(),
                Some(Kind::Video(value)) => value.binding.as_ref(),
                _ => return Err(invalid),
            };
            (binding, Direction::ClientToEdge)
        }
        Some(Declaration::Subscription(subscription)) => {
            (subscription.binding.as_ref(), Direction::EdgeToClient)
        }
        _ => return Err(invalid),
    };
    let Some(Transport::Rtp(parameters)) = binding.and_then(|binding| binding.transport.as_ref())
    else {
        return Err(invalid);
    };
    let profile = bootstrap
        .select_media(direction, parameters)
        .map_err(|_| invalid.clone())?;
    let attachment = if binding_id.is_none() {
        Some(Attachment::Web(
            wire::WebRtpInstance::try_from(parameters).map_err(|_| invalid.clone())?,
        ))
    } else {
        None
    };
    let action = match spec.declaration.as_ref() {
        Some(Declaration::Publication(publication)) => {
            Action::Publication(wire::ControlPublication {
                name: publication.track_id.clone(),
                profile_id: profile.id,
                settings: spec.settings,
                binding_id,
                data_delivery: None,
            })
        }
        Some(Declaration::Subscription(subscription)) => {
            Action::Subscription(wire::ControlSubscription {
                room: subscription.source_room.clone(),
                publication_id: subscription.publication_id.clone(),
                profile_id: profile.id,
                settings: spec.settings,
                binding_id,
            })
        }
        _ => return Err(invalid),
    };
    Ok((action, attachment))
}

impl NativeState {
    pub(crate) fn catalog_control(&self) -> Option<&LiteControl> {
        self.web
            .as_ref()
            .map(|web| &web.control)
            .or(self.quic_catalog.as_ref())
    }

    pub(crate) fn catalog_control_mut(&mut self) -> Option<&mut LiteControl> {
        self.web
            .as_mut()
            .map(|web| &mut web.control)
            .or(self.quic_catalog.as_mut())
    }

    pub(crate) fn enable_quic_catalog(
        &mut self,
        generation: u64,
        now: Duration,
    ) -> Result<(), SignalingError> {
        let mut control = LiteControl::default();
        control
            .connect_shared(
                generation,
                core::num::NonZeroU64::new(generation).ok_or(SignalingError::Encode)?,
                MAX_CONTROL_BYTES,
                None,
                now,
            )
            .map_err(|_| SignalingError::Encode)?;
        self.quic_catalog = Some(control);
        Ok(())
    }

    pub(crate) fn poll_quic_catalog(
        &mut self,
        now: Duration,
    ) -> Result<Option<Vec<u8>>, SignalingError> {
        let Some(control) = &mut self.quic_catalog else {
            return Ok(None);
        };
        if self.terminal {
            return Ok(None);
        }
        control
            .poll(now)
            .map(|offer| offer.map(|offer| offer.payload))
            .map_err(|_| SignalingError::Encode)
    }

    pub(crate) fn receive_quic_catalog(
        &mut self,
        generation: u64,
        bytes: &[u8],
        now: Duration,
    ) -> Option<Change> {
        let Some(Update::Catalog { room, problem }) =
            self.quic_catalog.as_mut()?.receive(generation, bytes, now)
        else {
            return None;
        };
        Some(Change::CatalogPage { room, problem })
    }

    pub(crate) fn enable_web(
        &mut self,
        generation: u64,
        bootstrap: WebResourceBootstrap,
        now: Duration,
    ) -> Result<(), SignalingError> {
        let mut control = LiteControl::web();
        control
            .connect_shared(
                generation,
                bootstrap.generation,
                MAX_CONTROL_BYTES,
                None,
                now,
            )
            .map_err(|_| SignalingError::Invalid("invalid Web resource generation"))?;
        self.web = Some(WebResources {
            generation,
            bootstrap,
            control,
            sequence: 0,
        });
        Ok(())
    }

    pub(super) fn uses_web_resource(&self, resource: &Resource) -> bool {
        self.web.is_some()
            && matches!(
                resource,
                Resource::Publication {
                    kind: wire::TrackKind::Audio | wire::TrackKind::Video,
                    ..
                } | Resource::Reception(_)
            )
    }

    pub(super) fn check_web_spec(
        &self,
        resource: &Resource,
        spec: &wire::ResourceSpec,
    ) -> Result<bool, SignalingError> {
        if let Some(web) = &self.web
            && self.uses_web_resource(resource)
        {
            intent(&web.bootstrap, spec, None)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(crate) fn control_deadline(&self) -> Option<Duration> {
        self.catalog_control()?.next_deadline()
    }

    pub(crate) fn poll_web(&mut self, now: Duration) -> Result<Option<Vec<u8>>, SignalingError> {
        if self.web.is_none() || self.terminal {
            return Ok(None);
        }
        // Retirements are independent of ordered state and take precedence over new work.
        for _ in 0..codec::MAX_RECORDS {
            let retirement = self
                .retiring
                .range((wire::datagram::WEB_RESOURCE_KEY_BIT + 1)..)
                .next()
                .copied();
            let candidate = if let Some(reference) = retirement {
                self.owned
                    .get(&reference)
                    .map(|owned| (owned.resource.clone(), Some(reference), None))
            } else {
                self.dirty
                    .iter()
                    .filter(|resource| self.uses_web_resource(resource))
                    .find_map(|resource| {
                        let target = self.targets.get(resource)?;
                        if target.blocked.is_some()
                            || target.waiting_for.is_some()
                            || target
                                .reference
                                .and_then(|reference| self.owned.get(&reference))
                                .is_some_and(|owned| {
                                    owned.awaiting_evaluation()
                                        && !matches!(
                                            owned
                                                .confirmed
                                                .as_ref()
                                                .and_then(|state| state.value.as_ref()),
                                            Some(wire::confirmed_state::Value::Owned(_))
                                        )
                                })
                        {
                            return None;
                        }
                        Some((
                            resource.clone(),
                            target.reference,
                            Some(target.spec.clone()),
                        ))
                    })
            };
            let Some((resource, previous, spec)) = candidate else {
                break;
            };
            let revision = self.next_revision()?;
            let web = self
                .web
                .as_mut()
                .ok_or(SignalingError::Invalid("missing Web resources"))?;
            let reference = if let Some(reference) = previous {
                reference
            } else {
                web.control
                    .open_resource()
                    .map_err(|_| SignalingError::Invalid("Web resource capacity"))?
            };
            if let Some(spec) = &spec {
                let (action, attachment) = intent(&web.bootstrap, spec, previous)?;
                web.control
                    .submit_shared(
                        web.generation,
                        wire::ControlIntent {
                            resource: reference,
                            revision,
                            action: Some(action),
                        },
                        attachment,
                        now,
                    )
                    .map_err(|_| SignalingError::Encode)?;
            } else {
                web.control
                    .retire_resource(reference, revision, now)
                    .map_err(|_| SignalingError::Encode)?;
            }
            self.mark_desired_sent(reference, revision, &resource, spec, retirement.is_some())?;
        }
        let web = self
            .web
            .as_mut()
            .ok_or(SignalingError::Invalid("missing Web resources"))?;
        let Some(output) = web.control.poll(now).map_err(|_| SignalingError::Encode)? else {
            return Ok(None);
        };
        let sequence = web.sequence;
        web.sequence = sequence.wrapping_add(1);
        let packet = SctpResourceRtp::new(ResourceSender::Client, MAX_CONTROL_BYTES)
            .and_then(|profile| profile.packet(sequence, 0, &output.payload))
            .ok_or(SignalingError::Encode)?;
        Ok(Some(packet))
    }

    pub(crate) fn receive_web(
        &mut self,
        packet: &[u8],
        now: Duration,
    ) -> Result<Vec<Change>, SignalingError> {
        let Some(web) = &mut self.web else {
            return Ok(Vec::new());
        };
        let Some(payload) = SctpResourceRtp::new(ResourceSender::Edge, MAX_CONTROL_BYTES)
            .and_then(|profile| profile.payload(packet))
        else {
            return Ok(Vec::new());
        };
        let (reference, revision, outcome) = match web.control.receive(web.generation, payload, now)
        {
            Some(Update::Resource(result)) => (result.resource, result.revision, result.outcome),
            Some(Update::ResourceRefused(refusal)) => (
                refusal.resource,
                refusal.revision,
                Some(Outcome::Failure(wire::Failure {
                    code: if refusal.reason() == wire::resource_refusal::Reason::Capacity {
                        wire::FailureCode::CapacityExceeded.into()
                    } else {
                        wire::FailureCode::InvalidConfiguration.into()
                    },
                    diagnostic: String::new(),
                })),
            ),
            Some(Update::Catalog { room, problem }) => {
                return Ok(alloc::vec![Change::CatalogPage { room, problem }]);
            }
            _ => return Ok(Vec::new()),
        };
        let Some(owned) = self
            .owned
            .get(&reference)
            .filter(|owned| is_web_resource_key(reference) && owned.sent_revision == revision)
        else {
            return Ok(Vec::new());
        };
        use wire::confirmed_state::Value;
        let mut rejection = None;
        let value = match outcome {
            Some(Outcome::Live(live)) if live.binding_id == reference && !owned.retiring => {
                let track = live
                    .track
                    .ok_or(SignalingError::Invalid("missing media metadata"))?;
                if let Some(Declaration::Subscription(subscription)) =
                    owned.sent.declaration.as_ref()
                    && (subscription.publication_id != track.publication_id
                        || subscription.source_room != track.room_id)
                {
                    return Err(SignalingError::Invalid("unexpected media source"));
                }
                let participant = wire::Participant {
                    participant_id: track.participant_id.clone(),
                    room_id: track.room_id.clone(),
                };
                let enabled = owned
                    .sent
                    .settings
                    .as_ref()
                    .and_then(|settings| settings.enabled)
                    .unwrap_or(true);
                Some(Value::Owned(Box::new(wire::LiveResource {
                    spec: Some(owned.sent.clone()),
                    participant: Some(participant),
                    track: Some(track),
                    execution: if enabled {
                        wire::ExecutionStatus::Installed
                    } else {
                        wire::ExecutionStatus::Disabled
                    }
                    .into(),
                    activity: live.activity,
                    ..Default::default()
                })))
            }
            Some(Outcome::Retired(_)) => Some(Value::Absent(wire::AbsentState {
                reason: wire::AbsenceReason::Removed.into(),
            })),
            Some(Outcome::Gone(failure)) => {
                web.control.forget_gone(reference);
                let reason = if failure.code() == wire::FailureCode::PermissionDenied {
                    wire::AbsenceReason::PermissionRevoked
                } else {
                    wire::AbsenceReason::SourceEnded
                };
                rejection = Some(failure);
                Some(Value::Absent(wire::AbsentState {
                    reason: reason.into(),
                }))
            }
            Some(Outcome::Failure(failure)) => {
                rejection = Some(failure);
                owned
                    .confirmed
                    .as_ref()
                    .and_then(|state| state.value.clone())
            }
            _ => return Ok(Vec::new()),
        };
        Ok(self
            .apply_owned(
                reference,
                wire::ConfirmedState {
                    evaluated_revision: revision,
                    value,
                    rejection,
                },
            )?
            .into_iter()
            .collect())
    }
}
