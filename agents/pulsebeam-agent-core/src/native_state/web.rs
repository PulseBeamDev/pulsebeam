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
use crate::resource_control::{ResourceControl, TrackIntent, Update, refusal_failure};

mod lookup;
mod selectors;

const MAX_UPDATES_PER_TURN: usize = 16;

pub(super) struct WebResources {
    generation: u64,
    bootstrap: WebResourceBootstrap,
    control: ResourceControl,
    sequence: u16,
    lookup_work_pending: bool,
}

fn intent(
    bootstrap: &WebResourceBootstrap,
    spec: &wire::ResourceSpec,
    binding_id: Option<u64>,
) -> Result<(Action, Option<Attachment>), SignalingError> {
    use wire::{publication_spec::Kind, track_binding::Transport};
    let invalid = SignalingError::Invalid("resource does not match an applied Web profile");
    if let Some(Declaration::SubscriptionSelector(selector)) = &spec.declaration {
        return Ok((
            Action::Selector(wire::ControlSelector {
                spec: Some(selector.clone()),
                enabled: spec.settings.as_ref().and_then(|settings| settings.enabled),
            }),
            None,
        ));
    }
    let (target, binding, data, opaque) = match spec.declaration.as_ref() {
        Some(Declaration::Publication(publication)) => {
            let (binding, opaque) = match publication.kind.as_ref() {
                Some(Kind::Audio(value)) => (value.binding.as_ref(), None),
                Some(Kind::Video(value)) => (value.binding.as_ref(), None),
                Some(Kind::Data(value)) => (value.binding.as_ref(), value.opaque),
                _ => return Err(invalid),
            };
            (
                TrackIntent::Publish(publication.track_id.clone()),
                binding,
                opaque.is_some(),
                opaque,
            )
        }
        Some(Declaration::Subscription(subscription)) => (
            TrackIntent::Subscribe {
                room: subscription.source_room.clone(),
                publication_id: subscription.publication_id.clone(),
            },
            subscription.binding.as_ref(),
            subscription.kind() == wire::TrackKind::Data,
            None,
        ),
        _ => return Err(invalid),
    };
    let direction = target.direction();
    let (profile, attachment, opaque) = match binding.and_then(|binding| binding.transport.as_ref())
    {
        Some(Transport::Rtp(parameters)) if !data => {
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
            (profile.id, attachment, None)
        }
        Some(Transport::Sctp(parameters)) if data => {
            let profile = bootstrap
                .select_sctp(
                    direction,
                    parameters
                        .clock_rate
                        .try_into()
                        .map_err(|_| invalid.clone())?,
                )
                .map_err(|_| invalid.clone())?;
            let instance = parameters.instance.ok_or_else(|| invalid.clone())?;
            parameters.rtp_scope().ok_or_else(|| invalid.clone())?;
            if parameters.packet_bytes != u32::from(bootstrap.sctp_packet_bytes.get()) {
                return Err(invalid);
            }
            (
                profile.id,
                binding_id.is_none().then_some(Attachment::Sctp(instance)),
                opaque,
            )
        }
        _ => return Err(invalid),
    };
    Ok((
        target.lower(profile, spec.settings, binding_id, opaque),
        attachment,
    ))
}

impl WebResources {
    pub(super) fn validate(&self, spec: &wire::ResourceSpec) -> Result<(), SignalingError> {
        intent(&self.bootstrap, spec, None).map(|_| ())
    }
    pub(super) fn new(
        generation: u64,
        bootstrap: WebResourceBootstrap,
        now: Duration,
    ) -> Result<Self, SignalingError> {
        let mut control = ResourceControl::web();
        control
            .connect_shared(
                generation,
                bootstrap.generation,
                MAX_CONTROL_BYTES,
                None,
                now,
            )
            .map_err(|_| SignalingError::Invalid("invalid Web resource generation"))?;
        Ok(Self {
            generation,
            bootstrap,
            control,
            sequence: 0,
            lookup_work_pending: false,
        })
    }
}
impl NativeState {
    pub(crate) fn sctp_packet_bytes(&self) -> u16 {
        self.web.bootstrap.sctp_packet_bytes.get()
    }
    pub(crate) fn catalog_control(&self) -> &ResourceControl {
        &self.web.control
    }
    pub(crate) fn catalog_control_mut(&mut self) -> &mut ResourceControl {
        &mut self.web.control
    }
    pub(crate) fn accepts_media(
        &self,
        direction: crate::MediaDirection,
        binding: &wire::TrackBinding,
    ) -> bool {
        let web = &self.web;
        let Some(wire::track_binding::Transport::Rtp(parameters)) = &binding.transport else {
            return false;
        };
        let direction = match direction {
            crate::MediaDirection::SendOnly => Direction::ClientToEdge,
            crate::MediaDirection::ReceiveOnly => Direction::EdgeToClient,
        };
        web.bootstrap.select_media(direction, parameters).is_ok()
    }

