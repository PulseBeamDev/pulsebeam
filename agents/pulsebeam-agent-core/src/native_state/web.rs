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

mod lookup;
mod selectors;

const SESSION_RECHECK: Duration = Duration::from_secs(30);

pub(super) struct WebResources {
    generation: u64,
    bootstrap: WebResourceBootstrap,
    control: LiteControl,
    sequence: u16,
    session_refresh: Option<Duration>,
    lookups: lookup::Lookups,
    lookup_work_pending: bool,
    selectors: selectors::Reads,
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
    if let Some(Declaration::Publication(publication)) = &spec.declaration
        && let Some(Kind::Data(data)) = &publication.kind
    {
        let Some(Transport::SctpDataV1(parameters)) = data
            .binding
            .as_ref()
            .and_then(|binding| binding.transport.as_ref())
        else {
            return Err(invalid);
        };
        if data.capture_clock.is_some()
            || parameters.channel_incarnation != u64::from(parameters.rtp_ssrc)
        {
            return Err(invalid);
        }
        let profile = bootstrap
            .select_byte_record(Direction::ClientToEdge)
            .map_err(|_| invalid.clone())?;
        return Ok((
            Action::Publication(wire::ControlPublication {
                name: publication.track_id.clone(),
                profile_id: profile.id,
                settings: spec.settings,
                binding_id,
                data_delivery: Some(data.delivery),
            }),
            if binding_id.is_none() {
                Some(Attachment::WebByte(wire::WebByteInstance {
                    stream_id: parameters.stream_id.ok_or(invalid)?,
                    primary: parameters.rtp_ssrc,
                }))
            } else {
                None
            },
        ));
    }
    if let Some(Declaration::Subscription(subscription)) = &spec.declaration
        && subscription.kind() == wire::TrackKind::Data
    {
        let Some(Transport::SctpDataV1(parameters)) = subscription
            .binding
            .as_ref()
            .and_then(|binding| binding.transport.as_ref())
        else {
            return Err(invalid);
        };
        if parameters.channel_incarnation != u64::from(parameters.rtp_ssrc) {
            return Err(invalid);
        }
        let delivery = match parameters.delivery() {
            wire::DataV1Delivery::Latest => wire::DataDelivery::Latest,
            wire::DataV1Delivery::Unreliable => wire::DataDelivery::Lossy,
            wire::DataV1Delivery::Reliable => wire::DataDelivery::Ordered,
            _ => return Err(invalid),
        };
        let profile = bootstrap
            .select_byte_record(Direction::EdgeToClient)
            .map_err(|_| invalid.clone())?;
        return Ok((
            Action::Subscription(wire::ControlSubscription {
                room: subscription.source_room.clone(),
                publication_id: subscription.publication_id.clone(),
                profile_id: profile.id,
                settings: spec.settings,
                binding_id,
                data_delivery: Some(delivery.into()),
            }),
            if binding_id.is_none() {
                Some(Attachment::WebByte(wire::WebByteInstance {
                    stream_id: parameters.stream_id.ok_or(invalid)?,
                    primary: parameters.rtp_ssrc,
                }))
            } else {
                None
            },
        ));
    }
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
                data_delivery: None,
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
            session_refresh: None,
            lookups: lookup::Lookups::default(),
            lookup_work_pending: false,
            selectors: selectors::Reads::default(),
        });
        Ok(())
    }

    pub(crate) fn web_byte_receivers(&self) -> bool {
        self.web.as_ref().is_some_and(|web| {
            web.bootstrap
                .select_byte_record(Direction::EdgeToClient)
                .is_ok()
        })
    }

    pub(super) fn uses_web_resource(&self, resource: &Resource) -> bool {
        self.web.is_some()
            && matches!(
                resource,
                Resource::Publication {
                    kind: wire::TrackKind::Audio | wire::TrackKind::Video | wire::TrackKind::Data,
                    ..
                } | Resource::Reception(_)
                    | Resource::ByteReception(_)
                    | Resource::SubscriptionSelector(_)
            )
    }

    pub(super) fn uses_web_lookup(&self, resource: &Resource) -> bool {
        self.web.is_some()
            && matches!(
                resource,
                Resource::LogicalReception(_) | Resource::LogicalData(_)
            )
    }

    pub(super) fn check_web_spec(
        &self,
        resource: &Resource,
        spec: &wire::ResourceSpec,
    ) -> Result<bool, SignalingError> {
        if self.uses_web_lookup(resource) {
            return Ok(true);
        }
        if let Some(web) = &self.web
            && self.uses_web_resource(resource)
        {
            intent(&web.bootstrap, spec, None)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(crate) fn refresh_web_session(&mut self, now: Duration) {
        if let Some(web) = &mut self.web {
            web.control.cancel_ownership();
            web.lookups.reset(0, now);
            web.selectors.pause(now);
            web.session_refresh = Some(now);
        }
    }

    pub(crate) fn control_deadline(&self) -> Option<Duration> {
        self.catalog_control()?
            .next_deadline()
            .into_iter()
            .chain(self.web.as_ref().and_then(|web| web.session_refresh))
            .chain(self.web.as_ref().and_then(|web| web.lookups.deadline()))
            .chain(self.web.as_ref().and_then(|web| web.selectors.deadline()))
            .chain(
                self.web
                    .as_ref()
                    .filter(|web| web.lookup_work_pending)
                    .map(|_| Duration::ZERO),
            )
            .min()
    }

    pub(crate) fn poll_web(&mut self, now: Duration) -> Result<Option<Vec<u8>>, SignalingError> {
        if self.web.is_none() || self.terminal {
            return Ok(None);
        }
        let lookup_work_pending = self.stage_web_lookups(now)?;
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
            if matches!(resource, Resource::SubscriptionSelector(_)) {
                web.selectors.remove(reference);
            }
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
        web.lookup_work_pending = lookup_work_pending;
        if web.session_refresh.is_some_and(|at| at <= now) {
            web.control
                .request_ownership(web.generation, now)
                .map_err(|_| SignalingError::Encode)?;
            web.session_refresh = None;
        }
        let earliest = [
            web.control.next_deadline(),
            web.lookups.deadline(),
            web.selectors.deadline(),
        ]
        .into_iter()
        .enumerate()
        .filter_map(|(lane, due)| Some((due?, lane)))
        .min();
        let payload = match earliest {
            Some((due, 1)) if due <= now => web.lookups.poll(now)?,
            Some((due, 2)) if due <= now => web.selectors.poll(now)?,
            Some((due, 0)) if due <= now => web
                .control
                .poll(now)
                .map_err(|_| SignalingError::Encode)?
                .map(|output| output.payload),
            _ => None,
        };
        let Some(payload) = payload else {
            return Ok(None);
        };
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
        let Some(web) = &mut self.web else {
            return Ok(Vec::new());
        };
        let Some(payload) = SctpResourceRtp::new(ResourceSender::Edge, MAX_CONTROL_BYTES)
            .and_then(|profile| profile.payload(packet))
        else {
            return Ok(Vec::new());
        };
        if let Ok(result) = wire::datagram::decode_source_lookup_result(payload, MAX_CONTROL_BYTES)
        {
            let Some((reference, outcome)) = web.lookups.receive(result, now) else {
                return Ok(Vec::new());
            };
            return Ok(self
                .receive_web_lookup(reference, outcome)?
                .into_iter()
                .collect());
        }
        if let Ok(result) = wire::datagram::decode_selector_page_result(payload, MAX_CONTROL_BYTES)
        {
            let Some((reference, revision, outcome)) = web.selectors.accept(result, now) else {
                return Ok(Vec::new());
            };
            return Ok(self
                .receive_selector_page(reference, revision, outcome, now)?
                .into_iter()
                .collect());
        }
        let (reference, revision, outcome) =
            match web.control.receive_web(web.generation, payload, now) {
                Some(Update::Resource(result)) => {
                    (result.resource, result.revision, result.outcome)
                }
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
                Some(Update::Session {
                    authorization,
                    closed,
                    successor,
                }) => {
                    web.session_refresh = now.checked_add(SESSION_RECHECK);
                    let grant = authorization.revision;
                    let session = wire::SessionState {
                        authorization: Some(authorization),
                        closed,
                        diagnostic: String::new(),
                        successor_receipt: successor
                            .map(crate::lite_control::SuccessorProof::into_receipt),
                    };
                    let changed = self.observe_session(session)?;
                    let web = self.web.as_mut().expect("Web control");
                    web.lookups.reset(grant, now);
                    let mut changes = Vec::new();
                    if changed {
                        changes.push(Change::Session);
                    }
                    if closed.is_none() {
                        for (reference, revision) in web.selectors.authorize(grant, now) {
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
        let value = match outcome {
            Some(Outcome::Selector(_))
                if !owned.retiring
                    && matches!(owned.resource, Resource::SubscriptionSelector(_)) =>
            {
                web.selectors.install(reference, revision, now);
                return Ok(self
                    .reset_web_selector(reference, revision, None)?
                    .into_iter()
                    .collect());
            }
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
                web.selectors.remove(reference);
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
