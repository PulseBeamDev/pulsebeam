//! PRODUCTION WIRE CONTRACT — EDIT WITH EXTREME CARE. Changes can break deployed clients, mixed-version nodes, and production traffic. Require compatibility review and wire-vector tests.
//!
//! [FabricPacket v1 §3.2, §6 and Appendix A][rfc]: map only optional canonical
//! hints into the negotiated endpoint RFC 8285 IDs. Never project Fabric ID 1.
//! The RTP writer owns MID, RID, feedback, protection and actual wire size.
//! Until a DD mapping bootstraps, whole-source RTP does not emit DD. Codec
//! bytes remain opaque. ACT preserves capture Q32.32 and uses big-endian signed
//! Q32.32 for a qualified capture-to-output sender offset.
//!
//! [rfc]: https://github.com/PulseBeamDev/pulsebeam/issues/275

use std::num::NonZeroU64;

use arrayvec::ArrayVec;
use pulsebeam_core::dd::{
    evidence::Qualified,
    output::{self, Mode, OutputMapper, Retention},
};
use pulsebeam_core::fabric::{BorrowedPacket as PacketView, ExtensionKind, FabricPacket, Profile};
use pulsebeam_rtc::MediaScope;

use super::fabric_ingress::{ExtensionForm, extension_kind};

pub mod timeline;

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

/// All capture options except `Unmapped` require that the output represents
/// the bound capture identity. Clock differences are signed Q32.32 seconds.
#[derive(Clone, Copy)]
pub enum CaptureClock {
    Unmapped,
    SameSender,
    SenderDelta(i64),
}

#[derive(Clone, Copy)]
pub struct SourceMetadata {
    pub vad: Vad,
    pub capture: CaptureClock,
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
    uri: Box<str>,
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
pub struct OutputEvidence {
    pub mode: Mode,
    pub entry: bool,
    pub reset_after: Option<u64>,
    pub dd: Option<(u64, Qualified)>,
    pub(crate) output_position: u64,
    pub(crate) marker: bool,
    pub(crate) ingress: Option<(NonZeroU64, std::time::Instant)>,
    pub(crate) capture: Option<pulsebeam_clock::deadline::Timing>,
}

pub(crate) type CandidatePacket<'a, 'p> = (u64, &'a PacketView<'p>, OutputEvidence);
pub(crate) type EntryPacket<'p> = (u64, PacketView<'p>, OutputEvidence);

