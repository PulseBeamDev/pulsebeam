use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::control::native::{
    DataPublication as DataPublicationPlan, ExecutionAction, ExecutionCommand, ExecutionCompletion,
    ExecutionDeferral, Preparation, PreparedResource, Publication, ResourceExecution,
};
use crate::participant::policy::{ExecutionFailure, ExecutionFailureKind, ExecutionScope};
use pulsebeam_proto::state as wire;

#[cfg(test)]
pub(super) mod tests;

#[derive(Default)]
pub(super) struct NativeExecution {
    sequence: u64,
    pending: BTreeMap<u64, NativeExecutionState>,
}

enum NativeExecutionState {
    Preparing(ExecutionScope),
    Fenced,
}

impl NativeExecution {
    pub(super) fn begin(&mut self, scope: ExecutionScope) -> bool {
        if !self.advance(scope) {
            return false;
        }
        self.pending
            .insert(scope.binding, NativeExecutionState::Preparing(scope));
        true
    }

    pub(super) fn advance(&mut self, scope: ExecutionScope) -> bool {
        if scope.sequence <= self.sequence {
            return false;
        }
        self.sequence = scope.sequence;
        !self.is_fenced(scope.binding)
    }

    pub(super) fn is_fenced(&self, binding: u64) -> bool {
        matches!(
            self.pending.get(&binding),
            Some(NativeExecutionState::Fenced)
        )
    }

    pub(super) fn contains(&self, scope: ExecutionScope) -> bool {
        matches!(self.pending.get(&scope.binding), Some(NativeExecutionState::Preparing(current)) if *current == scope)
    }

    pub(super) fn fence(&mut self, binding: u64) {
        self.pending.insert(binding, NativeExecutionState::Fenced);
    }

    pub(super) fn finish(&mut self, scope: ExecutionScope) {
        if self.contains(scope) {
            self.pending.remove(&scope.binding);
        }
    }

    pub(super) fn retire(&mut self, scope: ExecutionScope) -> bool {
        if scope.sequence <= self.sequence {
            return false;
        }
        self.sequence = scope.sequence;
        self.pending.remove(&scope.binding);
        true
    }
}

struct DirectDataSource {
    publisher: crate::fabric::Publisher,
    binding: pulsebeam_rtc::RtpDataChannel,
    high: Option<u64>,
    feedback: Option<crate::fabric::RefreshInbox>,
    layered: Option<Box<(track::UpstreamTrack, Track)>>,
    refresh: Option<crate::fabric::FabricRefresh>,
}

impl DirectDataSource {
    fn publish(&mut self, packet: pulsebeam_rtc::ChannelPacket<'_>, at: Instant) {
        use pulsebeam_core::fabric::{Extension, ExtensionKind, FabricPacket, Header, Profile};
        let mut extensions = arrayvec::ArrayVec::<_, 2>::new();
        if let Some(value) = packet.descriptor {
            extensions.push(Extension {
                kind: ExtensionKind::DependencyDescriptor,
                value,
            });
        }
        if let Some(value) = packet.capture_time {
            extensions.push(Extension {
                kind: ExtensionKind::AbsoluteCaptureTime,
                value,
            });
        }
        let Some(position) = self.high.map_or_else(
            || Some(u64::from(packet.sequence)),
            |high| pulsebeam_core::rtp_serial::extend_u16(packet.sequence, high).ok(),
        ) else {
            return;
        };
        let [a, b, c, d, ..] = position.to_le_bytes();
        let Ok(image) = FabricPacket::new(
            Header {
                profile: Profile::Opaque,
                sequence: u32::from_le_bytes([a, b, c, d]),
                marker: packet.marker,
                timestamp: packet.timestamp,
            },
            &extensions,
            packet.payload,
        ) else {
            return;
        };
        self.high = Some(self.high.map_or(position, |high| high.max(position)));
        if let Some(layer) = self
            .layered
            .as_mut()
            .and_then(|pair| pair.0.by_rid_mut(&None))
        {
            layer
                .monitor
                .observe_primary(at, position, packet.payload.len());
        }
        self.publisher
            .publish(crate::fabric::Packet::local(image.copy_payload(), position, at).into());
    }
}

