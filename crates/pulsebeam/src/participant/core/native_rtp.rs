use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::control::native::Preparation;
use crate::control::native::RtpPublication as RtpPublicationPlan;
use crate::participant::policy::{ExecutionFailureKind, PublicationExecution};
#[cfg(test)]
use pulsebeam_proto::state as wire;
use pulsebeam_rtc::{CompiledRtpBinding, CompiledRtpConfigurationPatch};

#[cfg(test)]
mod tests;

struct RtpPublication {
    track: Track,
    slot: Option<UpstreamSlotKey>,
    binding: CompiledRtpBinding,
    fabric_dd_video: bool,
    enabled: bool,
    demanded: bool,
    retiring: bool,
    fanout: Option<TrackHandle>,
}

#[derive(Default)]
pub(super) struct NativeRtp {
    publications: BTreeMap<u64, RtpPublication>,
    tracks: BTreeMap<[u8; 16], u64>,
    mids: BTreeMap<Mid, u64>,
    ssrcs: BTreeMap<u32, u64>,
    active: BTreeSet<u64>,
}

impl NativeRtp {
    pub(super) fn owns_reference(&self, reference: u64) -> bool {
        self.publications.contains_key(&reference)
    }

    pub(super) fn owns_encoding(&self, ssrc: u32) -> bool {
        self.ssrcs.contains_key(&ssrc)
    }

    fn publication_for_ssrc(&self, ssrc: u32) -> Option<&RtpPublication> {
        self.publications.get(self.ssrcs.get(&ssrc)?)
    }

    pub(super) fn requires_dd_fabric(&self, ssrc: u32) -> bool {
        self.publication_for_ssrc(ssrc)
            .is_some_and(|publication| publication.fabric_dd_video)
    }

    pub(super) fn fabric_measurement_slot(&self, ssrc: u32) -> Option<UpstreamSlotKey> {
        let source = self.publication_for_ssrc(ssrc)?;
        if source.fabric_dd_video && source.enabled && source.demanded && !source.retiring {
            source.slot
        } else {
            None
        }
    }

    pub(super) fn ingress_route(
        &self,
        ssrc: u32,
        mid: Mid,
        rid: Option<crate::media::Rid>,
    ) -> Option<IncomingRtpRoute> {
        let source = self.active_source(ssrc)?;
        Some(IncomingRtpRoute {
            #[cfg(test)]
            ssrc: ssrc.into(),
            mid,
            rid,
            encoding: crate::track::SourceEncoding::Ssrc(ssrc.into()),
            upstream_slot: source.slot?,
            publication_id: source.track.id(),
            fanout: source.fanout,
        })
    }

    fn active_source(&self, ssrc: u32) -> Option<&RtpPublication> {
        let source = self.publication_for_ssrc(ssrc)?;
        (source.enabled && source.demanded && !source.retiring && source.fanout.is_some())
            .then_some(source)
    }

    pub(super) fn admits_ingress(
        &self,
        ssrc: u32,
        publication: PublicationKey,
        fanout: TrackHandle,
    ) -> bool {
        self.active_source(ssrc)
            .is_some_and(|source| source.track.id() == publication && source.fanout == Some(fanout))
    }

    pub(super) fn source_fanout(&self, publication: PublicationKey) -> Option<TrackHandle> {
        let source = self
            .publications
            .get(self.tracks.get(publication.as_bytes())?)?;
        (source.track.id() == publication && !source.retiring)
            .then_some(source.fanout)
            .flatten()
    }

    pub(super) fn bind_source(&mut self, track: PublicationKey, handle: TrackHandle) -> bool {
        let Some(reference) = self.tracks.get(track.as_bytes()).copied() else {
            return false;
        };
        let Some(source) = self.publications.get_mut(&reference) else {
            return false;
        };
        if source.track.id() != track {
            return false;
        }
        source.fanout = Some(handle);
        true
    }

    pub(super) fn keyframe_mid(
        &self,
        track: PublicationKey,
        encoding: crate::track::SourceEncoding,
    ) -> Option<Mid> {
        let source = self.publications.get(self.tracks.get(track.as_bytes())?)?;
        if source.track.id() != track
            || !source.enabled
            || !source.demanded
            || source.retiring
            || !source
                .binding
                .description()
                .encodings
                .iter()
                .any(|bound| matches!(encoding, crate::track::SourceEncoding::Ssrc(ssrc) if bound.primary == *ssrc))
        {
            return None;
        }
        Mid::new(&source.binding.description().mid).ok()
    }

