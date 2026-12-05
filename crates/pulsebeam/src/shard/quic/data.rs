use std::collections::{BTreeMap, VecDeque};
use std::num::{NonZeroU16, NonZeroU32, NonZeroU64};

use pulsebeam_agent_quic::{
    data_bindings::{
        BindingId, Bindings, DataBinding, FabricBinding, FabricOffer, InstallError, PayloadBinding,
    },
    records::{DatagramKind, PictureLossIndication, RtcpSenderReport},
    transport::{
        DatagramAdmission, NativeDatagram,
        framing::{Received, Receiver},
    },
};
use pulsebeam_core::fabric::{MAJOR, Profile};
use pulsebeam_proto::{
    data_endpoint::Delivery,
    state::{self as wire, validation::QuicRtpBinding},
};
use pulsebeam_runtime::time::Instant;

use super::{
    ApplicationOutput, ExecutionAction, ExecutionCompletion, ExecutionDeferral, Fact, Feedback,
    FeedbackOffer, FeedbackResult, Installed, OutputAuthority, OutputResource, ResourceGeneration,
    ShardEvent,
};
use crate::{
    control::native::{
        DataPublication, Preparation, PreparedResource, Publication, QuicRtpPublication,
        ResourceExecution,
    },
    entity::{PublicationId, PublicationKey},
    participant::{
        data_fabric::{QuicDataInput, QuicInstallation},
        media_authority::MediaAuthority,
        policy::{
            ExecutionFailure, ExecutionFailureKind, PublicationExecution, ResourceObservation,
        },
    },
    route::fabric::local::Emission,
    rtp::fabric_ingress::QuicRtpIngress,
    shard::{
        core::ShardCore,
        router::{FabricLocalBranch, FabricSourceHandle},
    },
    track::{Track, TrackMeta},
};

const MAX_PUBLISHERS: usize = 64;

pub(super) struct Publishers {
    bindings: Bindings<PayloadBinding, (FabricSourceHandle, u64)>,
    owned: BTreeMap<u64, Publisher>,
    pending_refresh: Option<((FabricSourceHandle, u32, Instant), OutputAuthority)>,
}

struct Publisher {
    source: FabricSourceHandle,
    binding: PayloadBinding,
    wire: FabricBinding,
    rtp: Option<(wire::QuicRtpParameters, QuicRtpIngress)>,
    retiring: bool,
    execution: PublicationExecution,
    sequence: u64,
    wire_generation: ResourceGeneration,
}

pub(crate) enum FabricInput {
    Packet {
        source: FabricSourceHandle,
        binding: PacketBinding,
        wire: FabricBinding,
        bytes: Box<[u8]>,
        generation: crate::participant::media_authority::MediaAuthority,
    },
    SenderReport {
        source: FabricSourceHandle,
        report: RtcpSenderReport,
        generation: crate::participant::media_authority::MediaAuthority,
    },
    Refresh(FabricLocalBranch, MediaAuthority),
}

#[derive(Clone, Copy)]
pub(crate) enum PacketBinding {
    Data {
        reference: u64,
        binding: DataBinding,
    },
    Rtp(QuicRtpIngress),
}

pub(crate) struct IngressGrants {
    publishers: BTreeMap<NonZeroU16, PublisherInput>,
    refresh: BTreeMap<NonZeroU16, super::receivers::RefreshGrant>,
}

struct PublisherInput {
    source: FabricSourceHandle,
    binding: PacketBinding,
    wire: FabricBinding,
    primary_ssrc: Option<u32>,
    enabled: bool,
    generation: MediaAuthority,
}

#[derive(Default)]
pub(crate) struct Ingress {
    publishers: BTreeMap<NonZeroU16, (PublisherInput, Receiver)>,
    refresh: BTreeMap<NonZeroU16, super::receivers::RefreshGrant>,
}