    pub(crate) fn pause_web_session(&mut self) {
        let web = &mut self.web;
        web.control.reset_ownership(None);
        web.control.sources.pause();
    }

    pub(crate) fn refresh_web_session(&mut self, now: Duration) {
        let web = &mut self.web;
        web.control.reset_ownership(Some(now));
        web.control.sources.pause();
    }

    pub(crate) fn control_deadline(&self) -> Option<Duration> {
        self.web
            .control
            .next_deadline()
            .into_iter()
            .chain(self.web.lookup_work_pending.then_some(Duration::ZERO))
            .min()
    }

    fn mark_retirement_sent(
        &mut self,
        reference: u64,
        revision: u64,
    ) -> Result<(), SignalingError> {
        let owned = self
            .owned
            .get_mut(&reference)
            .ok_or(SignalingError::Invalid("missing retirement declaration"))?;
        owned.sent_revision = revision;
        self.revision = revision;
        self.pending_retirements.remove(&reference);
        self.web.control.sources.remove(reference);
        Ok(())
    }

    pub(crate) fn poll_web(&mut self, now: Duration) -> Result<Option<Vec<u8>>, SignalingError> {
        if self.terminal {
            return Ok(None);
        }
        let lookup_work_pending = self.stage_web_lookups(now)?;
        for _ in 0..MAX_UPDATES_PER_TURN {
            let retirement = self
                .pending_retirements
                .range((wire::datagram::WEB_RESOURCE_KEY_BIT + 1)..)
                .next()
                .copied();
            if let Some(reference) = retirement {
                let revision = self.next_revision()?;
                self.web
                    .control
                    .retire_resource(reference, revision, now)
                    .map_err(|_| SignalingError::Encode)?;
                self.mark_retirement_sent(reference, revision)?;
                continue;
            }
            let candidate = self
                .dirty
                .iter()
                .filter(|resource| !resource.is_lookup())
                .find_map(|resource| {
                    let target = self.targets.get(resource)?;
                    if target.blocked.is_some()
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
                    Some((resource.clone(), target.reference, target.spec.clone()))
                });
            let Some((resource, previous, spec)) = candidate else {
                break;
            };
            let revision = self.next_revision()?;
            let web = &mut self.web;
            let reference = if let Some(reference) = previous {
                reference
            } else {
                web.control
                    .open_resource()
                    .map_err(|_| SignalingError::Invalid("Web resource capacity"))?
            };
            if matches!(resource, Resource::SubscriptionSelector(_)) {
                web.control.sources.remove(reference);
            }
            let (action, attachment) = intent(&web.bootstrap, &spec, previous)?;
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
            self.mark_desired_sent(reference, revision, &resource, spec)?;
        }
        let web = &mut self.web;
        web.lookup_work_pending = lookup_work_pending;
        let Some(output) = web.control.poll(now).map_err(|_| SignalingError::Encode)? else {
            return Ok(None);
        };
        let payload = output.payload;
        let sequence = web.sequence;
        web.sequence = sequence.wrapping_add(1);
        let packet = SctpResourceRtp::new(ResourceSender::Client, MAX_CONTROL_BYTES)
            .and_then(|profile| profile.packet(sequence, 0, &payload))
            .ok_or(SignalingError::Encode)?;
        Ok(Some(packet))
    }

