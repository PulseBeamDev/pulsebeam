//! Appendix D edges for installed RTC encodings. The publication owner
//! supplies authorization, slot assignments and allocation decisions.

use std::{
    num::NonZeroU128,
    time::{Duration, Instant},
};

use crate::{
    BoundedRtp, CodecProfile, MediaScope, RtcConnection, RtpExtension, RtpWrite, SenderId,
    WriteError,
};
use pulsebeam_core::{
    dd,
    fabric::{MAX_CLIENT_RTP_BYTES, canonical::Position},
    media::independent::{
        Codec,
        assembly::{Assembly, Complete, DropReason},
        ingress::{Received, Transmission},
        output::{Candidate, Handoff, Output},
    },
    rtp_window::Usage,
};

/// Frozen receive facts for one authorized rank. The endpoint keeps the
/// source with its installed group, never with the latest packet's RID.
pub struct IndependentVideoSource {
    mid: Box<str>,
    rid: Option<Box<str>>,
    primary: u32,
    codec: crate::RtpReceiveCodec,
    repair_payload_type: Option<u8>,
    declared_repair_ssrc: Option<u32>,
    extensions: Box<[crate::RtpReceiveExtension]>,
    mixed: bool,
    limits: Codec,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoInputError {
    Binding,
    Protection,
    Payload,
}

impl IndependentVideoSource {
    pub fn new(binding: crate::RtpReceiveBinding<'_>, width: u16, height: u16) -> Option<Self> {
        let codec = binding.primary_codec;
        let limits = codec.profile?.independent_video(width, height)?;
        if binding.mid.is_empty()
            || binding.primary_ssrc == 0
            || codec.clock_rate != 90_000
            || codec.channels.is_some()
            || !crate::packet::mux_payload_type(codec.payload_type)
        {
            return None;
        }
        let has_extension = |uri: &str| {
            binding
                .receive_extensions
                .iter()
                .any(|ext| ext.uri.as_ref() == uri)
        };
        if let Some(pt) = binding.repair_payload_type {
            if pt == codec.payload_type || !crate::packet::mux_payload_type(pt) {
                return None;
            }
            match binding.declared_repair_ssrc {
                Some(ssrc) if ssrc != 0 && ssrc != binding.primary_ssrc => {}
                None if binding.rid.is_some_and(|rid| !rid.is_empty())
                    && has_extension(crate::RID_EXTENSION)
                    && has_extension(crate::REPAIRED_RID_EXTENSION) => {}
                _ => return None,
            }
        } else if binding.declared_repair_ssrc.is_some() {
            return None;
        }
        Some(Self {
            mid: binding.mid.into(),
            rid: binding.rid.map(Into::into),
            primary: binding.primary_ssrc,
            codec: codec.clone(),
            repair_payload_type: binding.repair_payload_type,
            declared_repair_ssrc: binding.declared_repair_ssrc,
            extensions: binding.receive_extensions.into(),
            mixed: binding.allow_mixed_extensions,
            limits,
        })
    }

    pub fn binding(&self) -> crate::RtpReceiveBinding<'_> {
        crate::RtpReceiveBinding {
            mid: &self.mid,
            rid: self.rid.as_deref(),
            primary_ssrc: self.primary,
            primary_codec: &self.codec,
            repair_payload_type: self.repair_payload_type,
            declared_repair_ssrc: self.declared_repair_ssrc,
            receive_extensions: &self.extensions,
            allow_mixed_extensions: self.mixed,
        }
    }

    pub fn codec(&self) -> Codec {
        self.limits
    }

