//! PRODUCTION WIRE CONTRACT — EDIT WITH EXTREME CARE. Changes can break deployed clients, mixed-version nodes, and production traffic. Require compatibility review and wire-vector tests.
//!
//! Fabric §12: project negotiated endpoint extensions, never Fabric ID 1.
//! The RTP writer owns MID, RID, feedback, protection and actual wire size.
//! A failed DD mapping or write cannot be retried as an undescribed packet.
//! ACT preserves capture Q32.32 and uses big-endian signed Q32.32 for a
//! qualified capture-to-output sender offset.

use arrayvec::ArrayVec;
use pulsebeam_core::dd::{
    evidence::Qualified,
    output::{self, Mode, OutputMapper, Retention},
};
use pulsebeam_core::fabric::{ExtensionKind, FabricPacket, OwnedPacket, Profile};
use pulsebeam_rtc::MediaScope;

use super::fabric_ingress::{ExtensionForm, extension_kind};

use pulsebeam_endpoint::client::timeline;

/// Count only proved exclusions. Missing inputs and refused writes retain
/// their positions on every carrier.
#[derive(Clone, Copy, Default)]
pub(crate) struct Compaction(u64);

impl Compaction {
    pub(crate) fn project(self, input: u64) -> Option<u64> {
        input.checked_sub(self.0)
    }

    pub(crate) fn skip(self, count: usize) -> Option<Self> {
        self.0.checked_add(u64::try_from(count).ok()?).map(Self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Vad {
    On,
    Off,
}

#[derive(Clone, Copy)]
pub struct SourceMetadata {
    pub vad: Vad,
    pub same_topology: bool,
}

/// Only receive-eligible mappings selected for this output. Per-leg transport
/// extensions are not part of the optional Fabric registry.
pub struct Mapping<'a> {
    pub id: u8,
    pub uri: &'a str,
    pub attributes: Option<&'a str>,
}

#[derive(Clone)]
struct Hint {
    id: u8,
    kind: ExtensionKind,
    #[expect(
        clippy::disallowed_types,
        reason = "RTC writes retain the immutable negotiated URI after this leg is retired"
    )]
    uri: std::sync::Arc<str>,
}

#[derive(Clone)]
pub struct EndpointHints {
    profile: Profile,
    form: ExtensionForm,
    hints: ArrayVec<Hint, 7>,
    dependency: Option<Hint>,
    vad: Vad,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum InvalidMapping {
    Id,
    AmbiguousMeaning,
    AudioLevel,
}

#[derive(Clone, Copy)]
pub struct OutputLeg {
    pub mid: crate::media::Mid,
    pub primary: Option<u32>,
    pub max_wire_bytes: usize,
}

pub(crate) struct WriteLayout<'a> {
    pub(crate) output: timeline::Projected,
    replace_queued: bool,
    pub(crate) dd: Option<&'a [u8]>,
    pub(crate) marker: bool,
}

/// RTP projection for one negotiated sender. The scope labels projection history;
/// eligibility and selection are checked by the caller before admission.
#[derive(Clone)]
pub struct SenderLeg {
    output: OutputLeg,
    sender: Option<pulsebeam_rtc::SenderId>,
    hints: EndpointHints,
    answer_fid: Option<[u32; 2]>,
    projection: Projection,
}

#[derive(Clone)]
pub(crate) struct Projection {
    timeline: timeline::Timeline<MediaScope>,
    dd: Option<OutputMapper<MediaScope>>,
    dd_reset: Option<(MediaScope, u64)>,
    strict_dd: bool,
}

/// Projection selected for this carrier's output, not a source packet property.
#[derive(Clone)]
pub struct OutputEvidence {
    pub mode: Mode,
    pub entry: bool,
    pub reset_after: Option<u64>,
    pub dd: Option<(u64, Qualified)>,
    pub(crate) output_position: u64,
    pub(crate) marker: bool,
}

pub(crate) type CandidatePacket<'a> = (u64, &'a OwnedPacket, OutputEvidence);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdmissionError {
    Timeline(timeline::Rejected),
    DependencyDescriptor(output::Rejected),
    Rtc(pulsebeam_rtc::WriteError),
}