    pub(crate) fn receive_web(
        &mut self,
        packet: &[u8],
        now: Duration,
    ) -> Result<Vec<Change>, SignalingError> {
        if self.terminal {
            return Ok(Vec::new());
        }
        let web = &mut self.web;
        let Some(payload) = SctpResourceRtp::new(ResourceSender::Edge, MAX_CONTROL_BYTES)
            .and_then(|profile| profile.payload(packet))
        else {
            return Ok(Vec::new());
        };
        use wire::datagram::Response;
        let response = match Response::decode(payload, MAX_CONTROL_BYTES) {
            Err(_) => return Ok(Vec::new()),
            Ok(Response::SourceLookup(result)) => {
                let Some((reference, outcome)) = web.control.sources.receive_lookup(result, now)
                else {
                    return Ok(Vec::new());
                };
                return Ok(self
                    .receive_web_lookup(reference, outcome)?
                    .into_iter()
                    .collect());
            }
            Ok(Response::Selector(result)) => {
                let Some((reference, revision, outcome)) =
                    web.control.sources.receive_selector(result, now)
                else {
                    return Ok(Vec::new());
                };
                return Ok(self
                    .receive_selector_page(reference, revision, outcome, now)?
                    .into_iter()
                    .collect());
            }
            Ok(response) => response,
        };
        let (reference, revision, outcome) =
            match web.control.receive_web(web.generation, response, now) {
                Some(Update::Resource(result)) => {
                    (result.resource, result.revision, result.outcome)
                }
                Some(Update::ResourceRefused(refusal)) => (
                    refusal.resource,
                    refusal.revision,
                    Some(Outcome::Failure(refusal_failure(&refusal))),
                ),
                Some(Update::Session {
                    authorization,
                    closed,
                    successor,
                }) => {
                    let grant = authorization.revision;
                    let session = wire::SessionState {
                        authorization: Some(authorization),
                        closed,
                        diagnostic: String::new(),
                        successor_receipt: successor
                            .map(crate::resource_control::SuccessorProof::into_receipt),
                    };
                    let changed = self.observe_session(session)?;
                    let web = &mut self.web;
                    let mut changes = Vec::new();
                    if changed {
                        changes.push(Change::Session);
                    }
                    if closed.is_none() {
                        for (reference, revision) in web.control.sources.authorize(grant, now) {
                            changes.extend(self.reset_web_selector(reference, revision, None)?);
                        }
                    }
                    return Ok(changes);
                }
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
        let mut withdrawn = None;
        let waiting = matches!(outcome, Some(Outcome::Waiting(_)));
        let value = match outcome {
            Some(Outcome::Selector(_))
                if matches!(owned.resource, Resource::SubscriptionSelector(_))
                    && self.predecessors.get(&owned.resource) != Some(&reference) =>
            {
                web.control.sources.selector(reference, revision, now);
                return Ok(self
                    .reset_web_selector(reference, revision, None)?
                    .into_iter()
                    .collect());
            }
            Some(Outcome::Live(live) | Outcome::Waiting(live)) => {
                let track = live
                    .track
                    .ok_or(SignalingError::Invalid("missing media metadata"))?;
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
                    execution: if waiting {
                        wire::ExecutionStatus::WaitingForSource
                    } else if enabled {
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
                web.control.sources.remove(reference);
                let reason = if failure.code() == wire::FailureCode::PermissionDenied {
                    wire::AbsenceReason::PermissionRevoked
                } else {
                    wire::AbsenceReason::SourceEnded
                };
                if !matches!(owned.resource, Resource::ByteReception(_))
                    || failure.code() != wire::FailureCode::ResourceGone
                {
                    rejection = Some(failure);
                }
                // A retired physical receiver cannot justify another allocation
                // from its cached logical offer. Leave a newer offer untouched.
                let lookup = match &owned.resource {
                    Resource::Reception(slot) => Some(Resource::LogicalReception(slot.clone())),
                    Resource::ByteReception(selector) if rejection.is_none() => {
                        Some(Resource::LogicalData(selector.clone()))
                    }
                    _ => None,
                };
                if let Some(lookup) = lookup
                    && self.reference(&owned.resource) == Some(reference)
                    && let Some(Declaration::Subscription(binding)) = &owned.sent.declaration
                    && let Some((offer, logical)) = self.logical_offer(&lookup)
                    && logical
                        .source
                        .as_ref()
                        .is_some_and(|track| track.publication_id == binding.publication_id)
                {
                    withdrawn = Some(offer.reference);
                }
                Some(Value::Absent(wire::AbsentState {
                    reason: reason.into(),
                }))
            }
            Some(Outcome::Failure(failure)) => {
                let previous = owned.confirmed.as_ref();
                let mut value = previous.and_then(|state| state.value.clone());
                // A newer observation of an accepted revision can revoke execution.
                // Refusing a proposed update instead preserves the previous installation.
                if let Some(Value::Owned(live)) = &mut value
                    && previous.is_some_and(|state| {
                        state.evaluated_revision == revision && state.rejection.is_none()
                    })
                {
                    live.execution = wire::ExecutionStatus::Failed.into();
                    live.execution_failure = Some(failure);
                } else {
                    rejection = Some(failure);
                }
                value
            }
            _ => return Ok(Vec::new()),
        };
        let mut changes = Vec::new();
        changes.extend(self.apply_owned(
            reference,
            wire::ConfirmedState {
                evaluated_revision: revision,
                value,
                rejection,
            },
        )?);
        if let Some(lookup) = withdrawn {
            // Fence the old offer and any in-flight lookup before preparing another channel.
            self.web.control.sources.recheck(lookup, now);
            changes.extend(self.update_web_source(lookup, None)?);
        }
        Ok(changes)
    }
}