    /// Feed the publication's Appendix D ingress before RTC event delivery.
    /// RTX padding consumes only a repair index, never a primary position.
    pub fn receive<'a>(
        &self,
        packet: &crate::AuthenticatedRtp<'a>,
        expires: Instant,
    ) -> Result<Option<Received<'a>>, VideoInputError> {
        let wire = packet.wire_header();
        // Without FID, RTC resolves a repaired RID against its authenticated
        // primary and retains the SSRC association when the extension stops.
        let matches = if packet.is_repair {
            self.repair_payload_type == Some(wire.payload_type)
                && wire.ssrc != 0
                && wire.ssrc != self.primary
                && self
                    .declared_repair_ssrc
                    .is_none_or(|ssrc| wire.ssrc == ssrc)
        } else {
            wire.ssrc == self.primary && wire.payload_type == self.codec.payload_type
        };
        if !matches || packet.binding() != self.binding() || packet.first_csrc().is_some() {
            return Err(VideoInputError::Binding);
        }
        let index = packet
            .authenticated_index()
            .ok_or(VideoInputError::Protection)?;
        let payload = packet.wire_payload();
        let (transmission, payload) = if payload.is_empty() {
            if packet.padding_len() == 0 {
                return Err(VideoInputError::Payload);
            }
            if packet.is_repair {
                return Ok(None);
            }
            (Transmission::Padding(index), payload)
        } else if packet.is_repair {
            let (osn, payload) =
                crate::packet::split_rtx(payload).ok_or(VideoInputError::Payload)?;
            (Transmission::Repair(osn), payload)
        } else {
            (Transmission::Primary(index), payload)
        };
        Ok(Some(Received {
            transmission,
            timestamp: wire.timestamp,
            marker: wire.marker,
            payload,
            arrival: packet.arrival,
            expires,
        }))
    }
}

pub struct IndependentVideoConfig {
    pub owner: NonZeroU128,
    pub width: u16,
    pub height: u16,
    pub max_units: usize,
    pub capacity: Usage,
    /// Maximum time to reacquire after loss of the committed sequence.
    pub recovery_timeout: Duration,
    pub initial_sequence: u16,
    pub initial_frame: u16,
    /// Fixed from the publication's 90 kHz timeline to the client stream.
    pub timestamp_offset: u32,
}

/// Limits and authority for one adapted picture. The publication supplies
/// a clock offset, not the epoch of a viewer that may join much later.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndependentVideoPolicy {
    pub max_wire_bytes: usize,
    pub max_primary_wire_bytes: Option<usize>,
    /// Fixed translation from canonical 90 kHz time to publication RTP.
    pub canonical_offset: Option<u32>,
    pub scope: MediaScope,
}

/// Admission reserves a range, but only protection issues each index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoAdmission {
    pub unit: Candidate,
    pub first_sequence: u64,
    pub last_sequence: u64,
}

pub struct IndependentVideoSender {
    mid: Box<str>,
    primary: u32,
    sender: SenderId,
    owner: NonZeroU128,
    profile: CodecProfile,
    descriptor: Option<&'static str>,
    initial_sequence: u16,
    timestamp_offset: u32,
    issued: Option<u64>,
    pending: Option<VideoAdmission>,
    output: Output,
}

impl IndependentVideoSender {
    /// Keep the same consumer, publication and negotiated sender across a
    /// route replacement. Never transfer outstanding writes or repair rights.
    pub fn replace_scope(
        &mut self,
        rtc: &mut RtcConnection,
        owner: NonZeroU128,
    ) -> Result<(), WriteError> {
        if self.owner != owner {
            rtc.retire_rtp_scope(MediaScope::new(self.owner))?;
            self.owner = owner;
        }
        Ok(())
    }

    pub fn request(
        &mut self,
        rtc: &mut RtcConnection,
        now: Instant,
        desired: Option<u8>,
        overlap: bool,
        deadline: Instant,
    ) -> Result<(), WriteError> {
        rtc.check_writable()?;
        self.output
            .request(now, desired, overlap, deadline)
            .map_err(|_| WriteError::UnknownEncoding)?;
        if self
            .pending
            .is_some_and(|batch| self.demand() & (1 << batch.unit.picture.slot) == 0)
        {
            rtc.discard_pending_rtp_scope(MediaScope::new(self.owner))?;
        }
        Ok(())
    }

    pub fn demand(&self) -> u32 {
        self.output.demand()
    }