impl Ingress {
    pub(crate) fn install(&mut self, grants: IngressGrants) {
        let mut previous = std::mem::take(&mut self.publishers);
        self.publishers = grants
            .publishers
            .into_iter()
            .map(|(id, input)| {
                let mut frames = previous
                    .remove(&id)
                    .filter(|(grant, _)| grant.source == input.source)
                    .map_or_else(
                        || Receiver::new(input.wire.framing, id),
                        |(_, frames)| frames,
                    );
                if !input.enabled {
                    frames.discard_active();
                }
                (id, (input, frames))
            })
            .collect();
        self.refresh = grants.refresh;
    }

    pub(crate) fn qualify(
        &mut self,
        datagram: NativeDatagram<'_>,
        now: Instant,
    ) -> Option<FabricInput> {
        match datagram {
            NativeDatagram::Packet { binding, wire } => {
                let (grant, frames) = self.publishers.get_mut(&binding)?;
                if !grant.enabled || !grant.generation.authorizes_now() {
                    return None;
                }
                let bytes = match frames.receive(now.into_std(), wire).ok()?? {
                    Received::Whole(bytes) => Box::from(bytes),
                    Received::Reassembled(bytes) => bytes,
                };
                Some(FabricInput::Packet {
                    source: grant.source,
                    binding: grant.binding,
                    wire: grant.wire,
                    bytes,
                    generation: grant.generation.clone(),
                })
            }
            NativeDatagram::Endpoint(packet) if packet.kind == DatagramKind::Rtcp => {
                if let Ok(report) = RtcpSenderReport::decode(packet.payload) {
                    let (grant, _) = self.publishers.get(&packet.binding)?;
                    (grant.enabled
                        && grant.primary_ssrc == Some(report.ssrc.get())
                        && grant.generation.authorizes_now())
                    .then(|| FabricInput::SenderReport {
                        source: grant.source,
                        report,
                        generation: grant.generation.clone(),
                    })
                } else {
                    let pli = PictureLossIndication::decode(packet.payload).ok()?;
                    let grant = self.refresh.get(&packet.binding)?;
                    (grant.ssrc == pli.media_ssrc && grant.generation.authorizes_now())
                        .then(|| FabricInput::Refresh(grant.branch, grant.generation.clone()))
                }
            }
            NativeDatagram::Endpoint(_) => None,
        }
    }
}

impl Publisher {
    fn output_resource(&self) -> OutputResource {
        OutputResource::Publisher {
            source: self.source,
            sequence: self.sequence,
        }
    }

    fn reliable_live(&self) -> bool {
        !self.retiring
            && self.execution.enabled
            && matches!(self.binding, PayloadBinding::Data(data) if data.format.delivery() == Delivery::Reliable)
    }
}

impl Default for Publishers {
    fn default() -> Self {
        Self {
            bindings: Bindings::new(MAX_PUBLISHERS),
            owned: BTreeMap::new(),
            pending_refresh: None,
        }
    }
}

impl FabricInput {
    pub(super) fn admit(
        self,
        core: &mut ShardCore,
        owner: crate::shard::participants::ParticipantHandle,
        association: NonZeroU64,
        now: Instant,
    ) -> Option<(u64, u64)> {
        match self {
            Self::Packet {
                source,
                binding,
                wire,
                bytes,
                generation,
            } => {
                if !generation.authorizes_now() {
                    return None;
                }
                let packet = wire.agreement.decode(bytes.as_ref()).ok()?;
                match binding {
                    PacketBinding::Data { reference, binding } => core
                        .ingest_quic_data(
                            source,
                            owner,
                            QuicInstallation {
                                association,
                                binding,
                            },
                            QuicDataInput::Packet(&packet),
                            now,
                        )
                        .map(|unit_seq| (reference, unit_seq)),
                    PacketBinding::Rtp(ingress) => {
                        core.ingest_quic_media_packet(source, owner, ingress, &packet, now);
                        None
                    }
                }
            }
            Self::SenderReport {
                source,
                report,
                generation,
            } => {
                if generation.authorizes_now() {
                    core.ingest_quic_sender_report(source, owner, report, now);
                }
                None
            }
            Self::Refresh(branch, generation) => {
                if generation.authorizes_now() {
                    core.request_quic_receiver_refresh(owner, branch);
                }
                None
            }
        }
    }
}

