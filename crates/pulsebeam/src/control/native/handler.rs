use crate::track::Track;
use std::{
    collections::VecDeque,
    num::{NonZeroU64, NonZeroUsize},
};

use pulsebeam_proto::{
    native_lite::{AppliedProfiles, ProfileTable, ResourceCarrier},
    state::{self as wire, datagram, resource::Refusal},
};

use super::handoff::{ControllerHandoff, Fact};
use super::{ExecutionCommand, InputError, NativeSession, OutputError};
use crate::{
    control::{
        lifecycle::SelectorPage,
        permissions::{ResourcePermissions, SubscriptionSelector},
        topology::NamedTrack,
    },
    entity::{ParticipantId, PublicationKey, RoomId},
    participant::policy::ResourceObservation,
};

const FACT_BUDGET: usize = 32;
const PREPARATION_BUDGET: usize = 32;
const PENDING_COMMANDS: usize = 64;
const RESOURCE_LIFETIMES: NonZeroUsize = NonZeroUsize::new(1024).unwrap();

pub(in crate::control) struct StateProtocolHandler {
    pub(in crate::control) participant: ParticipantId,
    pub(in crate::control) room: Option<RoomId>,
    pub(in crate::control) model: NativeSession,
    pub(in crate::control) handoff: ControllerHandoff,
    pub(in crate::control) successor_refresh: Option<pulsebeam_runtime::time::Instant>,
    terminal_datagram_queued: bool,
    capabilities: Option<wire::RtpCapabilities>,
    compiler: Option<pulsebeam_rtc::RtpBindingCompiler>,
    datagram_resources: Option<DatagramResources>,
    catalog_request: Option<wire::ControlCatalogRequest>,
    commands: VecDeque<ExecutionCommand>,
    cutoffs: std::collections::BTreeMap<u64, usize>,
}

struct DatagramResources {
    generation: NonZeroU64,
    profiles: AppliedProfiles,
    carrier: ResourceCarrier,
}

impl StateProtocolHandler {
    pub(in crate::control) fn new(
        participant: ParticipantId,
        room: Option<RoomId>,
        capabilities: Option<pulsebeam_proto::state::RtpCapabilities>,
        handoff: ControllerHandoff,
    ) -> Self {
        Self {
            participant,
            room,
            model: NativeSession::default(),
            handoff,
            successor_refresh: None,
            terminal_datagram_queued: false,
            capabilities,
            compiler: None,
            datagram_resources: None,
            catalog_request: None,
            commands: VecDeque::new(),
            cutoffs: Default::default(),
        }
    }

    pub(in crate::control) fn attach_rtp_compiler(
        &mut self,
        compiler: pulsebeam_rtc::RtpBindingCompiler,
    ) {
        self.compiler = Some(compiler);
    }

    pub(in crate::control) fn use_lite(
        &mut self,
        generation: NonZeroU64,
        profiles: &ProfileTable,
    ) -> Result<(), OutputError> {
        let budget = NonZeroUsize::new(pulsebeam_core::fabric::MAX_GCM_RTP_BYTES)
            .ok_or(OutputError::InvalidObservation)?;
        let profiles = AppliedProfiles::new(
            ResourceCarrier::Lite,
            profiles
                .iter()
                .cloned()
                .map(|profile| (profile, budget))
                .collect(),
        )
        .map_err(|_| OutputError::InvalidObservation)?;
        self.model.use_resource_wire(generation, RESOURCE_LIFETIMES);
        self.datagram_resources = Some(DatagramResources {
            generation,
            profiles,
            carrier: ResourceCarrier::Lite,
        });
        Ok(())
    }

    pub(in crate::control) fn use_web(
        &mut self,
        bootstrap: &pulsebeam_proto::native_lite::WebResourceBootstrap,
    ) -> Result<(), OutputError> {
        let profiles = bootstrap
            .applied_profiles()
            .map_err(|_| OutputError::InvalidObservation)?;
        self.model
            .use_web_resource_wire(bootstrap.generation, RESOURCE_LIFETIMES);
        self.datagram_resources = Some(DatagramResources {
            generation: bootstrap.generation,
            profiles,
            carrier: ResourceCarrier::Web,
        });
        Ok(())
    }