    pub(super) fn poll_stats(&self, upstream: &mut UpstreamAllocator, now: Instant) {
        for reference in &self.active {
            if let Some(source) = self.publications.get(reference)
                && let Some(track) = source.slot.and_then(|slot| upstream.track_mut(slot))
            {
                track.poll_stats(now);
            }
        }
    }

    fn detach(&mut self, reference: u64) -> Option<(PublicationKey, Option<TrackHandle>)> {
        let source = self.publications.get_mut(&reference)?;
        self.active.remove(&reference);
        let publication_id = source.track.id();
        if self.tracks.get(publication_id.as_bytes()) == Some(&reference) {
            self.tracks.remove(publication_id.as_bytes());
        }
        if let Ok(mid) = Mid::new(&source.binding.description().mid)
            && self.mids.get(&mid) == Some(&reference)
        {
            self.mids.remove(&mid);
        }
        for encoding in &source.binding.description().encodings {
            if self.ssrcs.get(&encoding.primary) == Some(&reference) {
                self.ssrcs.remove(&encoding.primary);
            }
        }
        Some((publication_id, source.fanout.take()))
    }
}

fn execution_bytes(spec_bytes: usize, encodings: usize) -> usize {
    // Prepay sparse B-tree/hash backing, monitor state, transport encoding caches
    // and cloned immutable binding/descriptor storage, including cutoff retention.
    std::mem::size_of::<RtpPublication>()
        .saturating_add(std::mem::size_of::<(
            usize,
            crate::participant::upstream::UpstreamSlot,
        )>())
        .saturating_add(std::mem::size_of::<((u8, [u8; 16]), UpstreamSlotKey)>())
        .saturating_add(std::mem::size_of::<((u8, [u8; 16]), TrackHandle)>())
        .saturating_add(std::mem::size_of::<(u64, PublicationKey)>())
        .saturating_add(256)
        .saturating_mul(12)
        .saturating_add(
            encodings.saturating_mul(
                std::mem::size_of::<track::UpstreamTrackLayer>()
                    .saturating_add(std::mem::size_of::<track::TrackLayer>())
                    .saturating_add(1024)
                    .saturating_mul(12),
            ),
        )
        .saturating_add(spec_bytes.saturating_mul(16))
        .saturating_add(Connection::native_execution_metadata_bytes())
}

impl RtpPublication {
    fn whole_source_fabric_profile(&self) -> Option<pulsebeam_core::fabric::Profile> {
        let description = self.binding.description();
        let [_] = description.encodings.as_slice() else {
            return None;
        };
        if self.fabric_dd_video {
            return None;
        }
        crate::control::rtp::fabric_profile(&description.codec.parameters)
    }
}

impl Connection {
    pub(crate) fn prepare_local_rtp_ingress(
        &self,
        publication: PublicationKey,
        fanout: TrackHandle,
    ) -> Option<(crate::track::TrackMeta, RtpIngressShadow)> {
        let source = self.fabric_publication(publication, fanout)?;
        let profile = source.whole_source_fabric_profile()?;
        let [encoding] = source.binding.description().encodings.as_slice() else {
            return None;
        };
        let binding = self.fabric_encoding_binding(source, encoding)?;
        let ingress = RtpIngressShadow::bind_local_endpoint(profile, binding)?;
        Some((source.track.meta().clone(), ingress))
    }

    pub(crate) fn prepare_dd_fabric_ingress(
        &self,
        publication: PublicationKey,
        fanout: TrackHandle,
    ) -> Option<(
        crate::track::TrackMeta,
        arrayvec::ArrayVec<RtpIngressShadow, { crate::track::MAX_SIMULCAST_LAYERS }>,
    )> {
        let source = self.fabric_publication(publication, fanout)?;
        let description = source.binding.description();
        if !source.fabric_dd_video {
            return None;
        }
        let mut ingresses = arrayvec::ArrayVec::new();
        for encoding in &description.encodings {
            let binding = self.fabric_encoding_binding(source, encoding)?;
            ingresses
                .try_push(RtpIngressShadow::bind_dd_encoding(binding)?)
                .ok()?;
        }
        Some((source.track.meta().clone(), ingresses))
    }

    fn fabric_publication(
        &self,
        publication: PublicationKey,
        fanout: TrackHandle,
    ) -> Option<&RtpPublication> {
        if self.authorization_expiry.is_none() || !self.fabric_io_authorized() {
            return None;
        }
        let source = self
            .native_rtp
            .publications
            .get(self.native_rtp.tracks.get(publication.as_bytes())?)?;
        (!source.retiring && source.track.id() == publication && source.fanout == Some(fanout))
            .then_some(source)
    }