    pub fn suspend(&mut self, rtc: &mut RtcConnection) -> Result<(), WriteError> {
        rtc.discard_pending_rtp_scope(MediaScope::new(self.owner))?;
        self.output.suspend();
        Ok(())
    }

    /// Called even if the pacer is stalled and no new input is arriving.
    pub fn expire(
        &mut self,
        rtc: &mut RtcConnection,
        now: Instant,
        recovery_deadline: Instant,
    ) -> Result<Option<u8>, WriteError> {
        let now = rtc.time.observe(now);
        if self.pending.is_some_and(|batch| batch.unit.expires <= now) {
            rtc.discard_pending_rtp_scope(MediaScope::new(self.owner))?;
            self.settle(rtc, now, recovery_deadline)?;
        }
        Ok(self.output.expire(now))
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.output
            .deadline()
            .into_iter()
            .chain(self.pending.map(|batch| batch.unit.expires))
            .min()
    }

    pub fn expire_assembly(&mut self, now: Instant, assembly: &mut Assembly) {
        self.output.expire_assembly(now, assembly);
    }

    pub fn push(&mut self, now: Instant, unit: Complete) -> Result<(), DropReason> {
        self.output.push(now, unit)
    }

    pub fn lose_continuity(&mut self, now: Instant, affected: Position, deadline: Instant) {
        self.output.lose_continuity(now, affected, deadline);
    }

    /// Only one AU may be in the pacer. A later picture cannot enter it until
    /// the last handoff settles, even if the previous AU was cancelled silently.
    fn settle(
        &mut self,
        rtc: &RtcConnection,
        now: Instant,
        deadline: Instant,
    ) -> Result<u64, WriteError> {
        let primary = Some(self.primary);
        rtc.egress.idle_primary(&self.mid, self.primary)?;
        let progress = rtc
            .rtp_egress_progress(&self.mid, primary)
            .ok_or(WriteError::UnknownStream)?;
        if progress.sender != self.sender
            || rtc.rtp_egress_profile(&self.mid, primary) != Some(self.profile)
            || rtc.video_descriptor(&self.mid, self.primary) != self.descriptor
        {
            return Err(WriteError::UnknownStream);
        }
        if let Some(batch) = self.pending {
            if progress.issued != self.issued
                && !progress.issued.is_some_and(|issued| {
                    (batch.first_sequence..=batch.last_sequence).contains(&issued)
                })
            {
                return Err(WriteError::InvalidState);
            }
            let handoff = match progress.primary {
                Some(last) if last == batch.last_sequence => Handoff::Complete,
                Some(last) if last >= batch.first_sequence => Handoff::Partial {
                    accepted: usize::try_from(last.strict_sub(batch.first_sequence).strict_add(1))
                        .map_err(|_| WriteError::InvalidState)?,
                },
                _ if progress.issued != self.issued => Handoff::Refused,
                _ => Handoff::Cancelled,
            };
            if !self.output.settle(
                now.min(batch.unit.expires),
                batch.unit.first,
                handoff,
                deadline,
            ) {
                return Err(WriteError::InvalidState);
            }
            self.issued = progress.issued;
            self.pending = None;
        } else if progress.issued != self.issued {
            return Err(WriteError::InvalidState);
        }
        Ok(self
            .issued
            .map_or_else(|| u64::from(self.initial_sequence), |n| n.strict_add(1)))
    }
}