impl SenderLeg {
    pub fn new(
        output: OutputLeg,
        hints: EndpointHints,
        timeline: timeline::Timeline<MediaScope>,
    ) -> Self {
        Self {
            output,
            sender: None,
            hints,
            answer_fid: None,
            projection: Projection::new(timeline),
        }
    }

    /// Select only for a qualified whole-source video leg and applied answer FID.
    pub(crate) fn with_answer_fid(mut self, pair: [u32; 2]) -> Self {
        self.answer_fid = Some(pair);
        self
    }

    pub(crate) fn with_required_dd_evidence(mut self, initial_frame: u16) -> Self {
        self.projection.strict_dd = true;
        self.with_dependency_descriptors(initial_frame)
    }

    pub(crate) fn output(&self) -> OutputLeg {
        self.output
    }

    pub(crate) fn bind_sender(
        &mut self,
        rtc: &pulsebeam_rtc::RtcConnection,
    ) -> Option<pulsebeam_rtc::RtpEgressProgress> {
        let OutputLeg { mid, primary, .. } = self.output;
        let progress = rtc.rtp_egress_progress(mid.as_str(), primary)?;
        match self.sender {
            Some(id) if id != progress.sender => return None,
            Some(_) => (),
            None if progress.issued.is_some() || progress.sender_report.is_some() => return None,
            None => self.sender = Some(progress.sender),
        }
        Some(progress)
    }

    pub(crate) fn sender(&self) -> Option<pulsebeam_rtc::SenderId> {
        self.sender
    }

    pub(crate) fn has_dependency_descriptors(&self) -> bool {
        self.projection.dd.is_some()
    }

    pub fn with_dependency_descriptors(mut self, initial_frame: u16) -> Self {
        if self.hints.dependency.is_some() {
            if self.hints.profile == Profile::Opaque && !self.projection.strict_dd {
                self.projection.enable_message_descriptors();
            } else {
                self.projection.enable_descriptors(initial_frame);
            }
        }
        self
    }