    fn fabric_encoding_binding<'a>(
        &'a self,
        source: &RtpPublication,
        encoding: &pulsebeam_rtc::RtpEncoding,
    ) -> Option<pulsebeam_rtc::RtpReceiveBinding<'a>> {
        if self.media_ingress.contains_key(&encoding.primary) {
            return None;
        }
        let description = source.binding.description();
        let binding = self.transport.rtp_receive_binding(encoding.primary)?;
        (binding.mid == description.mid
            && binding.rid == encoding.rid.as_deref()
            && binding.primary_ssrc == encoding.primary
            && binding.primary_codec.payload_type == description.codec.payload_type
            && binding.repair_payload_type == description.codec.repair_payload_type
            && binding.declared_repair_ssrc == encoding.repair)
            .then_some(binding)
    }

    pub(crate) fn native_rtp_execution_bytes(spec_bytes: usize, encodings: usize) -> usize {
        execution_bytes(spec_bytes, encodings)
    }

    pub(super) fn prepare_native_rtp(
        &mut self,
        work: Preparation,
        plan: RtpPublicationPlan,
        events: &mut impl ParticipantSink,
    ) {
        let Some(work) = self.current_native_preparation(work) else {
            return;
        };
        let Some(room) = self.scope.joined_room() else {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Invalid.into()));
            return;
        };
        let RtpPublicationPlan {
            track_id,
            kind,
            mut binding,
            format,
            byte_record_lane,
            fabric_dd_video,
            enabled,
        } = plan;
        tracing::debug!(
            connection_id = %self.connection_id,
            reference = work.reference,
            ?kind,
            "native RTP publication preparation"
        );
        let reference = work.reference;
        if let Some(source) = self.native_rtp.publications.get(&reference) {
            let active = enabled && source.demanded;
            binding.set_active(active);
            let previous = source.binding.clone();
            let track = source.track.clone();
            if let Err(error) = self
                .transport
                .update_compiled_rtp(CompiledRtpConfigurationPatch {
                    inbound: vec![binding.clone()],
                    ..Default::default()
                })
            {
                self.complete_native_preparation(
                    work,
                    Err(ExecutionFailureKind::from(error).into()),
                );
                return;
            }
            let execution = PublicationExecution {
                data_v1_source: None,
                track,
                enabled,
                active,
            };
            if let Some(now) = self.finish_native_preparation(work) {
                if let Some(source) = self.native_rtp.publications.get_mut(&reference) {
                    source.enabled = enabled;
                    source.binding = binding;
                }
                if active {
                    self.native_rtp.active.insert(reference);
                } else {
                    self.native_rtp.active.remove(&reference);
                }
                if !active {
                    self.discard_native_keyframes(reference);
                }
                self.record_native_publication(work, execution, now);
            } else if self
                .transport
                .update_compiled_rtp(CompiledRtpConfigurationPatch {
                    inbound: vec![previous],
                    ..Default::default()
                })
                .is_err()
            {
                self.disconnect(DisconnectReason::SignalingOutput);
            }
            return;
        }
        if reference == 0 {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Invalid.into()));
            return;
        }
        let Ok(mid) = Mid::new(&binding.description().mid) else {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Unsupported.into()));
            return;
        };
        if self.native_rtp.mids.contains_key(&mid)
            || binding
                .description()
                .encodings
                .iter()
                .any(|encoding| self.native_rtp.ssrcs.contains_key(&encoding.primary))
        {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::Conflict.into()));
            return;
        }
        let video_encodings = match kind {
            TrackKind::Audio | TrackKind::Data => None,
            TrackKind::Video => {
                let encodings = binding
                    .description()
                    .encodings
                    .iter()
                    .map(|encoding| {
                        encoding
                            .rid
                            .as_deref()
                            .map(crate::media::Rid::new)
                            .transpose()
                            .map(|rid| (encoding.primary.into(), rid))
                    })
                    .collect::<Result<Vec<_>, _>>();
                let Ok(encodings) = encodings else {
                    self.complete_native_preparation(
                        work,
                        Err(ExecutionFailureKind::Unsupported.into()),
                    );
                    return;
                };
                Some(encodings)
            }
        };
        if let Err(error) = self
            .transport
            .update_compiled_rtp(CompiledRtpConfigurationPatch {
                inbound: vec![binding.clone()],
                ..Default::default()
            })
        {
            self.complete_native_preparation(work, Err(ExecutionFailureKind::from(error).into()));
            return;
        }
        let Some(now) = self.native_preparation_time(work) else {
            if self
                .transport
                .update_compiled_rtp(CompiledRtpConfigurationPatch {
                    remove_encodings: binding
                        .description()
                        .encodings
                        .iter()
                        .map(|encoding| encoding.primary)
                        .collect(),
                    ..Default::default()
                })
                .is_err()
            {
                self.disconnect(DisconnectReason::SignalingOutput);
            } else {
                self.defer_native_preparation(work);
            }
            return;
        };
        let meta = track::TrackMeta {
            room,
            id: PublicationKey::new(kind, entity::PublicationId::mint()),
            origin: self.participant_id,
            connection_id: self.connection_id,
            track_id: Some(track_id),
        };
        let registered = if let Some(lane) = byte_record_lane {
            Some((None, Track::byte_record(meta, lane, None)))
        } else {
            self.upstream
                .insert_managed_track(mid, kind, || {
                    let (mut upstream, mut track) = match video_encodings {
                        Some(encodings) => track::new_video_ssrcs(mid, meta, encodings),
                        None => track::new_audio(mid, meta),
                    };
                    match &mut track {
                        Track::Audio(audio) => audio.format = format,
                        Track::Video(video) => {
                            video.format = format;
                            video.guarantees_video_dd = fabric_dd_video;
                            if video.uses_spatial_dd() {
                                upstream.monitor.measure_spatial_dd();
                            }
                        }
                        Track::Data(_) => {}
                    }
                    (upstream, track)
                })
                .map(|(slot, track)| (Some(slot), track))
        };
        let Some((slot, track)) = registered else {
            if self
                .transport
                .update_compiled_rtp(CompiledRtpConfigurationPatch {
                    remove_encodings: binding
                        .description()
                        .encodings
                        .iter()
                        .map(|encoding| encoding.primary)
                        .collect(),
                    ..Default::default()
                })
                .is_err()
            {
                self.disconnect(DisconnectReason::SignalingOutput);
            } else {
                self.complete_native_preparation(work, Err(ExecutionFailureKind::Conflict.into()));
            }
            return;
        };
        self.native_execution.finish(work.scope());
        let id = track.id();
        self.native_rtp.tracks.insert(*id.as_bytes(), reference);
        self.native_rtp.mids.insert(mid, reference);
        for encoding in &binding.description().encodings {
            self.native_rtp.ssrcs.insert(encoding.primary, reference);
        }
        self.native_rtp.publications.insert(
            reference,
            RtpPublication {
                track: track.clone(),
                slot,
                binding,
                fabric_dd_video,
                enabled,
                demanded: false,
                retiring: false,
                fanout: None,
            },
        );
        tracing::debug!(
            connection_id = %self.connection_id,
            reference,
            track = ?id,
            "native RTP publication advertised"
        );
        events.publish_track(track.clone());
        self.record_native_publication(
            work,
            PublicationExecution {
                data_v1_source: None,
                track,
                enabled,
                active: false,
            },
            now,
        );
    }

    pub(crate) fn native_rtp_demand(&mut self, track: PublicationKey, demanded: bool) {
        let Some(reference) = self.native_rtp.tracks.get(track.as_bytes()).copied() else {
            return;
        };
        let Some(source) = self.native_rtp.publications.get(&reference) else {
            return;
        };
        if source.track.id() != track {
            return;
        }
        let active = source.enabled && demanded;
        for encoding in &source.binding.description().encodings {
            if encoding.active == active {
                continue;
            }
            if self
                .transport
                .set_rtp_encoding_active(encoding.primary, active)
                .is_err()
            {
                self.disconnect(DisconnectReason::SignalingOutput);
                return;
            }
            if active && track.kind() != TrackKind::Data {
                // The transport deliberately ignored RTP while undemanded.
                if let Some(binding) = self.media_ingress.get_mut(&encoding.primary) {
                    binding.loss_measurement = FabricLossMeasurement::AwaitingPrimary;
                }
                if let Some(track) = source.slot.and_then(|slot| self.upstream.track_mut(slot)) {
                    track.monitor.restart_fabric_loss_window(
                        encoding.primary.into(),
                        self.transport.clock(),
                    );
                }
            }
        }
        if let Some(source) = self.native_rtp.publications.get_mut(&reference) {
            source.demanded = demanded;
            source.binding.set_active(active);
        }
        if active {
            self.native_rtp.active.insert(reference);
        } else {
            self.native_rtp.active.remove(&reference);
            self.discard_native_keyframes(reference);
        }
        if track.kind() != TrackKind::Data {
            self.record_native_resource_observation(
                crate::participant::policy::ResourceObservation::Activity {
                    binding: reference,
                    active,
                },
            );
        }
    }

    fn discard_native_keyframes(&mut self, reference: u64) {
        let Some(source) = self.native_rtp.publications.get(&reference) else {
            return;
        };
        let Ok(mid) = Mid::new(&source.binding.description().mid) else {
            return;
        };
        self.transport.discard_keyframes(mid);
        for encoding in &source.binding.description().encodings {
            let encoding = crate::track::SourceEncoding::Ssrc(encoding.primary.into());
            self.last_keyframe_request.remove(&(mid, encoding));
            self.pending_keyframe_requests.remove(&(mid, encoding));
        }
    }

    pub(super) fn quiesce_native_rtp(&mut self) {
        let mut remove_encodings = BTreeSet::new();
        self.pending_keyframe_requests.clear();
        self.last_keyframe_request.clear();
        for source in std::mem::take(&mut self.native_rtp)
            .publications
            .into_values()
        {
            if let Some(handle) = source.fanout {
                self.upstream.unbind_track_handle(source.track.id(), handle);
            }
            if !source.retiring {
                for encoding in &source.binding.description().encodings {
                    self.transport.retire_encoding(encoding.primary);
                    remove_encodings.insert(encoding.primary);
                }
            }
        }
        if !remove_encodings.is_empty()
            && self
                .transport
                .update_compiled_rtp(CompiledRtpConfigurationPatch {
                    remove_encodings,
                    ..Default::default()
                })
                .is_err()
        {
            self.disconnect(DisconnectReason::SignalingOutput);
        }
    }

    pub(super) fn apply_native_retirement(
        &mut self,
        scope: crate::participant::policy::ExecutionScope,
        events: &mut impl ParticipantSink,
    ) {
        if !self.native_execution.retire(scope) {
            return;
        }
        let reference = scope.binding;
        if !self.native_rtp.publications.contains_key(&reference) {
            self.retire_native_data(reference, events);
            return;
        }
        if self
            .native_rtp
            .publications
            .get(&reference)
            .is_some_and(|source| source.retiring)
        {
            return;
        }
        self.discard_native_keyframes(reference);
        self.detach_native_rtp(reference);
        let Some(source) = self.native_rtp.publications.get_mut(&reference) else {
            return;
        };
        source.retiring = true;
        source.enabled = false;
        let remove_encodings = source
            .binding
            .description()
            .encodings
            .iter()
            .map(|encoding| encoding.primary)
            .collect();
        let meta = source.track.meta().clone();
        for encoding in &source.binding.description().encodings {
            self.transport.retire_encoding(encoding.primary);
        }
        if self
            .transport
            .update_compiled_rtp(CompiledRtpConfigurationPatch {
                remove_encodings,
                ..Default::default()
            })
            .is_err()
        {
            self.disconnect(DisconnectReason::SignalingOutput);
            return;
        }
        events.unpublish_owned_track(meta, reference);
    }

    fn detach_native_rtp(&mut self, reference: u64) {
        if let Some((track, Some(handle))) = self.native_rtp.detach(reference) {
            self.upstream.unbind_track_handle(track, handle);
        }
    }

    pub(super) fn fence_native_resource(&mut self, reference: u64) {
        self.native_execution.fence(reference);
        self.fence_native_data(reference);
        self.fence_native_receiver(reference);
        self.discard_native_keyframes(reference);
        self.detach_native_rtp(reference);
        if let Some(source) = self.native_rtp.publications.get_mut(&reference) {
            source.enabled = false;
            for encoding in &source.binding.description().encodings {
                self.transport.retire_encoding(encoding.primary);
            }
        }
    }

    pub(super) fn native_resource_ended(&mut self, reference: u64) {
        self.fence_native_resource(reference);
        if self.disconnect_reason.is_some() {
            return;
        }
        self.record_native_resource_observation(
            crate::participant::policy::ResourceObservation::Ended { binding: reference },
        );
    }

    pub(super) fn native_rtp_ended(&mut self, ssrc: u32) {
        let Some(reference) = self.native_rtp.ssrcs.get(&ssrc).copied() else {
            return;
        };
        self.native_resource_ended(reference);
    }

    pub(super) fn complete_native_resource_cutoff(&mut self, reference: u64, success: bool) {
        let Some(source) = self.native_rtp.publications.get(&reference) else {
            self.complete_native_data_cutoff(reference, success);
            return;
        };
        if !source.retiring {
            return;
        }
        if !success {
            self.disconnect(DisconnectReason::SignalingOutput);
            return;
        }
        let publication_id = source.track.id();
        let slot = source.slot;
        self.native_rtp.publications.remove(&reference);
        if let Some(slot) = slot {
            self.upstream.remove_managed_track(slot, publication_id);
        }
        self.record_native_resource_observation(
            crate::participant::policy::ResourceObservation::Released { binding: reference },
        );
    }
}