impl Installed {
    pub(super) fn execute(
        &mut self,
        association: NonZeroU64,
        action: ExecutionAction,
        core: &mut ShardCore,
        events: &mut VecDeque<ShardEvent>,
    ) -> bool {
        let fact = match action {
            ExecutionAction::Prepare { work, resource } => {
                let current = core.current_quic_grant(self.connection, self.transport, association);
                if let Some((_, unix_now)) =
                    current.filter(|(grant, _)| grant.revision == work.scope().authorization)
                {
                    let result = match resource {
                        PreparedResource::Publication(Publication::Data(plan)) => {
                            self.prepare_publisher(association, work, *plan, core, events)
                        }
                        PreparedResource::Publication(Publication::QuicRtp(plan)) => {
                            self.prepare_rtp_publisher(association, work, *plan, core, events)
                        }
                        PreparedResource::Receiver(plan) => {
                            self.prepare_receiver(work, plan, core, events)
                        }
                        _ => Err(ExecutionFailureKind::Unsupported.into()),
                    };
                    Fact::Completion(ExecutionCompletion {
                        work,
                        released: result.is_err()
                            && !self.publishers.owned.contains_key(&work.reference)
                            && self.receiver_sequence(work.reference).is_none(),
                        result,
                        unix_now,
                    })
                } else {
                    Fact::Deferral(ExecutionDeferral {
                        work,
                        retained_sequence: self
                            .publishers
                            .owned
                            .get(&work.reference)
                            .map(|value| value.sequence)
                            .or_else(|| self.receiver_sequence(work.reference)),
                    })
                }
            }
            ExecutionAction::Retire(scope) => {
                match self.retire_receiver(scope, core, events) {
                    Some(super::receivers::ReceiverRetirement::Stale) => return true,
                    Some(super::receivers::ReceiverRetirement::Removed) => {
                        return self
                            .handoff
                            .fact(Fact::Resource(ResourceObservation::Released {
                                binding: scope.binding,
                            }));
                    }
                    None => {}
                }
                if let Some(previous) = self.publishers.owned.get_mut(&scope.binding) {
                    if previous.sequence > scope.sequence || previous.retiring {
                        return true;
                    }
                    previous.retiring = true;
                    previous.wire_generation.fence();
                    let meta = previous.execution.track.meta().clone();
                    let _ = self.publishers.bindings.retire(previous.binding);
                    if previous.rtp.is_some() {
                        core.set_quic_media_enabled(previous.source, association, false);
                    }
                    events.push_back(ShardEvent::OwnedTrackUnpublished {
                        meta,
                        reference: scope.binding,
                    });
                    return true;
                }
                Fact::Resource(ResourceObservation::Released {
                    binding: scope.binding,
                })
            }
            ExecutionAction::FailReceiver(scope) => Fact::Resource(ResourceObservation::Released {
                binding: scope.binding,
            }),
        };
        self.handoff.fact(fact)
    }