impl RtcConnection {
    fn video_descriptor(&self, mid: &str, primary: u32) -> Option<&'static str> {
        dd::URIS.into_iter().find(|uri| {
            self.rtp_egress_extension_id(mid, Some(primary), uri)
                .is_some()
        })
    }

    /// Bind a fresh sender, not a new authorization or a new peer profile.
    pub fn bind_independent_video(
        &self,
        mid: &str,
        primary: u32,
        config: IndependentVideoConfig,
    ) -> Option<IndependentVideoSender> {
        let progress = self.rtp_egress_progress(mid, Some(primary))?;
        if progress.issued.is_some() {
            return None;
        }
        let profile = self.rtp_egress_profile(mid, Some(primary))?;
        let descriptor = self.video_descriptor(mid, primary);
        let output = Output::new(
            profile.independent_video(config.width, config.height)?,
            config.max_units,
            config.capacity,
            config.recovery_timeout,
            descriptor.map(|_| config.initial_frame),
        )?;
        Some(IndependentVideoSender {
            mid: mid.into(),
            primary,
            sender: progress.sender,
            owner: config.owner,
            profile,
            descriptor,
            initial_sequence: config.initial_sequence,
            timestamp_offset: config.timestamp_offset,
            issued: None,
            pending: None,
            output,
        })
    }

    /// Admit at most one complete picture on the output's extended timeline.
    pub fn admit_independent_video(
        &mut self,
        at: Instant,
        sender: &mut IndependentVideoSender,
        policy: IndependentVideoPolicy,
        recovery_deadline: Instant,
    ) -> Result<Option<VideoAdmission>, WriteError> {
        let at = self.time.observe(at);
        let scope = policy.scope;
        if scope.owner() != sender.owner || scope.expires().is_some_and(|end| at >= end) {
            return Err(WriteError::InvalidState);
        }
        let first_sequence = sender.settle(self, at, recovery_deadline)?;
        let mid = &sender.mid;
        let primary = Some(sender.primary);
        let uri = sender.descriptor;
        let extensions = |value| {
            uri.zip(value)
                .into_iter()
                .map(|(uri, value)| RtpExtension {
                    uri: uri.into(),
                    value,
                })
                .collect::<Vec<_>>()
        };
        let max_wire_bytes = policy.max_wire_bytes.min(MAX_CLIENT_RTP_BYTES);
        let offset = sender.timestamp_offset;
        let mut result = Ok(None);
        let Some(proposal) = sender
            .output
            .prepare(at, Self::MAX_RTP_ADMISSION_BATCH, |dd| {
                match self.fabric_rtp_payload_budget(
                    mid,
                    primary,
                    &extensions(dd.cloned()),
                    max_wire_bytes,
                ) {
                    Ok(budget) => Some(budget),
                    Err(reason) => {
                        result = Err(reason);
                        None
                    }
                }
            })
        else {
            return result;
        };
        let queued = proposal.enqueue(at, |mut unit, packets| {
            let timestamp = unit.wire().sample.wrapping_add(offset);
            let leg = scope.repacketized_until(unit.expires);
            unit.expires = leg.expires().unwrap_or(unit.expires);
            // The first publication sample may be multiple wraps behind.
            // Only this output has unwrapped the selected AU against its
            // committed predecessor. No receiver arrival time enters the SR.
            let clock = policy.canonical_offset.and_then(|canonical| {
                Some(crate::RtpClockAnchor {
                    timestamp: u64::try_from(unit.sample)
                        .ok()?
                        .checked_add(u64::from(offset))?,
                    canonical_offset: canonical.wrapping_add(offset),
                })
            });
            let policy = BoundedRtp {
                max_wire_bytes,
                max_primary_wire_bytes: policy.max_primary_wire_bytes,
                clock,
                scope: Some(leg),
                replace_queued: false,
            };
            let last_sequence = first_sequence
                .strict_add(packets.len() as u64)
                .strict_sub(1);
            let writes = packets
                .into_iter()
                .zip(first_sequence..)
                .map(|(packet, sequence)| {
                    (
                        RtpWrite {
                            sequence,
                            timestamp,
                            marker: packet.marker,
                            payload: packet.payload,
                            extensions: extensions(packet.descriptor),
                        },
                        policy,
                    )
                })
                .collect();
            let start = if unit.picture.distance.is_none() {
                super::BatchStart::DecoderEntry
            } else {
                super::BatchStart::Regular
            };
            result = self
                .write_scoped_batch(at, mid, primary, writes, None, start)
                .map(|()| {
                    Some(VideoAdmission {
                        unit,
                        first_sequence,
                        last_sequence,
                    })
                });
            result.is_ok()
        });
        if queued.is_some() {
            sender.pending = result?;
        }
        result
    }
}