struct DataPublication {
    channel: crate::media::ChannelId,
    parameters: pulsebeam_proto::data_endpoint::SctpRtpScope,
    facts: wire::DataTrack,
    meta: track::TrackMeta,
    admitted: bool,
    direct: Option<DirectDataSource>,
    enabled: bool,
    installation: pulsebeam_rtc::DataChannelInstallation,
    retiring: bool,
    preparation: Option<Preparation>,
    storage_sequence: u64,
    deadline: Option<Instant>,
}

impl DataPublication {
    fn admit(&mut self) -> bool {
        !std::mem::replace(&mut self.admitted, true)
    }
}

#[derive(Default)]
pub(super) struct NativeData {
    pub(super) stats_pending: bool,
    publications: BTreeMap<u64, DataPublication>,
    pub(super) channels: BTreeMap<crate::media::ChannelId, u64>,
    deadlines: BTreeSet<(Instant, u64)>,
}

impl NativeData {
    pub(super) fn poll_stats(&mut self, now: Instant) {
        self.stats_pending = false;
        for publication in self.publications.values_mut() {
            if let Some(pair) = publication
                .direct
                .as_mut()
                .and_then(|source| source.layered.as_mut())
            {
                pair.0.poll_stats(now);
                self.stats_pending = true;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn publication_installation(
        &self,
        reference: u64,
    ) -> Option<pulsebeam_rtc::DataChannelInstallation> {
        Some(self.publications.get(&reference)?.installation)
    }

    #[cfg(test)]
    pub(super) fn can_write(&self, channel: crate::media::ChannelId) -> bool {
        self.channels
            .get(&channel)
            .and_then(|reference| self.publications.get(reference))
            .is_some_and(|publication| {
                publication.enabled && publication.admitted && !publication.retiring
            })
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadlines.first().map(|(deadline, _)| *deadline)
    }

    fn remove(&mut self, reference: u64) -> Option<DataPublication> {
        let publication = self.publications.remove(&reference)?;
        if self.channels.get(&publication.channel) == Some(&reference) {
            self.channels.remove(&publication.channel);
        }
        if let Some(deadline) = publication.deadline {
            self.deadlines.remove(&(deadline, reference));
        }
        Some(publication)
    }
}

pub(super) use crate::clock::unix_now;

pub(super) fn execution_bytes(label: &str) -> usize {
    // Prepay full B-tree node backing, including sparse-node slack, for every index.
    std::mem::size_of::<(u64, DataPublication)>()
        .saturating_add(std::mem::size_of::<(crate::media::ChannelId, u64)>())
        .saturating_add(std::mem::size_of::<([u8; 16], u64)>())
        .saturating_add(std::mem::size_of::<(u64, u64)>())
        .saturating_add(std::mem::size_of::<(Instant, u64)>())
        .saturating_add(128)
        .saturating_mul(12)
        .saturating_add(Connection::native_execution_metadata_bytes())
        .saturating_add(128)
        .saturating_add(label.len().saturating_mul(4))
}

impl Connection {
    pub(crate) fn native_execution_metadata_bytes() -> usize {
        std::mem::size_of::<(u64, NativeExecutionState)>().saturating_mul(12)
    }

    pub(crate) fn native_data_execution_bytes(label: &str, layered: bool) -> usize {
        let monitor = if layered {
            std::mem::size_of::<(
                track::UpstreamTrack,
                Track,
                track::UpstreamTrackLayer,
                track::TrackLayer,
            )>()
            .saturating_add(1024)
        } else {
            0
        };
        execution_bytes(label).saturating_add(monitor)
    }

    pub(super) fn observe_native_authority(&mut self) {
        if self.native_terminal {
            return;
        }
        let Some(handoff) = &mut self.native_handoff else {
            return;
        };
        if handoff.execution_stopped() {
            self.native_terminal = true;
            // Fence media and topic I/O without blocking the terminal resource datagram.
            self.authorization_expiry =
                pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(0);
            self.quiesce_native_data();
            self.quiesce_native_receivers();
            self.quiesce_native_rtp();
        } else if let Some((revision, expiry)) = handoff.grant_update()
            && revision > self.authorization_revision
        {
            self.authorization_revision = revision;
            self.authorization_expiry = expiry;
        }
    }

    fn quiesce_native_data(&mut self) {
        for publication in std::mem::take(&mut self.native_data)
            .publications
            .into_values()
        {
            let _ = self
                .transport
                .cancel_data_channel_installation(publication.installation);
        }
    }

    pub(super) fn admit_native_preparation(&mut self, work: Preparation) -> bool {
        if self.native_terminal
            || self
                .native_handoff
                .as_ref()
                .is_some_and(EndpointHandoff::execution_stopped)
        {
            return false;
        }
        if !self.native_execution.begin(work.scope()) {
            if !self.native_execution.contains(work.scope()) {
                self.defer_native_preparation(work);
            }
            return false;
        }
        if !self.native_execution_current(work.scope(), unix_now()) {
            self.defer_native_preparation(work);
            return false;
        }
        true
    }

    pub(super) fn native_execution_current(&self, scope: ExecutionScope, now: u64) -> bool {
        self.native_execution.contains(scope) && self.native_scope_authorized(scope, now)
    }

    pub(super) fn native_scope_authorized(&self, scope: ExecutionScope, now: u64) -> bool {
        !self.native_terminal
            && !self
                .native_handoff
                .as_ref()
                .is_some_and(EndpointHandoff::execution_stopped)
            && scope.authorization == self.authorization_revision
            && !self.authorization_expiry.is_expired_at(now)
            && self.disconnect_reason.is_none()
    }

    pub(super) fn native_callback_fenced(&self, binding: u64) -> bool {
        self.native_terminal
            || self
                .native_handoff
                .as_ref()
                .is_some_and(EndpointHandoff::execution_stopped)
            || self.disconnect_reason.is_some()
            || self.native_execution.is_fenced(binding)
    }

    fn native_preparation_storage(&self, work: Preparation) -> Option<u64> {
        self.native_data
            .publications
            .get(&work.reference)
            .map(|publication| publication.storage_sequence)
            .or_else(|| self.native_receivers.storage_sequence(work.reference))
            .or_else(|| {
                self.native_rtp
                    .owns_reference(work.reference)
                    .then_some(work.scope().sequence)
            })
    }

    pub(super) fn defer_native_preparation(&mut self, work: Preparation) {
        self.native_execution.finish(work.scope());
        let deferral = ExecutionDeferral {
            work,
            retained_sequence: self.native_preparation_storage(work),
        };
        if let Some(handoff) = &self.native_handoff
            && !handoff.fact(Fact::Deferral(deferral))
        {
            self.disconnect(DisconnectReason::SignalingOutput);
        }
    }

    pub(super) fn current_native_preparation(&mut self, work: Preparation) -> Option<Preparation> {
        let now = unix_now();
        if !self.native_execution_current(work.scope(), now) {
            self.defer_native_preparation(work);
            return None;
        }
        Some(work)
    }

    pub(super) fn native_preparation_time(&self, work: Preparation) -> Option<u64> {
        let now = unix_now();
        self.native_execution_current(work.scope(), now)
            .then_some(now)
    }

    pub(super) fn finish_native_preparation(&mut self, work: Preparation) -> Option<u64> {
        let Some(now) = self.native_preparation_time(work) else {
            self.defer_native_preparation(work);
            return None;
        };
        self.native_execution.finish(work.scope());
        Some(now)
    }

    pub(super) fn complete_native_preparation(
        &mut self,
        work: Preparation,
        result: Result<ResourceExecution, ExecutionFailure>,
    ) {
        if let Some(now) = self.finish_native_preparation(work) {
            self.record_native_preparation(work, result, now);
        }
    }

    pub(super) fn record_native_preparation(
        &mut self,
        work: Preparation,
        result: Result<ResourceExecution, ExecutionFailure>,
        now: u64,
    ) {
        let released = result.is_err() && self.native_preparation_storage(work).is_none();
        let completion = ExecutionCompletion {
            work,
            result,
            released,
            unix_now: now,
        };
        if let Some(handoff) = &self.native_handoff
            && !handoff.fact(Fact::Completion(completion))
        {
            self.disconnect(DisconnectReason::SignalingOutput);
        }
    }

    pub(super) fn record_native_resource_observation(
        &mut self,
        observation: crate::participant::policy::ResourceObservation,
    ) {
        if let Some(handoff) = &self.native_handoff
            && !handoff.fact(Fact::Resource(observation))
        {
            self.disconnect(DisconnectReason::SignalingOutput);
        }
    }

    pub(super) fn record_native_publication(
        &mut self,
        work: Preparation,
        execution: crate::participant::policy::PublicationExecution,
        now: u64,
    ) {
        self.record_native_preparation(
            work,
            Ok(ResourceExecution::Publication(Box::new(execution))),
            now,
        );
    }

    pub(super) fn execute_native_command(
        &mut self,
        command: ExecutionCommand,
        events: &mut PipelineSinkRef<'_>,
    ) {
        // The controller may have renewed between the turn and this dequeue.
        self.observe_native_authority();
        match command.into_action() {
            ExecutionAction::Prepare { work, resource } => {
                if !self.admit_native_preparation(work) {
                    return;
                }
                let Some(work) = self.current_native_preparation(work) else {
                    return;
                };
                if let Some(publication) = self.native_data.publications.get_mut(&work.reference) {
                    publication.storage_sequence = work.scope().sequence;
                }
                self.native_receivers
                    .transfer_storage(work.reference, work.scope().sequence);
                self.execute_native_resource(work, resource, events);
            }
            ExecutionAction::Retire(scope) => self.apply_native_retirement(scope, events),
            ExecutionAction::Cutoff { reference, success } => {
                self.complete_native_resource_cutoff(reference, success);
            }
        }
    }

    fn execute_native_resource(
        &mut self,
        work: Preparation,
        command: PreparedResource,
        events: &mut PipelineSinkRef<'_>,
    ) {
        let plan = match command {
            PreparedResource::Publication(Publication::Data(plan)) => *plan,
            PreparedResource::Publication(Publication::Rtp(plan)) => {
                self.prepare_native_rtp(work, *plan, events);
                return;
            }
            PreparedResource::Receiver(plan) => {
                self.execute_native_receiver(work, plan, events);
                return;
            }
        };
        let Some(room) = self.scope.joined_room() else {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Invalid.into()));
            return;
        };
        let DataPublicationPlan {
            track_id,
            facts,
            parameters,
            enabled,
        } = plan;
        let Some(channel) = super::super::transport::fabric_data_config(
            pulsebeam_rtc::RtpDirection::Receive,
            parameters,
        )
        .map(|config| config.id) else {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Invalid.into()));
            return;
        };
        if let Some(existing) = self.native_data.publications.get_mut(&work.reference) {
            if existing.channel != channel
                || existing.parameters != parameters
                || existing.facts != facts
                || !existing.admitted
            {
                self.complete_native_preparation(work, Err(ExecutionFailureKind::Conflict.into()));
            } else {
                self.commit_native_data(work, enabled, events);
            }
            return;
        }
        if self.native_data.channels.contains_key(&channel)
            || self.native_receivers.channels.contains_key(&channel)
        {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Conflict.into()));
            return;
        }
        if work.reference == 0 {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Invalid.into()));
            return;
        }
        let installation = match self
            .transport
            .install_fabric_data(pulsebeam_rtc::RtpDirection::Receive, parameters)
        {
            Ok(installation) => installation,
            Err(code) => {
                self.complete_native_preparation(work, Err(code.into()));
                return;
            }
        };
        let reference = work.reference;
        let now = Instant::now();
        let deadline = now.checked_add(Duration::from_secs(30)).unwrap_or(now);
        self.native_data.channels.insert(channel, reference);
        self.native_data.deadlines.insert((deadline, reference));
        self.native_data.publications.insert(
            reference,
            DataPublication {
                channel,
                parameters,
                facts,
                meta: track::TrackMeta {
                    room,
                    id: PublicationKey::Data(entity::PublicationId::mint()),
                    origin: self.participant_id,
                    connection_id: self.connection_id,
                    track_id: Some(track_id),
                },
                admitted: false,
                direct: None,
                enabled,
                installation,
                retiring: false,
                preparation: Some(work),
                storage_sequence: work.scope().sequence,
                deadline: Some(deadline),
            },
        );
    }

    pub(super) fn data_owner(
        &self,
        installation: pulsebeam_rtc::DataChannelInstallation,
    ) -> Option<u64> {
        let channel = installation.channel();
        let reference = *self
            .native_data
            .channels
            .get(&channel)
            .or_else(|| self.native_receivers.channels.get(&channel))?;
        let current = self
            .native_data
            .publications
            .get(&reference)
            .map(|publication| publication.installation)
            .or_else(|| self.native_receivers.channel_installation(reference));
        (current == Some(installation)).then_some(reference)
    }

    pub(super) fn native_data_opened(
        &mut self,
        installation: pulsebeam_rtc::DataChannelInstallation,
        config: pulsebeam_rtc::DataChannelConfig,
        events: &mut PipelineSinkRef<'_>,
    ) {
        let channel = installation.channel();
        let Some(reference) = self.data_owner(installation) else {
            let _ = self
                .transport
                .cancel_data_channel_installation(installation);
            return;
        };
        if self.native_receivers.receivers.contains_key(&reference) {
            self.native_receiver_opened(reference, config, events);
            return;
        }
        let Some(publication) = self.native_data.publications.get_mut(&reference) else {
            return;
        };
        if !matches!(
            self.transport
                .data_channel_installation(publication.installation),
            Some(pulsebeam_rtc::DataChannelInstallationState::Open { .. })
        ) {
            return;
        }
        let expected = super::super::transport::fabric_data_config(
            pulsebeam_rtc::RtpDirection::Receive,
            publication.parameters,
        );
        let Some(binding) = self
            .transport
            .bind_rtp_data(publication.installation, publication.parameters)
            .filter(|_| Some(config) == expected)
        else {
            if publication.admitted {
                self.native_data_closed(channel, events);
            } else {
                self.fail_native_data(reference, ExecutionFailureKind::Conflict);
            }
            return;
        };
        let Some(work) = publication.preparation else {
            return;
        };
        if let Some(deadline) = publication.deadline.take() {
            self.native_data.deadlines.remove(&(deadline, reference));
        }
        let id = publication.meta.id;
        let facts = publication.facts;
        if self.native_preparation_time(work).is_none() {
            self.drop_unpublished_native_data(work);
            return;
        }
        let port = self.publisher_port();
        let Some(actor) = self
            .fabric
            .as_ref()
            .and_then(|fabric| fabric.publication_actor(id, Some(port)))
        else {
            self.fail_native_data(reference, ExecutionFailureKind::Capacity);
            return;
        };
        let (signal, feedback) = (facts.refreshable || facts.require_descriptor)
            .then(|| {
                crate::fabric::RefreshInbox::channel(
                    self.wake.clone(),
                    facts.refreshable,
                    facts.require_descriptor,
                    false,
                )
            })
            .unzip();
        let Some(publisher) = crate::fabric::Emission::opaque(facts).and_then(|emission| {
            actor.create_publisher(
                emission,
                None,
                Some(pulsebeam_proto::data_endpoint::SCTP_PUBLISH_INITIAL_SEQUENCE),
                binding.packet_budget(),
                Some(self.authorization_expiry),
                signal,
            )
        }) else {
            self.fail_native_data(reference, ExecutionFailureKind::Capacity);
            return;
        };
        let Some(publication) = self.native_data.publications.get_mut(&reference) else {
            return;
        };
        let layered = facts.require_descriptor.then(|| {
            let (mut upstream, mut descriptor) = track::new_layered_ssrcs(
                publication.meta.clone(),
                vec![(publication.parameters.ssrc.get().into(), None)],
                Some(facts),
            );
            upstream.monitor.measure_spatial_dd();
            if let Track::Data(track) = &mut descriptor {
                track.fabric_source = Some(publisher.source().incarnation());
            }
            Box::new((upstream, descriptor))
        });
        self.native_data.stats_pending |= layered.is_some();
        publication.direct = Some(DirectDataSource {
            feedback,
            layered,
            refresh: facts
                .refreshable
                .then(|| crate::fabric::FabricRefresh::new(publication.parameters.ssrc)),
            publisher,
            binding,
            high: None,
        });
        let enabled = publication.enabled;
        if !self.commit_native_data(work, enabled, events) {
            self.drop_unpublished_native_data(work);
        } else if let Some((meta, encoding, source)) = self.native_data_direct_source(reference) {
            events.source_ready(meta, encoding, source);
        }
    }

    pub(super) fn native_data_direct_source(
        &self,
        reference: u64,
    ) -> Option<(
        track::TrackMeta,
        crate::fabric::RtpSourceEncoding,
        crate::fabric::Source,
    )> {
        let publication = self.native_data.publications.get(&reference)?;
        let scope = publication.parameters;
        let source = publication.direct.as_ref()?.publisher.source();
        Some((
            publication.meta.clone(),
            crate::fabric::RtpSourceEncoding {
                primary: scope.ssrc.get().into(),
                rid: None,
                payload_type: scope.payload_type.into(),
            },
            source,
        ))
    }

    pub(super) fn direct_data_anchor(
        &self,
        anchor: crate::fabric::PublisherAnchor,
        primary: u32,
    ) -> Option<crate::fabric::PublisherPosition> {
        self.native_data
            .publications
            .iter()
            .find_map(|(&reference, publication)| {
                let source = publication.direct.as_ref()?;
                (publication.parameters.ssrc.get() == primary
                    && anchor.matches(source.publisher.origin())
                    && publication.admitted
                    && !publication.retiring
                    && !self.native_callback_fenced(reference)
                    && self
                        .transport
                        .bind_rtp_data(publication.installation, publication.parameters)
                        .is_some())
                .then_some(crate::fabric::PublisherPosition {
                    sequence: source.high.unwrap_or(0),
                    timing: None,
                    ladder: None,
                })
            })
    }

    pub(crate) fn poll_channel_feedback(&mut self, now: Instant) -> Option<Instant> {
        if !self.fabric_io_authorized() || self.disconnect_reason.is_some() {
            return None;
        }
        let mut deadline: Option<Instant> = None;
        let unix_now = unix_now();
        for (&reference, publication) in &mut self.native_data.publications {
            if !publication.admitted
                || !publication.enabled
                || publication.retiring
                || self.native_execution.is_fenced(reference)
            {
                continue;
            }
            let Some(source) = &mut publication.direct else {
                continue;
            };
            let Some(inbox) = &mut source.feedback else {
                continue;
            };
            if let Some(pair) = &mut source.layered
                && let Some(measurement) = inbox.measurement()
            {
                pair.0.monitor.measure_fabric_dd(
                    publication.parameters.ssrc.get().into(),
                    None,
                    now,
                    measurement.structure,
                    measurement.sample,
                );
            }
            if let Some(refresh) = &mut source.refresh
                && inbox.take(unix_now, || {
                    let Some(until) = refresh.blocked_until(now) else {
                        return false;
                    };
                    deadline = Some(deadline.map_or(until, |at| at.min(until)));
                    true
                })
            {
                refresh.request(now, |_| {
                    self.transport
                        .request_channel_refresh(publication.installation, publication.parameters)
                });
            }
        }
        deadline
    }

    pub(super) fn receive_direct_data(
        &mut self,
        installation: pulsebeam_rtc::DataChannelInstallation,
        message: &[u8],
    ) {
        let Some(&reference) = self.native_data.channels.get(&installation.channel()) else {
            self.receive_channel_feedback(installation, message);
            return;
        };
        let authorized = self.fabric_io_authorized() && !self.native_callback_fenced(reference);
        let Some(publication) = self.native_data.publications.get_mut(&reference) else {
            return;
        };
        let enabled =
            authorized && publication.enabled && publication.admitted && !publication.retiring;
        let Some(source) = &mut publication.direct else {
            return;
        };
        if enabled
            && let Some(pulsebeam_rtc::ChannelMessage::Primary(packet)) = self
                .transport
                .read_rtp_data(source.binding, installation, message)
        {
            if packet.payload.is_empty()
                || source
                    .publisher
                    .source()
                    .emission()
                    .check_packet(
                        publication.facts.require_descriptor,
                        packet.payload.len(),
                        packet.descriptor.is_some(),
                        packet.capture_time.map(<[u8]>::len),
                    )
                    .is_err()
            {
                return;
            }
            source.publish(packet, Instant::now());
        }
    }

    fn commit_native_data(
        &mut self,
        work: Preparation,
        enabled: bool,
        events: &mut PipelineSinkRef<'_>,
    ) -> bool {
        let Some(work) = self.current_native_preparation(work) else {
            return false;
        };
        let Some(source) = self
            .native_data
            .publications
            .get(&work.reference)
            .and_then(|p| p.direct.as_ref())
            .map(|direct| direct.publisher.source().incarnation())
        else {
            return false;
        };
        let Some(now) = self.finish_native_preparation(work) else {
            return false;
        };
        let Some(publication) = self.native_data.publications.get_mut(&work.reference) else {
            return false;
        };
        publication.enabled = enabled;
        publication.preparation = None;
        let first_admission = publication.admit();
        let track = publication
            .direct
            .as_ref()
            .and_then(|source| source.layered.as_ref())
            .map_or_else(
                || Track::opaque(publication.meta.clone(), publication.facts, Some(source)),
                |pair| pair.1.clone(),
            );
        if first_admission {
            events.publish_track(track.clone());
        }
        self.record_native_publication(
            work,
            crate::participant::policy::PublicationExecution {
                track,
                enabled,
                active: false,
            },
            now,
        );
        true
    }

    fn drop_unpublished_native_data(&mut self, work: Preparation) {
        let reference = work.reference;
        if self
            .native_data
            .publications
            .get(&reference)
            .is_some_and(|publication| !publication.admitted)
            && let Some(publication) = self.native_data.remove(reference)
        {
            let _ = self
                .transport
                .cancel_data_channel_installation(publication.installation);
            self.defer_native_preparation(work);
        }
    }

    fn fail_native_data(&mut self, reference: u64, code: ExecutionFailureKind) {
        if self.native_receivers.receivers.contains_key(&reference) {
            self.fail_native_receiver(reference, code);
            return;
        }
        let Some(publication) = self.native_data.remove(reference) else {
            return;
        };
        let _ = self
            .transport
            .cancel_data_channel_installation(publication.installation);
        let release_in_completion = publication
            .preparation
            .is_some_and(|work| work.scope().sequence == publication.storage_sequence);
        if let Some(work) = publication.preparation {
            self.complete_native_preparation(work, Err(code.into()));
        }
        if !release_in_completion {
            self.record_native_resource_observation(
                crate::participant::policy::ResourceObservation::StorageReleased {
                    binding: reference,
                    sequence: publication.storage_sequence,
                },
            );
        }
    }

    pub(super) fn retire_native_data(&mut self, reference: u64, events: &mut PipelineSinkRef<'_>) {
        if self.native_receivers.receivers.contains_key(&reference) {
            self.retire_native_receiver(reference, events);
            return;
        }
        if self
            .native_data
            .publications
            .get(&reference)
            .is_some_and(|publication| publication.retiring)
        {
            return;
        }
        let Some(mut publication) = self.native_data.remove(reference) else {
            self.record_native_resource_observation(
                crate::participant::policy::ResourceObservation::Released { binding: reference },
            );
            return;
        };
        let _ = self
            .transport
            .cancel_data_channel_installation(publication.installation);
        if let Some(work) = publication.preparation.take() {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Retired.into()));
        }
        if publication.admitted {
            let meta = publication.meta.clone();
            publication.direct = None;
            publication.enabled = false;
            publication.deadline = None;
            publication.retiring = true;
            self.native_data.publications.insert(reference, publication);
            events.unpublish_owned_track(meta, reference);
        } else {
            self.record_native_resource_observation(
                crate::participant::policy::ResourceObservation::Released { binding: reference },
            );
        }
    }

    pub(super) fn complete_native_data_cutoff(&mut self, reference: u64, success: bool) {
        if self.native_receivers.receivers.contains_key(&reference) {
            self.complete_native_receiver_cutoff(reference, success);
            return;
        }
        if !self
            .native_data
            .publications
            .get(&reference)
            .is_some_and(|publication| publication.retiring)
        {
            return;
        }
        if !success {
            self.disconnect(DisconnectReason::SignalingOutput);
            return;
        }
        self.native_data.remove(reference);
        self.record_native_resource_observation(
            crate::participant::policy::ResourceObservation::Released { binding: reference },
        );
    }

    pub(super) fn fence_native_data(&mut self, reference: u64) {
        if let Some(publication) = self.native_data.publications.get_mut(&reference) {
            publication.enabled = false;
            publication.direct = None;
        }
    }

    pub(super) fn native_data_closed(
        &mut self,
        channel: crate::media::ChannelId,
        events: &mut PipelineSinkRef<'_>,
    ) {
        let Some(reference) = self
            .native_data
            .channels
            .get(&channel)
            .or_else(|| self.native_receivers.channels.get(&channel))
            .copied()
        else {
            return;
        };
        let installation = self
            .native_data
            .publications
            .get(&reference)
            .map(|publication| publication.installation)
            .or_else(|| self.native_receivers.channel_installation(reference));
        if installation.is_some_and(|installation| {
            matches!(
                self.transport.data_channel_installation(installation),
                Some(
                    pulsebeam_rtc::DataChannelInstallationState::Pending
                        | pulsebeam_rtc::DataChannelInstallationState::Open { .. }
                )
            )
        }) {
            return;
        }
        if let Some(room) = self.native_receivers.pending_fabric_room(reference) {
            events.unsubscribe_owned(reference, room);
            self.fail_native_receiver(reference, ExecutionFailureKind::Conflict);
            return;
        }
        if self
            .native_data
            .publications
            .get(&reference)
            .is_some_and(|publication| !publication.admitted)
            || self
                .native_receivers
                .receivers
                .get(&reference)
                .is_some_and(|receiver| !receiver.opened)
        {
            self.fail_native_data(reference, ExecutionFailureKind::Conflict);
            return;
        }
        self.native_resource_ended(reference);
    }

    pub(super) fn native_data_installation_failed(
        &mut self,
        failed: pulsebeam_rtc::DataChannelInstallation,
    ) {
        let channel = failed.channel();
        let reference = self
            .native_data
            .channels
            .get(&channel)
            .or_else(|| self.native_receivers.channels.get(&channel))
            .copied();
        let Some(reference) = reference else { return };
        let installation = self
            .native_data
            .publications
            .get(&reference)
            .filter(|publication| !publication.admitted)
            .map(|publication| publication.installation)
            .or_else(|| {
                self.native_receivers
                    .receivers
                    .get(&reference)
                    .filter(|receiver| !receiver.opened)
                    .and_then(|receiver| receiver.installation)
            });
        if installation == Some(failed) {
            self.fail_native_data(reference, ExecutionFailureKind::Conflict);
        }
    }

    pub(super) fn expire_native_data(&mut self, now: Instant, events: &mut PipelineSinkRef<'_>) {
        for _ in 0..16 {
            let Some((deadline, reference)) = self
                .native_data
                .deadlines
                .first()
                .into_iter()
                .chain(self.native_receivers.deadlines.first())
                .min()
                .copied()
            else {
                break;
            };
            if deadline > now {
                break;
            }
            if let Some(room) = self.native_receivers.pending_fabric_room(reference) {
                events.unsubscribe_owned(reference, room);
            }
            self.fail_native_data(reference, ExecutionFailureKind::Internal);
        }
        self.evaluate_native_preparations(events);
    }
}
