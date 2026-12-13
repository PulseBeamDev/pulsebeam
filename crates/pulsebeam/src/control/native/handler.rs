use std::{
    collections::VecDeque,
    num::{NonZeroU64, NonZeroUsize},
};

use pulsebeam_proto::{
    native_lite::{AppliedProfiles, ProfileTable, ResourceCarrier},
    state::{self as wire, datagram, resource::Refusal, validation::BindingProfile},
};
use pulsebeam_runtime::time::Instant;

use super::handoff::{ControllerHandoff, Fact};
use super::{ExecutionCommand, InputError, NativeSession, OutputError, ResolvedSource};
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
    ) -> Result<Self, OutputError> {
        Self::with_binding_profile(
            participant,
            room,
            capabilities,
            handoff,
            BindingProfile::Rtc,
        )
    }

    pub(in crate::control) fn with_binding_profile(
        participant: ParticipantId,
        room: Option<RoomId>,
        capabilities: Option<pulsebeam_proto::state::RtpCapabilities>,
        handoff: ControllerHandoff,
        profile: BindingProfile,
    ) -> Result<Self, OutputError> {
        let mut model = NativeSession::with_binding_profile(profile);
        if let Some(room) = room {
            model.observe_self(pulsebeam_proto::state::Participant {
                participant_id: participant.as_str().to_owned(),
                room_id: room.as_str().to_owned(),
            })?;
        }
        Ok(Self {
            participant,
            room,
            model,
            handoff,
            successor_refresh: None,
            terminal_datagram_queued: false,
            capabilities,
            compiler: None,
            datagram_resources: None,
            catalog_request: None,
            commands: VecDeque::new(),
        })
    }

    pub(in crate::control) fn rtp_capabilities(
        &self,
    ) -> Option<&pulsebeam_proto::state::RtpCapabilities> {
        self.capabilities.as_ref()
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
        let budget = NonZeroUsize::new(pulsebeam_core::fabric::MAX_WAN_RTP_BYTES)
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

    fn uses_ordered_state(&self) -> bool {
        self.datagram_resources.is_none()
    }

    fn receive_datagram<'a>(
        &mut self,
        bytes: &[u8],
        unix_now: u64,
        lookup_source: impl FnOnce(
            &wire::LogicalSourceAddress,
        ) -> std::task::Poll<Option<ResolvedSource<'a>>>,
    ) -> Result<bool, InputError> {
        use datagram::Request;
        let budget = datagram::MAX_CONTROL_BYTES;
        let Ok(request) = Request::decode(bytes, budget) else {
            return Ok(false);
        };
        if let Request::Catalog(request) = request {
            self.catalog_request = Some(request);
            return Ok(false);
        }
        let Some(lite) = &self.datagram_resources else {
            return Ok(false);
        };
        let request = match request {
            Request::SourceLookup(request) => {
                let Some(mut result) = self.model.lookup_source(request, unix_now, lookup_source)
                else {
                    return Ok(false);
                };
                let bytes = datagram::encode_source_lookup_result(&result, budget).or_else(|_| {
                    result.outcome = Some(wire::control_source_lookup_result::Outcome::Refused(
                        wire::FailureCode::Incompatible.into(),
                    ));
                    datagram::encode_source_lookup_result(&result, budget)
                });
                return Ok(
                    bytes.is_ok_and(|bytes| self.output_datagram_payload(result.request, bytes))
                );
            }
            Request::Selector(request) if lite.carrier == ResourceCarrier::Web => {
                return Ok(self
                    .model
                    .selector_page(request, unix_now, budget)
                    .is_some_and(|result| {
                        datagram::encode_selector_page_result(&result, budget)
                            .is_ok_and(|bytes| self.output_datagram_payload(result.request, bytes))
                    }));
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
                return Ok(datagram::encode_ownership_result(&result, budget)
                    .is_ok_and(|bytes| self.output_datagram_payload(result.request, bytes)));
            }
            Request::Resource(request) => request,
            _ => return Ok(false),
        };
        if request.generation != lite.generation.get() {
            return Ok(false);
        }
        let Some(intent) = request.intent.as_ref() else {
            return Ok(false);
        };
        let (resource, revision) = (intent.resource, intent.revision);
        let (installed_web, installed_byte, installed_lite) = match lite.carrier {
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
                    let (profile, _) = lite.profiles.resolve(request).map_err(|_| Invalid)?;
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
                        (ResourceCarrier::Web, None, None, Some(Attachment::WebByte(attached))) => {
                            crate::control::rtp::web::resolve_bytes(
                                profile,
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
                            if let Some(installed) = &installed_byte {
                                crate::control::rtp::web::resolve_bytes(
                                    profile,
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
                            return Ok(false);
                        }
                    };
                    let refusal = wire::ResourceRefusal {
                        generation: lite.generation.get(),
                        resource,
                        revision,
                        reason: reason.into(),
                    };
                    return Ok(datagram::encode_resource_refusal(&refusal, budget)
                        .is_ok_and(|bytes| self.output_datagram_payload(revision, bytes)));
                }
                Err(error) => return Err(error),
            };
        if let Some(command) = command {
            self.retain(command)?;
        }
        Ok(result.is_some_and(|result| self.output_resource_result(result)))
    }

    pub(in crate::control) fn take_catalog_request(
        &mut self,
    ) -> Option<wire::ControlCatalogRequest> {
        self.catalog_request.take()
    }

    pub(in crate::control) fn output_catalog_page(
        &self,
        result: &wire::ControlCatalogResult,
    ) -> bool {
        let Ok(bytes) = datagram::encode_catalog_result(result, datagram::MAX_CONTROL_BYTES) else {
            return false;
        };
        if self.model.uses_quic() {
            self.handoff.output_datagram(bytes)
        } else {
            self.output_datagram_payload(result.request, bytes)
        }
    }

    fn output_resource_result(&self, result: wire::ControlResult) -> bool {
        let Some(lite) = &self.datagram_resources else {
            return false;
        };
        let version = result.version;
        let observation = wire::ResourceObservation {
            generation: lite.generation.get(),
            result: Some(result),
        };
        datagram::encode_resource_observation(&observation, datagram::MAX_CONTROL_BYTES)
            .is_ok_and(|bytes| self.output_datagram_payload(version, bytes))
    }

    fn output_datagram_payload(&self, sequence: u64, bytes: Vec<u8>) -> bool {
        if self
            .datagram_resources
            .as_ref()
            .is_some_and(|wire| wire.carrier == ResourceCarrier::Web)
        {
            return self.handoff.output_datagram(bytes);
        }
        let now = Instant::now();
        self.handoff
            .output(crate::participant::signaling::SignalingOutput {
                sequence,
                cid: crate::media::ChannelId::from_value(0),
                bytes,
                deadline: now
                    .checked_add(std::time::Duration::from_millis(250))
                    .unwrap_or(now),
            })
            .is_ok()
    }

    fn output_resource(&mut self, reference: u64, unix_now: u64) -> Result<bool, OutputError> {
        if self.datagram_resources.is_none() {
            return Ok(false);
        }
        Ok(self
            .model
            .control_result(reference, unix_now)?
            .is_some_and(|result| self.output_resource_result(result)))
    }

    fn retain(&mut self, command: ExecutionCommand) -> Result<(), OutputError> {
        if self.commands.len() == PENDING_COMMANDS {
            return Err(OutputError::Capacity);
        }
        self.commands.push_back(command);
        Ok(())
    }

    fn flush_commands(&mut self, unix_now: u64) -> Result<bool, OutputError> {
        let mut transferred = false;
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
            transferred = true;
        }
        Ok(transferred)
    }

    pub(in crate::control) fn close(
        &mut self,
        reason: pulsebeam_proto::state::CloseReason,
    ) -> Result<(), OutputError> {
        self.handoff.stop_execution();
        self.model.close(reason)
    }

    pub(in crate::control) fn service_terminal(&mut self) -> Result<bool, InputError> {
        if self.handoff.failed() {
            return Err(OutputError::InvalidObservation.into());
        }
        self.commands.clear();
        self.model.finish_closed_lookups(FACT_BUDGET)?;
        if let Some(progress) = self.handoff.progress() {
            self.model.commit_sent(progress)?;
        }
        if let Some(opened) = self.handoff.opened()
            && self.uses_ordered_state()
        {
            self.model.set_cid(opened.channel, opened.at);
        }
        // A displaced endpoint may still report old execution and client input.
        // Drain those bounded lanes without applying any more resource mutations.
        for _ in 0..FACT_BUDGET {
            if self.handoff.fact().is_none() {
                break;
            }
        }
        let _ = self.handoff.input();
        let _ = self.handoff.datagram();
        let mut wake = false;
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
            wake = datagram::encode_ownership_result(&result, datagram::MAX_CONTROL_BYTES)
                .is_ok_and(|bytes| self.output_datagram_payload(0, bytes));
            self.terminal_datagram_queued = wake;
        }
        if !self.uses_ordered_state() || self.model.terminal_sent() {
            if !self.handoff.rearm_for(false) {
                return Err(OutputError::Capacity.into());
            }
            return Ok(wake && self.handoff.wake_endpoint());
        }
        self.model.poll()?;
        if let Some(output) = self.model.take_output() {
            match self.handoff.output(output) {
                Ok(()) => wake = true,
                Err(output) => self.model.restore_output(output)?,
            }
        }
        if !self.handoff.rearm_for(false) {
            return Err(OutputError::Capacity.into());
        }
        Ok(wake && self.handoff.wake_endpoint())
    }

    // Returns whether a coalesced endpoint wake is needed. Queue admission is not execution.
    pub(in crate::control) fn service<'a>(
        &mut self,
        unix_now: u64,
        branches: &super::DataBranchIds,
        source: impl Fn(PublicationKey) -> Option<ResolvedSource<'a>>,
        source_in_room: impl Fn(&str, PublicationKey) -> Option<ResolvedSource<'a>>,
        mut lookup_source: impl FnMut(
            &pulsebeam_proto::state::LogicalSourceAddress,
        ) -> std::task::Poll<Option<ResolvedSource<'a>>>,
        scan_selector: impl FnOnce(
            u64,
            &ResourcePermissions,
            SubscriptionSelector,
            Option<NamedTrack>,
        ) -> Option<SelectorPage>,
    ) -> Result<bool, InputError> {
        if self.handoff.failed() {
            return Err(OutputError::InvalidObservation.into());
        }
        // Timestamped RTC progress must win over a controller-observed timeout.
        if let Some(progress) = self.handoff.progress() {
            self.model.commit_sent(progress)?;
        }
        if let Some(opened) = self.handoff.opened()
            && self.uses_ordered_state()
        {
            self.model.set_cid(opened.channel, opened.at);
        }
        let mut wake = self.flush_commands(unix_now)?;
        for _ in 0..FACT_BUDGET {
            let Some(fact) = self.handoff.fact() else {
                break;
            };
            match fact {
                Fact::Completion(completion) => {
                    let reference = completion.work.owned();
                    self.model.observe_completion(completion)?;
                    wake |= self.output_resource(reference, unix_now)?;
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
                    wake |= self.output_resource(reference, unix_now)?;
                }
            }
        }
        for command in self.model.service_revocations(
            PREPARATION_BUDGET.saturating_sub(self.commands.len()),
            &source,
        )? {
            self.retain(command)?;
        }
        // One bounded wire batch per quantum, without making essential facts wait for input space.
        if self.commands.len() < PREPARATION_BUDGET {
            if let Some(bytes) = self.handoff.datagram()
                && (self.datagram_resources.is_some() || self.model.uses_quic())
            {
                wake |= self.receive_datagram(&bytes, unix_now, &mut lookup_source)?;
            }
            if let Some(bytes) = self.handoff.input()
                && self.uses_ordered_state()
            {
                for command in self.model.receive_input(&bytes, unix_now)? {
                    self.retain(command)?;
                }
            }
        }
        if self.uses_ordered_state() {
            self.model
                .refresh_source_lookups(FACT_BUDGET, unix_now, branches, |address| {
                    match lookup_source(address) {
                        std::task::Poll::Ready(source) => source,
                        std::task::Poll::Pending => None,
                    }
                })?;
        }
        self.model.refresh_selector(unix_now, scan_selector)?;
        self.model.service_source_waits_in_room(
            unix_now,
            pulsebeam_runtime::time::Instant::now(),
            |room, track| {
                source_in_room(room, track)
                    .is_some_and(|source| source.track.id() == track && source.is_available())
            },
        )?;
        while self.commands.len() < PREPARATION_BUDGET {
            let Some(command) = self.model.take_logical_retirement()? else {
                break;
            };
            self.retain(command)?;
        }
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
                branches,
            )? {
                self.retain(command)?;
            } else {
                wake |= self.output_resource(work.owned(), unix_now)?;
            }
        }
        wake |= self.flush_commands(unix_now)?;
        if self.uses_ordered_state() {
            self.model.poll()?;
            if let Some(output) = self.model.take_output() {
                match self.handoff.output(output) {
                    Ok(()) => wake = true,
                    Err(output) => self.model.restore_output(output)?,
                }
            }
        }
        if !self
            .handoff
            .rearm_for(self.commands.len() < PREPARATION_BUDGET)
        {
            return Err(OutputError::Capacity.into());
        }
        if self.commands.len() < PREPARATION_BUDGET
            && (self.model.revocation_pending()
                || self.model.preparation_pending(unix_now)
                || self.model.lookup_refresh_pending()
                || self.model.selector_scan_pending(unix_now)
                || self.model.logical_retirement_pending())
            && !self.handoff.schedule()
        {
            return Err(OutputError::Capacity.into());
        }
        Ok(wake && self.handoff.wake_endpoint())
    }
}

impl Drop for StateProtocolHandler {
    fn drop(&mut self) {
        self.handoff.stop();
    }
}