    pub(crate) fn admit(
        &mut self,
        rtc: &mut pulsebeam_rtc::RtcConnection,
        at: std::time::Instant,
        scope: MediaScope,
        source: SourceMetadata,
        packet: CandidatePacket<'_>,
    ) -> Result<(), AdmissionError> {
        if self.hints.profile == Profile::Av1 {
            return self.admit_batch(rtc, at, scope, source, std::iter::once(packet));
        }
        let OutputLeg { mid, primary, .. } = self.output;
        let answer_fid = self.answer_fid;
        let result = self.project_write(rtc, at, scope, source, &packet, |rtc, write, policy| {
            match answer_fid {
                Some(pair) => {
                    rtc.write_fabric_rtp_bounded(at, mid.as_str(), primary, write, policy, pair)
                }
                None => rtc.write_rtp_bounded(at, mid.as_str(), primary, write, policy),
            }
            .map_err(|rejected| rejected.reason)
        });
        if result != Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::RtpTooLarge))
            || self.hints.profile != Profile::H264
        {
            return result;
        }
        let mut staged = self.clone();
        let mut writes = Vec::new();
        staged.stage_fragments(rtc, at, scope, source, packet, &mut writes)?;
        rtc.write_fabric_rtp_batch(at, mid.as_str(), primary, writes, answer_fid)
            .map_err(AdmissionError::Rtc)?;
        *self = staged;
        Ok(())
    }

    pub(crate) fn admit_batch<'p>(
        &mut self,
        rtc: &mut pulsebeam_rtc::RtcConnection,
        at: std::time::Instant,
        scope: MediaScope,
        source: SourceMetadata,
        packets: impl ExactSizeIterator<Item = CandidatePacket<'p>>,
    ) -> Result<(), AdmissionError> {
        if !(self.projection.strict_dd
            || self.hints.profile == Profile::Av1
            || self.hints.profile == Profile::Opaque && self.has_dependency_descriptors())
            || packets.len() == 0
            || packets.len() > pulsebeam_rtc::RtcConnection::MAX_RTP_ADMISSION_BATCH
        {
            return Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::InvalidRtp));
        }
        let mut staged = self.clone();
        let mut writes = Vec::with_capacity(packets.len());
        let can_split = matches!(self.hints.profile, Profile::H264 | Profile::Av1);
        #[cfg(feature = "sim")]
        let (mut av1_dd, mut av1_wan) = (0_usize, 0_usize);
        for (position, image, evidence) in packets {
            let candidate = (position, image, evidence);
            #[cfg(feature = "sim")]
            let before = writes.len();
            let result =
                staged.project_write(rtc, at, scope, source, &candidate, |rtc, write, policy| {
                    if can_split {
                        rtc.check_fabric_rtp(
                            self.output.mid.as_str(),
                            self.output.primary,
                            &write,
                            policy,
                            self.answer_fid,
                        )?;
                    }
                    writes.push((write, policy));
                    Ok(())
                });
            if result == Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::RtpTooLarge))
                && can_split
            {
                staged.stage_fragments(rtc, at, scope, source, candidate, &mut writes)?;
            } else {
                result?;
            }
            #[cfg(feature = "sim")]
            if self.hints.profile == Profile::Av1 {
                for (write, _) in writes.iter().skip(before) {
                    if write
                        .extensions
                        .iter()
                        .any(|ext| pulsebeam_core::dd::URIS.contains(&ext.uri.as_ref()))
                    {
                        av1_dd = av1_dd.saturating_add(1);
                    }
                    if image.wan_received_bytes().is_some() {
                        av1_wan = av1_wan.saturating_add(1);
                    }
                }
            }
        }
        rtc.write_fabric_rtp_batch(
            at,
            self.output.mid.as_str(),
            self.output.primary,
            writes,
            self.answer_fid,
        )
        .map_err(AdmissionError::Rtc)?;
        *self = staged;
        #[cfg(feature = "sim")]
        for _ in 0..av1_dd {
            crate::sim_metrics::record_routing_counter("fabric_rtp_av1_dd_enqueued");
        }
        #[cfg(feature = "sim")]
        for _ in 0..av1_wan {
            crate::sim_metrics::record_routing_counter("fabric_rtp_av1_wan_enqueued");
        }
        Ok(())
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "one carrier write with its projection context"
    )]
    fn project_write(
        &mut self,
        rtc: &mut pulsebeam_rtc::RtcConnection,
        at: std::time::Instant,
        scope: MediaScope,
        source: SourceMetadata,
        (position, packet, evidence): &CandidatePacket<'_>,
        mut offer_write: impl FnMut(
            &mut pulsebeam_rtc::RtcConnection,
            pulsebeam_rtc::RtpWrite,
            pulsebeam_rtc::BoundedRtp,
        ) -> Result<(), pulsebeam_rtc::WriteError>,
    ) -> Result<(), AdmissionError> {
        let pulsebeam_rtc::RtpEgressProgress {
            primary,
            issued,
            sender_report,
            ..
        } = self.bind_sender(rtc).ok_or(AdmissionError::Rtc(
            pulsebeam_rtc::WriteError::UnknownStream,
        ))?;
        let leg = self.output;
        if self.projection.strict_dd
            && (evidence.dd.is_none()
                || evidence.mode == Mode::Whole && packet.header().profile != Profile::Vp9)
        {
            return Err(AdmissionError::DependencyDescriptor(
                output::Rejected::Bootstrap,
            ));
        }
        self.projection.admit(
            at,
            scope,
            timeline::Progress::Srtp {
                primary,
                issued,
                sender_report,
            },
            packet.header().timestamp,
            evidence,
            |layout| {
                let (write, policy) = self.hints.materialize_rtp(
                    rtc,
                    layout,
                    scope.with_source(*position, None),
                    source,
                    leg,
                    packet,
                )?;
                debug_assert_eq!(write.payload.as_ptr(), packet.payload().as_ptr());
                offer_write(rtc, write, policy)
            },
        )
    }

    // Only the receiver splits payloads. Both the timeline and the DD
    // mapper are private to this staged sender until RTC accepts the batch.
    fn stage_fragments(
        &mut self,
        rtc: &mut pulsebeam_rtc::RtcConnection,
        at: std::time::Instant,
        scope: MediaScope,
        source: SourceMetadata,
        mut packet: CandidatePacket<'_>,
        writes: &mut Vec<(pulsebeam_rtc::RtpWrite, pulsebeam_rtc::BoundedRtp)>,
    ) -> Result<(), AdmissionError> {
        use pulsebeam_rtc::{RtcConnection, WriteError};
        let oversized = AdmissionError::Rtc(WriteError::RtpTooLarge);
        let leg = self.output;
        let fid = self.answer_fid;
        let mut pending = Vec::new();
        let mut payload = packet.1.shared_payload();
        let split = match self.hints.profile {
            Profile::H264 => pulsebeam_core::h264::split_payload,
            Profile::Av1 => pulsebeam_core::media::av1::split_payload,
            _ => return Err(oversized),
        };
        loop {
            let [first, last] = split(&payload).ok_or(oversized)?;
            pending.push(last);
            payload = first.into();
            loop {
                if writes.len().saturating_add(pending.len())
                    >= RtcConnection::MAX_RTP_ADMISSION_BATCH
                {
                    return Err(oversized);
                }
                let mut fragment = packet.clone();
                if !pending.is_empty() {
                    fragment.2.marker = false;
                    if let Some((_, dd)) = &mut fragment.2.dd {
                        dd.descriptor.end_of_frame = false;
                    }
                }
                let result = self.project_write(
                    rtc,
                    at,
                    scope,
                    source,
                    &fragment,
                    |rtc, mut write, mut policy| {
                        write.payload = payload.clone();
                        policy.scope = policy.scope.map(MediaScope::repacketized);
                        rtc.check_fabric_rtp(leg.mid.as_str(), leg.primary, &write, policy, fid)?;
                        writes.push((write, policy));
                        Ok(())
                    },
                );
                if result == Err(oversized) {
                    break;
                }
                result?;
                let Some(next) = pending.pop() else {
                    return Ok(());
                };
                payload = next.into();
                self.projection
                    .timeline
                    .extend_packet(packet.2.output_position)
                    .map_err(AdmissionError::Timeline)?;
                packet.2.entry = false;
                if let Some((_, dd)) = &mut packet.2.dd {
                    dd.descriptor.start_of_frame = false;
                    dd.descriptor.attached_structure = None;
                    dd.descriptor.active_decode_targets = None;
                }
            }
        }
    }

    pub(crate) fn projected_epoch(&self) -> Option<MediaScope> {
        self.projection.timeline.committed_source()
    }

    pub(crate) fn changes_epoch(&self, scope: MediaScope) -> bool {
        self.projection.changes_epoch(scope)
    }

    #[cfg(test)]
    pub(crate) fn set_wire_budget(&mut self, max_wire_bytes: usize) {
        self.output.max_wire_bytes = max_wire_bytes;
    }
}