    fn prepare_publisher(
        &mut self,
        association: NonZeroU64,
        work: Preparation,
        plan: DataPublication,
        core: &mut ShardCore,
        events: &mut VecDeque<ShardEvent>,
    ) -> Result<ResourceExecution, ExecutionFailure> {
        let room = self
            .scope
            .joined_room()
            .ok_or(ExecutionFailureKind::Invalid)?;
        let pulsebeam_proto::state::DataV1Binding::Quic(parameters) = plan.parameters else {
            return Err(ExecutionFailureKind::Unsupported.into());
        };
        let binding =
            DataBinding::from_parameters(parameters).ok_or(ExecutionFailureKind::Invalid)?;
        if let Some(previous) = self.publishers.owned.get_mut(&work.reference) {
            if previous.retiring
                || previous.binding != PayloadBinding::Data(binding)
                || previous.sequence >= work.scope().sequence
            {
                return Err(ExecutionFailureKind::Conflict.into());
            }
            previous.execution.enabled = plan.enabled;
            previous.sequence = work.scope().sequence;
            previous.wire_generation = ResourceGeneration::default();
            return Ok(ResourceExecution::Publication(Box::new(
                previous.execution.clone(),
            )));
        }
        if self.publishers.owned.len() == MAX_PUBLISHERS {
            return Err(ExecutionFailureKind::Capacity.into());
        }
        let peer = self.peer_fabric.ok_or(ExecutionFailureKind::Retired)?;
        let wire = peer
            .bind_data(
                FabricOffer::CURRENT.with_data_record_dd(),
                binding.record_dd,
            )
            .map_err(|_| ExecutionFailureKind::Unsupported)?;
        let emission = Self::publisher_emission(wire)?;
        let publisher = core
            .quic_owner_handle(self.transport)
            .ok_or(ExecutionFailureKind::Retired)?;
        let id = PublicationKey::Data(PublicationId::mint());
        let installation = QuicInstallation {
            association,
            binding,
        };
        let clock = plan
            .capture_clock
            .as_ref()
            .map(|clock| pulsebeam_proto::data_record::Clock {
                id: &clock.id,
                epoch: clock.epoch,
            });
        let (source, incarnation) = core
            .install_quic_data_source(publisher, id, installation, clock, emission)
            .ok_or(ExecutionFailureKind::Capacity)?;
        if let Err(error) = self
            .publishers
            .bindings
            .install(PayloadBinding::Data(binding), (source, work.reference))
        {
            core.retire_quic_publication(id);
            return Err(match error {
                InstallError::Capacity => ExecutionFailureKind::Capacity,
                InstallError::Reused => ExecutionFailureKind::Conflict,
            }
            .into());
        }
        let meta = TrackMeta {
            room,
            id,
            origin: self.participant,
            connection_id: self.connection,
            track_id: Some(plan.track_id),
        };
        let track = Track::native_data_publication(
            meta,
            plan.lane,
            Some(incarnation),
            plan.capture_clock,
            binding.record_dd,
        );
        events.push_back(ShardEvent::TrackPublished(track.clone()));
        let execution = PublicationExecution {
            track,
            data_v1_source: Some(incarnation),
            enabled: plan.enabled,
            active: false,
        };
        self.publishers.owned.insert(
            work.reference,
            Publisher {
                source,
                binding: PayloadBinding::Data(binding),
                wire,
                rtp: None,
                retiring: false,
                sequence: work.scope().sequence,
                execution: execution.clone(),
                wire_generation: ResourceGeneration::default(),
            },
        );
        Ok(ResourceExecution::Publication(Box::new(execution)))
    }