#[derive(Debug, Eq, PartialEq)]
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
            None if progress.primary.is_some() || progress.sender_report.is_some() => return None,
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
            self.projection.enable_descriptors(initial_frame);
        }
        self
    }

    pub(crate) fn admit(
        &mut self,
        rtc: &mut pulsebeam_rtc::RtcConnection,
        at: std::time::Instant,
        scope: MediaScope,
        source: SourceMetadata,
        packet: CandidatePacket<'_, '_>,
    ) -> Result<(), AdmissionError> {
        let OutputLeg { mid, primary, .. } = self.output;
        let answer_fid = self.answer_fid;
        #[cfg(feature = "sim")]
        let av1 = packet.1.header().profile == Profile::Av1;
        #[cfg(feature = "sim")]
        let wan_av1 = av1 && packet.2.ingress.is_some();
        self.project_write(rtc, at, scope, source, packet, |rtc, write, policy| {
            #[cfg(feature = "sim")]
            let av1_dd = av1
                && write
                    .extensions
                    .iter()
                    .any(|ext| pulsebeam_core::dd::URIS.contains(&ext.uri.as_ref()));
            match answer_fid {
                Some(pair) => {
                    rtc.write_fabric_rtp_bounded(at, mid.as_str(), primary, write, policy, pair)
                }
                None => rtc.write_rtp_bounded(at, mid.as_str(), primary, write, policy),
            }
            .map_err(|rejected| rejected.reason)?;
            #[cfg(feature = "sim")]
            if av1_dd {
                crate::sim_metrics::record_routing_counter("fabric_rtp_av1_dd_enqueued");
            }
            #[cfg(feature = "sim")]
            if wan_av1 {
                crate::sim_metrics::record_routing_counter("fabric_rtp_av1_wan_enqueued");
            }
            Ok(())
        })
    }

    pub(crate) fn admit_entry<'p>(
        &mut self,
        rtc: &mut pulsebeam_rtc::RtcConnection,
        at: std::time::Instant,
        scope: MediaScope,
        source: SourceMetadata,
        packets: impl ExactSizeIterator<Item = EntryPacket<'p>>,
    ) -> Result<(), AdmissionError> {
        if !self.projection.strict_dd
            || packets.len() == 0
            || packets.len() > pulsebeam_rtc::RtcConnection::MAX_RTP_ADMISSION_BATCH
        {
            return Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::InvalidRtp));
        }
        let mut staged = self.clone();
        let mut writes = Vec::with_capacity(packets.len());
        #[cfg(feature = "sim")]
        let av1 = if self.hints.profile == Profile::Av1 {
            packets.len()
        } else {
            0
        };
        for (position, image, evidence) in packets {
            staged.project_write(
                rtc,
                at,
                scope,
                source,
                (position, &image, evidence),
                |_, write, policy| {
                    writes.push((write, policy));
                    Ok(())
                },
            )?;
        }
        // Even on the same encoding a selected entry replaces the previous
        // target's queued suffix. Keep its sequence space, not its backlog.
        if self.projected_epoch().is_some()
            && let Some((_, first)) = writes.first_mut()
        {
            first.replace_queued = true;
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
        for _ in 0..av1 {
            crate::sim_metrics::record_routing_counter("fabric_rtp_av1_dd_enqueued");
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
        (position, packet, evidence): CandidatePacket<'_, '_>,
        mut offer_write: impl FnMut(
            &mut pulsebeam_rtc::RtcConnection,
            pulsebeam_rtc::RtpWrite,
            pulsebeam_rtc::BoundedRtp,
        ) -> Result<(), pulsebeam_rtc::WriteError>,
    ) -> Result<(), AdmissionError> {
        let pulsebeam_rtc::RtpEgressProgress {
            primary,
            sender_report,
            ..
        } = self.bind_sender(rtc).ok_or(AdmissionError::Rtc(
            pulsebeam_rtc::WriteError::UnknownStream,
        ))?;
        if self.answer_fid.is_some()
            && !self.projection.strict_dd
            && (evidence.mode != Mode::Whole
                || !matches!(packet.header().profile, Profile::H264 | Profile::Av1)
                || packet.header().profile == Profile::H264
                    && (self.projection.dd.is_some()
                        || packet
                            .extensions()
                            .any(|ext| ext.kind == ExtensionKind::DependencyDescriptor)))
        {
            return Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::InvalidRtp));
        }
        let leg = self.output;
        if self.projection.strict_dd
            && (evidence.dd.is_none()
                || evidence.mode == Mode::Whole && packet.header().profile != Profile::Vp9)
        {
            return Err(AdmissionError::DependencyDescriptor(
                output::Rejected::Bootstrap,
            ));
        }
        let ingress = evidence.ingress;
        self.projection.admit(
            at,
            scope,
            timeline::Progress::Srtp {
                primary,
                sender_report,
            },
            packet.header().timestamp,
            evidence,
            |layout| {
                let (write, policy) = self.hints.materialize_rtp(
                    rtc,
                    layout,
                    scope.with_source(position, ingress),
                    source,
                    leg,
                    packet,
                )?;
                offer_write(rtc, write, policy)
            },
        )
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
        evidence: OutputEvidence,
        mut write: impl FnMut(WriteLayout<'_>) -> Result<(), pulsebeam_rtc::WriteError>,
    ) -> Result<(), AdmissionError> {
        let replace_queued = self.changes_epoch(scope);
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
        let mut enqueue = |dd: Option<&[u8]>| {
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
                output_sequence: output.sequence,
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
            let mut offer = |input| {
                let mut write = Ok(());
                // RTC pending and repair lifetimes do not share a definitive expiry.
                let retention = Retention::SenderLifetime;
                let result = (|| {
                    let proposal = if reset.is_some() {
                        mapper.prepare_after_context_loss(at, retention, input)?
                    } else {
                        mapper.prepare(at, retention, input)?
                    };
                    let dd = proposal.descriptor();
                    if self.strict_dd && dd.is_none() {
                        return Err(output::Rejected::Bootstrap);
                    }
                    write = enqueue(dd);
                    if write.is_err() {
                        return Err(output::Rejected::Admission);
                    }
                    mapper.commit(proposal)
                })();
                (result, write)
            };
            let may_omit = match offer(input) {
                (Ok(()), _) => false,
                (
                    Err(output::Rejected::Admission),
                    Err(
                        pulsebeam_rtc::WriteError::InvalidRtp
                        | pulsebeam_rtc::WriteError::RtpTooLarge,
                    ),
                ) if !self.strict_dd && evidence.mode == Mode::Whole && evidence.dd.is_some() => {
                    true
                }
                (_, Err(e)) => return Err(AdmissionError::Rtc(e)),
                (Err(_), Ok(())) if !self.strict_dd && evidence.mode == Mode::Whole => true,
                (Err(e), Ok(())) => return Err(AdmissionError::DependencyDescriptor(e)),
            };
            if may_omit {
                let (result, write) = offer(output::Packet {
                    source: scope,
                    output_sequence: output.sequence,
                    mode: Mode::Whole,
                    entry: false,
                    dd: None,
                });
                result.map_err(|e| {
                    write
                        .err()
                        .map_or(AdmissionError::DependencyDescriptor(e), AdmissionError::Rtc)
                })?;
            }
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
    values: ArrayVec<(u8, Value<'a>), 7>,
}

enum Value<'a> {
    Borrowed(&'a [u8]),
    Capture([u8; 16]),
}

impl<'a> ProjectedHints<'a> {
    pub fn iter(&self) -> impl Iterator<Item = (u8, &[u8])> {
        self.values.iter().map(|(id, value)| {
            let bytes = match value {
                Value::Borrowed(bytes) => *bytes,
                Value::Capture(bytes) => bytes.as_slice(),
            };
            (*id, bytes)
        })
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
        reason = "copy into the destination's RTC-owned immutable storage; Bytes never cross a shard handoff"
    )]
    fn materialize_rtp<P: AsRef<[u8]>, E: AsRef<[u8]>>(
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
        packet: &FabricPacket<P, E>,
    ) -> Result<(pulsebeam_rtc::RtpWrite, pulsebeam_rtc::BoundedRtp), pulsebeam_rtc::WriteError>
    {
        use pulsebeam_rtc::{BoundedRtp, RtpClockAnchor, RtpExtension, RtpWrite, WriteError};
        let mid = leg.mid.as_str();
        if packet.header().profile != self.profile
            || self.profile == Profile::Data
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
                uri: hint.uri.as_ref().into(),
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
                uri: hint.uri.as_ref().into(),
                value: bytes::Bytes::copy_from_slice(value),
            });
        }
        let clock = RtpClockAnchor {
            timestamp: output.anchor_timestamp,
            canonical_offset: output.canonical_offset,
        };
        let write = RtpWrite {
            sequence: output.sequence,
            timestamp: output.timestamp,
            marker,
            payload: bytes::Bytes::copy_from_slice(packet.payload()),
            extensions,
        };
        let policy = BoundedRtp {
            max_wire_bytes: leg.max_wire_bytes,
            max_primary_wire_bytes: None,
            clock: Some(clock),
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
            let value = match ext.kind {
                ExtensionKind::AbsoluteCaptureTime => capture(source.capture, ext.value),
                ExtensionKind::AudioLevel if source.vad == Vad::Off && self.vad == Vad::On => None,
                ExtensionKind::VideoLayersAllocation if !source.same_topology => None,
                _ => Some(Value::Borrowed(ext.value)),
            };
            if let Some(value) = value {
                let len = match &value {
                    Value::Borrowed(bytes) => bytes.len(),
                    Value::Capture(bytes) => bytes.len(),
                };
                if self.form == ExtensionForm::OneByte && !(1..=16).contains(&len) {
                    return Err(pulsebeam_rtc::WriteError::InvalidRtp);
                }
                values
                    .try_push((hint.id, value))
                    .map_err(|_| pulsebeam_rtc::WriteError::InvalidRtp)?;
            }
        }
        Ok(ProjectedHints { values })
    }
}

fn capture(clock: CaptureClock, input: &[u8]) -> Option<Value<'_>> {
    let delta = match clock {
        CaptureClock::Unmapped => return None,
        CaptureClock::SameSender => return Some(Value::Borrowed(input)),
        CaptureClock::SenderDelta(delta) => delta,
    };
    let words: &[u8; 16] = input.try_into().ok()?;
    let (capture, offset) = words.split_at(8);
    let shifted = i64::from_be_bytes(offset.try_into().ok()?)
        .checked_add(delta)?
        .to_be_bytes();
    let mut output = [0; 16];
    let (time, offset) = output.split_at_mut(8);
    time.copy_from_slice(capture);
    offset.copy_from_slice(&shifted);
    Some(Value::Capture(output))
}

#[cfg(test)]
mod tests;