impl Projection {
    pub(crate) fn new(timeline: timeline::Timeline<MediaScope>) -> Self {
        Self {
            timeline,
            dd: None,
            dd_reset: None,
            strict_dd: false,
        }
    }

    pub(crate) fn enable_message_descriptors(&mut self) {
        self.dd
            .get_or_insert_with(OutputMapper::preserve_first_frame);
    }

    fn enable_descriptors(&mut self, initial_frame: u16) {
        self.dd
            .get_or_insert_with(|| OutputMapper::new(initial_frame));
    }

    pub(crate) fn require_descriptors(&mut self, initial_frame: u16) {
        self.strict_dd = true;
        self.enable_descriptors(initial_frame);
    }

    pub(crate) fn active(&self, scope: MediaScope) -> bool {
        self.timeline.committed_source() == Some(scope)
    }

    fn changes_epoch(&self, scope: MediaScope) -> bool {
        self.timeline
            .committed_source()
            .is_some_and(|previous| previous != scope)
    }

    pub(crate) fn admit(
        &mut self,
        at: std::time::Instant,
        scope: MediaScope,
        progress: timeline::Progress,
        timestamp: u32,
        evidence: &OutputEvidence,
        write: impl FnOnce(WriteLayout<'_>) -> Result<(), pulsebeam_rtc::WriteError>,
    ) -> Result<(), AdmissionError> {
        let replace_queued = self.changes_epoch(scope)
            || (matches!(progress, timeline::Progress::Srtp { .. })
                && evidence.entry
                && self.timeline.committed_source().is_some());
        let (output, next) = self
            .timeline
            .prepare(
                scope,
                timeline::Input {
                    sequence: evidence.output_position,
                    timestamp,
                },
                at,
                progress,
                replace_queued,
            )
            .map_err(AdmissionError::Timeline)?;
        let enqueue = |dd: Option<&[u8]>| {
            write(WriteLayout {
                output,
                replace_queued,
                dd,
                marker: evidence.marker,
            })
        };
        if let Some(mapper) = &mut self.dd {
            let reset = evidence
                .reset_after
                .map(|fence| (scope, fence))
                .filter(|reset| self.dd_reset != Some(*reset));
            let input = output::Packet {
                source: scope,
                output_sequence: output.descriptor_sequence,
                mode: evidence.mode,
                entry: evidence.entry,
                dd: evidence
                    .dd
                    .as_ref()
                    .map(|(frame, qualified)| output::Evidence {
                        frame: *frame,
                        qualified,
                    }),
            };
            // RTC pending and repair lifetimes do not share a definitive expiry.
            let retention = Retention::SenderLifetime;
            let proposal = if reset.is_some() {
                mapper.prepare_after_context_loss(at, retention, input)
            } else {
                mapper.prepare(at, retention, input)
            }
            .map_err(AdmissionError::DependencyDescriptor)?;
            let dd = proposal.descriptor();
            if self.strict_dd && dd.is_none() {
                return Err(AdmissionError::DependencyDescriptor(
                    output::Rejected::Bootstrap,
                ));
            }
            enqueue(dd).map_err(AdmissionError::Rtc)?;
            mapper
                .commit(proposal)
                .map_err(AdmissionError::DependencyDescriptor)?;
            if reset.is_some() {
                self.dd_reset = reset;
            }
        } else if evidence.mode == Mode::Whole && !self.strict_dd {
            enqueue(None).map_err(AdmissionError::Rtc)?;
        } else {
            return Err(AdmissionError::DependencyDescriptor(
                output::Rejected::Bootstrap,
            ));
        }
        self.timeline = next;
        Ok(())
    }
}

struct ProjectedHints<'a> {
    values: ArrayVec<(u8, &'a [u8]), 7>,
}

impl<'a> ProjectedHints<'a> {
    pub fn iter(&self) -> impl Iterator<Item = (u8, &[u8])> {
        self.values.iter().copied()
    }
}

impl EndpointHints {
    pub fn new(
        profile: Profile,
        form: ExtensionForm,
        mappings: &[Mapping<'_>],
    ) -> Result<Self, InvalidMapping> {
        let mut ids = [false; 256];
        let mut hints = ArrayVec::<Hint, 7>::new();
        let mut dependency = None;
        let mut vad = Vad::On;
        for mapping in mappings {
            let id = mapping.id;
            let selected = ids.get_mut(usize::from(id)).ok_or(InvalidMapping::Id)?;
            if *selected || id == 0 || (form == ExtensionForm::OneByte && id > 14) {
                return Err(InvalidMapping::Id);
            }
            *selected = true;
            let Some(kind) =
                extension_kind(mapping.uri).filter(|kind| kind.is_permitted_on(profile))
            else {
                continue;
            };
            if kind == ExtensionKind::DependencyDescriptor {
                if dependency.is_some() {
                    return Err(InvalidMapping::AmbiguousMeaning);
                }
                dependency = Some(Hint {
                    id,
                    kind,
                    uri: mapping.uri.into(),
                });
                continue;
            }
            if hints.iter().any(|hint| hint.kind == kind) {
                return Err(InvalidMapping::AmbiguousMeaning);
            }
            if kind == ExtensionKind::AudioLevel {
                vad = match mapping.attributes {
                    None | Some("vad=on") => Vad::On,
                    Some("vad=off") => Vad::Off,
                    _ => return Err(InvalidMapping::AudioLevel),
                };
            }
            hints
                .try_push(Hint {
                    id,
                    kind,
                    uri: mapping.uri.into(),
                })
                .map_err(|_| InvalidMapping::AmbiguousMeaning)?;
        }
        Ok(Self {
            profile,
            form,
            hints,
            dependency,
            vad,
        })
    }

    fn dependency_hint(&self, bytes: usize) -> Option<&Hint> {
        let max = if self.form == ExtensionForm::OneByte {
            16
        } else {
            255
        };
        self.dependency
            .as_ref()
            .filter(|_| (3..=max).contains(&bytes))
    }

    /// Materialize a checked RTC write for the current negotiated leg. The
    /// caller must check branch authority and commit its timeline only on
    /// successful admission. This performs no subscriber or path selection.
    #[allow(
        clippy::disallowed_types,
        reason = "per-leg extension bytes belong to the queued write; only the frozen primary is shared"
    )]
    fn materialize_rtp(
        &self,
        rtc: &pulsebeam_rtc::RtcConnection,
        WriteLayout {
            output,
            replace_queued,
            dd,
            marker,
        }: WriteLayout<'_>,
        scope: MediaScope,
        source: SourceMetadata,
        leg: OutputLeg,
        packet: &OwnedPacket,
    ) -> Result<(pulsebeam_rtc::RtpWrite, pulsebeam_rtc::BoundedRtp), pulsebeam_rtc::WriteError>
    {
        use pulsebeam_rtc::{BoundedRtp, RtpExtension, RtpWrite, WriteError};
        let mid = leg.mid.as_str();
        if packet.header().profile != self.profile
            || rtc.rtp_egress_extension_form(mid, leg.primary) != Some(self.form)
        {
            return Err(WriteError::InvalidRtp);
        }
        let projected = self.project(source, packet)?;
        let mut extensions = Vec::with_capacity(
            projected
                .values
                .len()
                .saturating_add(usize::from(dd.is_some())),
        );
        if let Some(value) = dd {
            let hint = self
                .dependency_hint(value.len())
                .ok_or(WriteError::InvalidRtp)?;
            if rtc.rtp_egress_extension_id(mid, leg.primary, &hint.uri) != Some(hint.id) {
                return Err(WriteError::InvalidRtp);
            }
            extensions.push(RtpExtension {
                uri: hint.uri.clone(),
                value: bytes::Bytes::copy_from_slice(value),
            });
        }
        for (id, value) in projected.iter() {
            let hint = self
                .hints
                .iter()
                .find(|hint| hint.id == id)
                .ok_or(WriteError::InvalidRtp)?;
            if rtc.rtp_egress_extension_id(mid, leg.primary, &hint.uri) != Some(id) {
                return Err(WriteError::InvalidRtp);
            }
            extensions.push(RtpExtension {
                uri: hint.uri.clone(),
                value: bytes::Bytes::copy_from_slice(value),
            });
        }
        let write = RtpWrite {
            sequence: output.sequence,
            timestamp: output.timestamp,
            marker,
            payload: packet.shared_payload(),
            extensions,
        };
        let policy = BoundedRtp {
            max_wire_bytes: leg
                .max_wire_bytes
                .min(pulsebeam_core::fabric::MAX_CLIENT_RTP_BYTES),
            max_primary_wire_bytes: None,
            clock: Some(output.clock),
            scope: Some(scope),
            replace_queued,
        };
        Ok((write, policy))
    }

    /// Compute only per-leg optional values. Output forms and appbits are
    /// selected by the transport writer, not copied from the canonical image.
    fn project<'a, P: AsRef<[u8]>, E: AsRef<[u8]>>(
        &'a self,
        source: SourceMetadata,
        packet: &'a FabricPacket<P, E>,
    ) -> Result<ProjectedHints<'a>, pulsebeam_rtc::WriteError> {
        let mut values = ArrayVec::new();
        for ext in packet.extensions() {
            let Some(hint) = self.hints.iter().find(|hint| hint.kind == ext.kind) else {
                continue;
            };
            match ext.kind {
                ExtensionKind::AudioLevel if source.vad == Vad::Off && self.vad == Vad::On => {
                    continue;
                }
                ExtensionKind::VideoLayersAllocation if !source.same_topology => continue,
                _ => {}
            }
            if self.form == ExtensionForm::OneByte && !(1..=16).contains(&ext.value.len()) {
                return Err(pulsebeam_rtc::WriteError::InvalidRtp);
            }
            values
                .try_push((hint.id, ext.value))
                .map_err(|_| pulsebeam_rtc::WriteError::InvalidRtp)?;
        }
        Ok(ProjectedHints { values })
    }
}

#[cfg(test)]
mod tests;