    fn receive_datagram<'a>(
        &mut self,
        bytes: &[u8],
        unix_now: u64,
        lookup_source: impl FnOnce(&wire::LogicalSourceAddress) -> std::task::Poll<Option<&'a Track>>,
    ) -> Result<(), InputError> {
        use datagram::Request;
        let budget = datagram::MAX_CONTROL_BYTES;
        let Ok(request) = Request::decode(bytes, budget) else {
            return Ok(());
        };
        if let Request::Catalog(request) = request {
            self.catalog_request = Some(request);
            return Ok(());
        }
        let Some(lite) = &self.datagram_resources else {
            return Ok(());
        };
        let request = match request {
            Request::SourceLookup(request) => {
                let Some(mut result) = self.model.lookup_source(request, unix_now, lookup_source)
                else {
                    return Ok(());
                };
                let bytes = datagram::encode_source_lookup_result(&result, budget).or_else(|_| {
                    result.outcome = Some(wire::control_source_lookup_result::Outcome::Refused(
                        wire::FailureCode::Incompatible.into(),
                    ));
                    datagram::encode_source_lookup_result(&result, budget)
                });
                self.send_response(bytes);
                return Ok(());
            }
            Request::Selector(request) if lite.carrier == ResourceCarrier::Web => {
                if let Some(result) = self.model.selector_page(request, unix_now, budget) {
                    self.send_response(datagram::encode_selector_page_result(&result, budget));
                }
                return Ok(());
            }
            Request::Ownership(request) => {
                let result = wire::ControlOwnershipResult {
                    request: request.request,
                    successor: self.model.current_successor_receipt(unix_now).cloned(),
                    authorization: (lite.carrier == ResourceCarrier::Web)
                        .then(|| self.model.session_state()?.authorization)
                        .flatten(),
                    closed: None,
                };
                self.send_response(datagram::encode_ownership_result(&result, budget));
                return Ok(());
            }
            Request::Resource(request) => request,
            _ => return Ok(()),
        };
        if request.generation != lite.generation.get() {
            return Ok(());
        }
        let Some(intent) = request.intent.as_ref() else {
            return Ok(());
        };
        let (resource, revision) = (intent.resource, intent.revision);
        let (installed_web, installed_sctp, installed_lite) = match lite.carrier {
            ResourceCarrier::Web => (
                self.model.control_rtp_parameters(resource).cloned(),
                self.model.control_sctp_parameters(resource).copied(),
                None,
            ),
            ResourceCarrier::Lite => (None, None, self.model.control_media_instance(resource)),
        };
        let (command, result) =
            match self
                .model
                .apply_control_intent(request, unix_now, |request, binding| {
                    use wire::{
                        FailureCode::InvalidConfiguration as Invalid, control_intent::Action,
                        resource_request::Attachment,
                    };
                    let intent = request.intent.as_ref().ok_or(Invalid)?;
                    if let Some(Action::Selector(selector)) = &intent.action {
                        if lite.carrier != ResourceCarrier::Web {
                            return Err(Invalid);
                        }
                        return Ok(wire::ResourceSpec {
                            declaration: Some(
                                wire::resource_spec::Declaration::SubscriptionSelector(
                                    selector.spec.clone().ok_or(Invalid)?,
                                ),
                            ),
                            settings: Some(wire::ResourceSettings {
                                enabled: selector.enabled,
                                receive: None,
                            }),
                        });
                    }
                    let named = match intent.action.as_ref() {
                        Some(Action::Publication(value)) => value.binding_id,
                        Some(Action::Subscription(value)) => value.binding_id,
                        _ => None,
                    };
                    let (profile, budget) = lite.profiles.resolve(request).map_err(|_| Invalid)?;
                    match (lite.carrier, binding, named, &request.attachment) {
                        (ResourceCarrier::Lite, None, None, Some(Attachment::Lite(cold))) => {
                            crate::control::rtp::lite::resolve_media(profile, intent, cold)
                        }
                        (ResourceCarrier::Lite, Some(current), Some(named), None)
                            if current.get() == named =>
                        {
                            crate::control::rtp::lite::resolve_media(
                                profile,
                                intent,
                                installed_lite.as_ref().ok_or(Invalid)?,
                            )
                        }
                        (ResourceCarrier::Web, None, None, Some(Attachment::Sctp(attached))) => {
                            crate::control::rtp::web::resolve_sctp(
                                profile,
                                budget,
                                intent,
                                Some(attached),
                                None,
                            )
                        }
                        (ResourceCarrier::Web, None, None, Some(Attachment::Web(attached))) => {
                            crate::control::rtp::web::resolve_media(
                                profile,
                                intent,
                                Some(attached),
                                None,
                            )
                        }
                        (ResourceCarrier::Web, Some(current), Some(named), None)
                            if current.get() == named =>
                        {
                            if let Some(installed) = &installed_sctp {
                                crate::control::rtp::web::resolve_sctp(
                                    profile,
                                    budget,
                                    intent,
                                    None,
                                    Some(installed),
                                )
                            } else {
                                crate::control::rtp::web::resolve_media(
                                    profile,
                                    intent,
                                    None,
                                    Some(installed_web.as_ref().ok_or(Invalid)?),
                                )
                            }
                        }
                        _ => Err(Invalid),
                    }
                }) {
                Ok(applied) => applied,
                Err(InputError::Resource(refusal)) => {
                    use wire::resource_refusal::Reason;
                    let reason = match refusal {
                        Refusal::Stale => Reason::Stale,
                        Refusal::Changed => Reason::Changed,
                        Refusal::Capacity => Reason::Capacity,
                        Refusal::Generation | Refusal::Structure | Refusal::Settling => {
                            return Ok(());
                        }
                    };
                    let refusal = wire::ResourceRefusal {
                        generation: lite.generation.get(),
                        resource,
                        revision,
                        reason: reason.into(),
                    };
                    self.send_response(datagram::encode_resource_refusal(&refusal, budget));
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
        if let Some(command) = command {
            self.retain(command)?;
        }
        if let Some(result) = result {
            self.output_resource_result(result);
        }
        Ok(())
    }

    pub(in crate::control) fn take_catalog_request(
        &mut self,
    ) -> Option<wire::ControlCatalogRequest> {
        self.catalog_request.take()
    }

    fn send_response(&self, encoded: Result<Vec<u8>, datagram::Error>) {
        if let Ok(bytes) = encoded {
            self.handoff.output_datagram(bytes);
        }
    }

    pub(in crate::control) fn output_catalog_page(&self, result: &wire::ControlCatalogResult) {
        self.send_response(datagram::encode_catalog_result(
            result,
            datagram::MAX_CONTROL_BYTES,
        ));
    }

    fn output_resource_result(&self, result: wire::ControlResult) {
        let Some(lite) = &self.datagram_resources else {
            return;
        };
        let observation = wire::ResourceObservation {
            generation: lite.generation.get(),
            result: Some(result),
        };
        self.send_response(datagram::encode_resource_observation(
            &observation,
            datagram::MAX_CONTROL_BYTES,
        ));
    }

    fn output_resource(&mut self, reference: u64, unix_now: u64) -> Result<(), OutputError> {
        if self.datagram_resources.is_some()
            && let Some(result) = self.model.control_result(reference, unix_now)?
        {
            self.output_resource_result(result);
        }
        Ok(())
    }

    // A repeated withdrawal joins the first writer drain. Its topology can
    // already be absent, so a second lookup would report premature success.
    pub(in crate::control) fn begin_cutoff(&mut self, reference: u64) -> Result<bool, OutputError> {
        if let Some(waiters) = self.cutoffs.get_mut(&reference) {
            if *waiters == 0 || *waiters >= PENDING_COMMANDS {
                return Err(OutputError::Capacity);
            }
            *waiters = waiters.saturating_add(1);
            return Ok(false);
        }
        if self.cutoffs.len() >= RESOURCE_LIFETIMES.get() {
            return Err(OutputError::Capacity);
        }
        self.cutoffs.insert(reference, 1);
        Ok(true)
    }

    pub(in crate::control) fn cutoff(
        &mut self,
        reference: u64,
        success: bool,
    ) -> Result<(), OutputError> {
        let Some(waiters) = self.cutoffs.get_mut(&reference) else {
            return Err(OutputError::InvalidObservation);
        };
        let count = std::mem::take(waiters);
        if success {
            self.cutoffs.remove(&reference);
        }
        // A failed drain closes this physical connection. Never let a repeat
        // turn that failure into success before the close reaches the endpoint.
        for _ in 0..count {
            self.retain(ExecutionCommand::cutoff(reference, success))?;
        }
        Ok(())
    }

    fn retain(&mut self, command: ExecutionCommand) -> Result<(), OutputError> {
        if self.commands.len() == PENDING_COMMANDS {
            return Err(OutputError::Capacity);
        }
        self.commands.push_back(command);
        Ok(())
    }

    fn flush_commands(&mut self, unix_now: u64) -> Result<(), OutputError> {
        for _ in 0..PREPARATION_BUDGET {
            let Some(command) = self.commands.pop_front() else {
                break;
            };
            if !self.model.command_current(&command, unix_now)? {
                continue;
            }
            if let Err(command) = self.handoff.command(command) {
                self.commands.push_front(command);
                break;
            }
        }
        Ok(())
    }

    pub(in crate::control) fn close(
        &mut self,
        reason: pulsebeam_proto::state::CloseReason,
    ) -> Result<(), OutputError> {
        self.handoff.stop_execution();
        self.model.close(reason)
    }

    pub(in crate::control) fn service_terminal(&mut self) -> Result<(), InputError> {
        if self.handoff.failed() {
            return Err(OutputError::InvalidObservation.into());
        }
        self.commands.clear();
        // A displaced endpoint may still report old execution and client input.
        // Drain those bounded lanes without applying any more resource mutations.
        for _ in 0..FACT_BUDGET {
            if self.handoff.fact().is_none() {
                break;
            }
        }
        let _ = self.handoff.datagram();
        // Arm before trying the terminal slot so a concurrent discard cannot lose its wake.
        if !self.handoff.rearm_for(false) {
            return Err(OutputError::Capacity.into());
        }
        if !self.terminal_datagram_queued
            && self
                .datagram_resources
                .as_ref()
                .is_some_and(|wire| wire.carrier == ResourceCarrier::Web)
            && let Some(session) = self
                .model
                .session_state()
                .filter(|session| session.closed.is_some())
        {
            let result = wire::ControlOwnershipResult {
                request: 0,
                successor: None,
                authorization: session.authorization,
                closed: session.closed,
            };
            self.terminal_datagram_queued =
                datagram::encode_ownership_result(&result, datagram::MAX_CONTROL_BYTES)
                    .is_ok_and(|bytes| self.handoff.output_datagram(bytes));
        }
        Ok(())
    }

    pub(in crate::control) fn service<'a>(
        &mut self,
        unix_now: u64,
        source_in_room: impl Fn(&str, PublicationKey) -> Option<&'a Track>,
        lookup_source: impl FnOnce(
            &pulsebeam_proto::state::LogicalSourceAddress,
        ) -> std::task::Poll<Option<&'a Track>>,
        scan_selector: impl FnOnce(
            u64,
            &ResourcePermissions,
            SubscriptionSelector,
            Option<NamedTrack>,
        ) -> Option<SelectorPage>,
    ) -> Result<(), InputError> {
        if self.handoff.failed() {
            return Err(OutputError::InvalidObservation.into());
        }
        self.flush_commands(unix_now)?;
        for _ in 0..FACT_BUDGET {
            let Some(fact) = self.handoff.fact() else {
                break;
            };
            match fact {
                Fact::Completion(completion) => {
                    let reference = completion.work.reference;
                    self.model.observe_completion(completion)?;
                    self.output_resource(reference, unix_now)?;
                }
                Fact::Deferral(deferral) => self.model.observe_deferral(deferral)?,
                Fact::Resource(observation) => {
                    let reference = match &observation {
                        ResourceObservation::Activity { binding, .. }
                        | ResourceObservation::Receiver { binding, .. }
                        | ResourceObservation::ReceiverBinding { binding, .. }
                        | ResourceObservation::Ended { binding }
                        | ResourceObservation::Released { binding }
                        | ResourceObservation::StorageReleased { binding, .. } => *binding,
                    };
                    if let ResourceObservation::StorageReleased { binding, sequence } = &observation
                    {
                        // The local attempt already owns the current charge. A release
                        // of its predecessor matters if this attempt is later discarded.
                        for command in &mut self.commands {
                            command.storage_released(*binding, *sequence);
                        }
                    }
                    if let Some(command) = self.model.observe_resource(observation)? {
                        self.retain(command)?;
                    }
                    self.output_resource(reference, unix_now)?;
                }
            }
        }
        for command in self
            .model
            .service_revocations(PREPARATION_BUDGET.saturating_sub(self.commands.len()))?
        {
            self.retain(command)?;
        }
        if self.commands.len() < PREPARATION_BUDGET
            && let Some(bytes) = self.handoff.datagram()
            && self.datagram_resources.is_some()
        {
            self.receive_datagram(&bytes, unix_now, lookup_source)?;
        }
        self.model.refresh_selector(unix_now, scan_selector)?;
        self.model.service_source_waits_in_room(
            unix_now,
            pulsebeam_runtime::time::Instant::now(),
            |room, track| {
                source_in_room(room, track).is_some_and(|source| {
                    source.id() == track && super::track_descriptor(source).is_some()
                })
            },
        )?;
        for _ in 0..PREPARATION_BUDGET {
            if self.commands.len() >= PREPARATION_BUDGET
                || !self.model.preparation_pending(unix_now)
            {
                break;
            }
            let Some(work) = self.model.take_preparation()? else {
                break;
            };
            if let Some(command) = self.model.prepare_execution_in_room(
                &work,
                unix_now,
                self.capabilities
                    .as_ref()
                    .map(|capabilities| crate::control::rtp::Admission {
                        capabilities,
                        compiler: self.compiler.as_ref(),
                    }),
                &source_in_room,
            )? {
                self.retain(command)?;
            } else {
                self.output_resource(work.reference, unix_now)?;
            }
        }
        self.flush_commands(unix_now)?;
        if !self
            .handoff
            .rearm_for(self.commands.len() < PREPARATION_BUDGET)
        {
            return Err(OutputError::Capacity.into());
        }
        if self.commands.len() < PREPARATION_BUDGET
            && (self.model.revocation_pending()
                || self.model.preparation_pending(unix_now)
                || self.model.selector_scan_pending(unix_now))
            && !self.handoff.schedule()
        {
            return Err(OutputError::Capacity.into());
        }
        Ok(())
    }
}

impl Drop for StateProtocolHandler {
    fn drop(&mut self) {
        self.handoff.stop();
    }
}