    fn prepare_rtp_publisher(
        &mut self,
        association: NonZeroU64,
        work: Preparation,
        plan: QuicRtpPublication,
        core: &mut ShardCore,
        events: &mut VecDeque<ShardEvent>,
    ) -> Result<ResourceExecution, ExecutionFailure> {
        use crate::{entity::TrackKind, route::fabric::RtpSourceEncoding, track::AudioTrack};
        let kind = match plan.kind {
            TrackKind::Audio => wire::TrackKind::Audio,
            TrackKind::Video => wire::TrackKind::Video,
            _ => return Err(ExecutionFailureKind::Unsupported.into()),
        };
        let room = self
            .scope
            .joined_room()
            .ok_or(ExecutionFailureKind::Invalid)?;
        let prepared = QuicRtpBinding::compile(&plan.parameters, kind)
            .map_err(|_| ExecutionFailureKind::Invalid)?;
        prepared
            .validate_video_dd_direction(true)
            .map_err(|_| ExecutionFailureKind::Invalid)?;
        let binding = PayloadBinding::from(prepared);
        let ingress = crate::rtp::fabric_ingress::QuicRtpIngress::new(prepared)
            .map_err(|_| ExecutionFailureKind::Invalid)?;
        let sequence = work.scope().sequence;
        if let Some(previous) = self.publishers.owned.get_mut(&work.reference) {
            if previous.retiring
                || previous.binding != binding
                || previous.rtp.as_ref().map(|(parameters, _)| parameters) != Some(&plan.parameters)
                || previous.sequence >= sequence
            {
                return Err(ExecutionFailureKind::Conflict.into());
            }
            if !core.set_quic_media_enabled(previous.source, association, plan.enabled) {
                return Err(ExecutionFailureKind::Retired.into());
            }
            previous.execution.enabled = plan.enabled;
            previous.sequence = sequence;
            previous.wire_generation = ResourceGeneration::default();
            return Ok(ResourceExecution::Publication(Box::new(
                previous.execution.clone(),
            )));
        }
        if self.publishers.owned.len() >= MAX_PUBLISHERS {
            return Err(ExecutionFailureKind::Capacity.into());
        }
        let publisher = core
            .quic_owner_handle(self.transport)
            .ok_or(ExecutionFailureKind::Retired)?;
        let id = PublicationKey::new(plan.kind, PublicationId::mint());
        let encoding = RtpSourceEncoding {
            primary: prepared.ssrc().get().into(),
            rid: None,
            payload_type: prepared.payload_type().into(),
        };
        let (wire, emission) = self.publisher_wire(ingress.profile(), prepared.video_dd())?;
        let (source, incarnation) = core
            .install_quic_rtp_source(publisher, id, association, plan.enabled, encoding, emission)
            .ok_or(ExecutionFailureKind::Capacity)?;
        if let Err(error) = self
            .publishers
            .bindings
            .install(binding, (source, work.reference))
        {
            core.retire_quic_publication(id);
            return Err(match error {
                InstallError::Capacity => ExecutionFailureKind::Capacity,
                InstallError::Reused => ExecutionFailureKind::Conflict,
            }
            .into());
        }
        let meta = TrackMeta {
            room,
            id,
            origin: self.participant,
            connection_id: self.connection,
            track_id: Some(plan.track_id),
        };
        let format = Some(prepared.format().clone());
        let track = if plan.kind == TrackKind::Audio {
            Track::Audio(AudioTrack {
                meta: meta.clone(),
                format,
            })
        } else {
            let mut track = Track::video(
                meta.clone(),
                vec![crate::track::TrackLayer {
                    meta: meta.clone(),
                    rid: None,
                    encoding: crate::track::SourceEncoding::Rid(None),
                    quality: crate::track::LayerQuality::Low,
                }],
            );
            if let Track::Video(video) = &mut track {
                video.format = format;
                video.guarantees_video_dd = prepared.video_dd() == Some(wire::QuicVideoDd::Emit);
                video.av1_whole_source = prepared.video_dd() == Some(wire::QuicVideoDd::Absent)
                    && prepared.format().mime_type == "video/av1";
            }
            track
        };
        core.attach_quic_spatial_monitor(source, &track);
        events.push_back(ShardEvent::TrackPublished(track.clone()));
        events.push_back(ShardEvent::LocalFabricRtpSourceReady {
            meta,
            encoding,
            incarnation,
            emission,
        });
        let execution = PublicationExecution {
            track,
            data_v1_source: None,
            enabled: plan.enabled,
            active: false,
        };
        self.publishers.owned.insert(
            work.reference,
            Publisher {
                source,
                binding,
                wire,
                rtp: Some((plan.parameters, ingress)),
                retiring: false,
                execution: execution.clone(),
                sequence,
                wire_generation: ResourceGeneration::default(),
            },
        );
        Ok(ResourceExecution::Publication(Box::new(execution)))
    }

    pub(super) fn stage_publisher_refresh(
        &mut self,
        association: NonZeroU64,
        core: &mut ShardCore,
        now: Instant,
        output: &mut ApplicationOutput,
    ) -> bool {
        let Some(revision) = self.output_revision(association, core) else {
            return false;
        };
        let Some(owner) = core.quic_owner_handle(self.transport) else {
            return false;
        };
        let pending = self.publishers.pending_refresh.take();
        let Some((source, ssrc, at)) = pending
            .map(|(request, _)| request)
            .or_else(|| core.pop_quic_publisher_refresh(owner))
        else {
            return false;
        };
        if now.saturating_duration_since(at) >= crate::track::KEYFRAME_DEBOUNCE {
            return true;
        }
        let Some((binding, resource)) = self.publishers.owned.values().find_map(|publisher| {
            let PayloadBinding::Rtp { id, .. } = publisher.binding else {
                return None;
            };
            let (parameters, ingress) = publisher.rtp.as_ref()?;
            (publisher.source == source
                && !publisher.retiring
                && publisher.execution.enabled
                && matches!(ingress.profile(), Profile::H264 | Profile::Vp9)
                && parameters.primary_ssrc == ssrc)
                .then_some((id, publisher.output_resource()))
        }) else {
            return true;
        };
        let authority = OutputAuthority { revision, resource };
        if pending.is_some_and(|(_, previous)| previous != authority) {
            return true;
        }
        let Some(media_ssrc) = NonZeroU32::new(ssrc) else {
            return true;
        };
        self.publishers.pending_refresh = Some(((source, ssrc, at), authority));
        output.feedback = Some(FeedbackOffer {
            binding,
            authority,
            body: Feedback::Refresh(PictureLossIndication {
                sender_ssrc: 0,
                media_ssrc,
            }),
            deadline: at
                .checked_add(crate::track::KEYFRAME_DEBOUNCE)
                .unwrap_or(at),
        });
        false
    }

    pub(super) fn settle_feedback(&mut self, result: FeedbackResult) -> bool {
        match result.offer.body {
            Feedback::Refresh(_) => {
                if self
                    .publishers
                    .pending_refresh
                    .is_some_and(|(_, tag)| tag == result.offer.authority)
                    && !matches!(
                        result.result,
                        Err(DatagramAdmission::ControlTurn | DatagramAdmission::Full)
                    )
                {
                    self.publishers.pending_refresh = None;
                }
                !matches!(result.result, Err(DatagramAdmission::Full))
            }
            Feedback::SenderReport(_) => false,
        }
    }

    fn publisher_wire(
        &self,
        profile: Profile,
        video_dd: Option<wire::QuicVideoDd>,
    ) -> Result<(FabricBinding, Emission), ExecutionFailure> {
        let peer = self.peer_fabric.ok_or(ExecutionFailureKind::Retired)?;
        let wire = peer
            .bind_rtp_publisher(
                FabricOffer::CURRENT,
                profile,
                video_dd.map(|dd| dd == wire::QuicVideoDd::Emit),
            )
            .map_err(|_| ExecutionFailureKind::Unsupported)?;
        let mut emission = Self::publisher_emission(wire)?;
        if profile == Profile::Av1 && video_dd == Some(wire::QuicVideoDd::Emit) {
            emission = emission
                .with_required_av1_dd()
                .ok_or(ExecutionFailureKind::Invalid)?;
        }
        Ok((wire, emission))
    }

    fn publisher_emission(wire: FabricBinding) -> Result<Emission, ExecutionFailure> {
        Emission::from_wire_profile(
            wire.agreement.profile() as u8,
            wire.agreement.extension_mask(),
            MAJOR,
            wire.agreement.revision(),
        )
        .ok_or_else(|| ExecutionFailureKind::Invalid.into())
    }

    pub(super) fn ingress_grants(&self) -> IngressGrants {
        let publishers = self
            .publishers
            .owned
            .iter()
            .filter_map(|(&reference, publisher)| {
                if publisher.retiring {
                    return None;
                }
                let binding = match publisher.binding {
                    PayloadBinding::Data(binding) => PacketBinding::Data { reference, binding },
                    PayloadBinding::Rtp { .. } => PacketBinding::Rtp(publisher.rtp.as_ref()?.1),
                };
                Some((
                    publisher.binding.binding_id(),
                    PublisherInput {
                        source: publisher.source,
                        binding,
                        wire: publisher.wire,
                        primary_ssrc: publisher
                            .rtp
                            .as_ref()
                            .map(|(params, _)| params.primary_ssrc),
                        enabled: publisher.execution.enabled,
                        generation: publisher.wire_generation.authority.clone(),
                    },
                ))
            })
            .collect();
        IngressGrants {
            publishers,
            refresh: self.receiver_refresh_grants(),
        }
    }

    pub(super) fn publisher_wire_authority(
        &self,
        source: FabricSourceHandle,
        sequence: u64,
    ) -> Option<&crate::participant::media_authority::MediaAuthority> {
        self.publishers
            .owned
            .values()
            .find(|publisher| {
                publisher.source == source
                    && publisher.sequence == sequence
                    && !publisher.retiring
                    && publisher.execution.enabled
            })
            .map(|publisher| &publisher.wire_generation.authority)
    }

    pub(super) fn publisher_authority(&self, reference: u64) -> Option<OutputResource> {
        Some(self.publishers.owned.get(&reference)?.output_resource())
    }

    pub(super) fn publisher_admission(
        &self,
        reference: u64,
        unit_seq: u64,
    ) -> Option<(Vec<u8>, OutputResource)> {
        use pulsebeam_proto::{data_control::PublisherBinding, state::codec};
        let publisher = self.publishers.owned.get(&reference)?;
        if publisher.retiring || !publisher.execution.enabled {
            return None;
        }
        let source = publisher.execution.data_v1_source?;
        let frame = crate::participant::data_fabric::publisher_admission_observation(
            reference,
            PublisherBinding { source },
            unit_seq,
        )
        .ok()?;
        Some((
            codec::encode_data_control(&frame).ok()?,
            publisher.output_resource(),
        ))
    }

    pub(super) fn publisher_control(
        &self,
        source: FabricSourceHandle,
        record: pulsebeam_proto::data_control::publisher_observation::Record,
    ) -> Option<(Vec<u8>, OutputResource)> {
        use pulsebeam_proto::{data_control::PublisherBinding, state::codec};
        let (&owned, publisher) = self
            .publishers
            .owned
            .iter()
            .find(|(_, publisher)| publisher.source == source && publisher.reliable_live())?;
        let endpoint = PublisherBinding {
            source: publisher.execution.data_v1_source?,
        };
        let frame =
            crate::participant::data_fabric::publisher_observation(owned, endpoint, record).ok()?;
        Some((
            codec::encode_data_control(&frame).ok()?,
            publisher.output_resource(),
        ))
    }

    pub(super) fn receive_publisher_control(
        &self,
        association: NonZeroU64,
        frame: pulsebeam_proto::state::OwnedDataControl,
        core: &mut ShardCore,
        now: Instant,
    ) {
        use pulsebeam_proto::data_control::PublisherBinding;
        if self.handoff.execution_stopped()
            || core
                .current_quic_grant(self.connection, self.transport, association)
                .is_none()
        {
            return;
        }
        let Some(publisher) = self
            .publishers
            .owned
            .get(&frame.owned)
            .filter(|publisher| publisher.reliable_live())
        else {
            return;
        };
        let Some(incarnation) = publisher.execution.data_v1_source else {
            return;
        };
        let Some(demand) = crate::participant::data_fabric::decode_original_unavailable(
            PublisherBinding {
                source: incarnation,
            },
            &frame.record,
        ) else {
            return;
        };
        if let Some(owner) = core.quic_owner_handle(self.transport) {
            core.settle_quic_original_unavailable(publisher.source, owner, demand, now);
        }
    }

    pub(super) fn publication_cutoff_result(&mut self, reference: u64, success: bool) {
        if !self
            .publishers
            .owned
            .get(&reference)
            .is_some_and(|publisher| publisher.retiring)
        {
            return;
        }
        if success {
            self.publishers.owned.remove(&reference);
            self.failed |= !self
                .handoff
                .fact(Fact::Resource(ResourceObservation::Released {
                    binding: reference,
                }));
        } else {
            self.failed = true;
        }
    }

    pub(super) fn retire_publishers(&self, core: &mut ShardCore) {
        for publisher in self.publishers.owned.values() {
            publisher.wire_generation.fence();
            core.retire_quic_publication(publisher.execution.track.id());
        }
    }
}
