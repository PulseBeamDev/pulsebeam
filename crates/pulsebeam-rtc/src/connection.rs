#![allow(
    clippy::disallowed_types,
    reason = "the public transmit contract requires immutable Bytes payloads"
)]

use std::{cell::Cell, marker::PhantomData, time::Instant};

use bytes::Bytes;
use sha2::{Digest, Sha256};

mod data_rtp;
mod independent;
pub use data_rtp::{RtpDataBatch, RtpDataChannel};
pub use independent::{
    IndependentVideoConfig, IndependentVideoPolicy, IndependentVideoSender, IndependentVideoSource,
    VideoAdmission, VideoInputError,
};

use crate::{
    AcceptError, AuthenticatedRtp, CloseReason, ConnectionConfig, ConnectionEntropy,
    ConnectionState, ConnectionStats, ConnectionWarning, DataChannelConfig, Event,
    MediaPayloadBitrate, NetworkInput, Output, PacketFeedbackKind, ReceiveError, RejectedData,
    RejectedRtp, RtpWrite, SdpAnswer, SdpOffer, SessionInfo, StatsSnapshot, Transmit, WriteError,
    egress::{BatchStart, MediaEgress, MediaLayout, PrepareResult},
    ingress::IngressOwner,
    negotiation,
    rtp::RtpObserver,
    scheduler::{ServiceArbiter, UserLane},
    sctp::Association,
    sent_history::{HistoryError, MAX_EXPIRATIONS_PER_POLL, SentHistory},
    time::MonotonicObserver,
    transport::{
        DatagramKind, PathEpoch, PreparedRtpIdentity, PreparedTransmit, RtpService, Transport,
        TransportError, TransportEvent, TransportState,
    },
};

#[derive(Clone, Copy)]
struct AnswerFidBudget {
    pair: [u32; 2],
    // An optional plaintext bound for an unknown source primary layout.
    source_primary_plaintext_bytes: Option<usize>,
}

pub struct RtcConnection {
    feedback: Option<PacketFeedbackKind>,
    inbound_feedback: Option<PacketFeedbackKind>,
    protocol_randomness: [u8; 32],
    has_negotiated_rtp: bool,
    rtp_configuration: crate::rtp_config::RtpConfigurationState,
    time: MonotonicObserver,
    transport: Transport,
    ingress: IngressOwner,
    egress: MediaEgress,
    controller_feedback: Vec<crate::congestion::FeedbackSample>,
    sctp: Option<Association>,
    service: ServiceArbiter,
    commit: CommitCoordinator,
    next_handoff_id: u64,
    handoff: Option<MediaHandoff>,
    lifecycle: Lifecycle,
    _not_sync: PhantomData<Cell<()>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Lifecycle {
    Open,
    Closing { deadline: Instant },
    ClosedPending(CloseReason),
    Closed(CloseReason),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TransmitCommitContext {
    pub(crate) at: Instant,
    pub(crate) kind: DatagramKind,
    pub(crate) wire_len: usize,
    pub(crate) path_epoch: Option<PathEpoch>,
    pub(crate) rtp: Option<PreparedRtpIdentity>,
}

enum HandoffState {
    Offered,
    Submitted,
    Retired,
    SenderRemoved,
}

struct MediaHandoff {
    id: u64,
    state: HandoffState,
    at: Instant,
    prepared: PreparedTransmit,
}

struct CommitCoordinator {
    history: SentHistory,
    counters: CommitCounters,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct CommitCounters {
    rtp_bytes: u64,
    rtcp_bytes: u64,
    sctp_bytes: u64,
    protocol_bytes: u64,
    padding_bytes: u64,
}

impl CommitCoordinator {
    fn new(
        feedback: impl Into<Option<PacketFeedbackKind>>,
        max_history_bytes: usize,
        origin: Instant,
    ) -> Result<Self, HistoryError> {
        Ok(Self {
            history: SentHistory::with_limit(feedback, max_history_bytes, origin)?,
            counters: CommitCounters::default(),
        })
    }

    fn commit_transport(
        &mut self,
        at: Instant,
        mut prepared: PreparedTransmit,
        egress: Option<&mut MediaEgress>,
    ) -> Result<Transmit, HistoryError> {
        self.record_transport(at, &prepared, egress)?;
        Ok(take_transmit(&mut prepared))
    }

    fn record_transport(
        &mut self,
        at: Instant,
        prepared: &PreparedTransmit,
        egress: Option<&mut MediaEgress>,
    ) -> Result<(), HistoryError> {
        let context = TransmitCommitContext {
            at,
            kind: prepared.kind,
            wire_len: prepared.wire_len,
            path_epoch: prepared.path_epoch,
            rtp: prepared.rtp,
        };
        self.history.preflight_commit(context)?;
        if egress
            .as_deref()
            .is_some_and(|egress| !egress.preflight_commit(prepared))
        {
            return Err(HistoryError::InvalidCommit);
        }
        self.history.commit_preflighted(context)?;
        if let Some(egress) = egress {
            egress.commit(
                at,
                prepared,
                self.history.controller_inputs().bytes_in_flight,
            );
        }
        let bytes = u64::try_from(context.wire_len).unwrap_or(u64::MAX);
        match context.kind {
            DatagramKind::Rtp
                if context
                    .rtp
                    .is_some_and(|rtp| rtp.service == RtpService::Padding) =>
            {
                self.counters.padding_bytes = self.counters.padding_bytes.saturating_add(bytes);
            }
            DatagramKind::Rtp => {
                self.counters.rtp_bytes = self.counters.rtp_bytes.saturating_add(bytes);
            }
            DatagramKind::Rtcp => {
                self.counters.rtcp_bytes = self.counters.rtcp_bytes.saturating_add(bytes);
            }
            DatagramKind::Sctp => {
                self.counters.sctp_bytes = self.counters.sctp_bytes.saturating_add(bytes);
            }
            DatagramKind::Stun | DatagramKind::Dtls => {
                self.counters.protocol_bytes = self.counters.protocol_bytes.saturating_add(bytes);
            }
        }
        Ok(())
    }
}

fn take_transmit(prepared: &mut PreparedTransmit) -> Transmit {
    Transmit {
        kind: prepared.classification,
        target: prepared.target.clone(),
        payload: Bytes::from(std::mem::take(&mut prepared.bytes)),
    }
}

pub struct AcceptedConnection {
    pub connection: RtcConnection,
    pub answer: SdpAnswer,
    pub session: SessionInfo,
    pub rtp_templates: Vec<crate::RtpTemplate>,
}

impl RtcConnection {
    /// Declare bounded ongoing RTP support once, even after an SCTP-only start.
    /// This selects the connection-wide feedback profile without rebuilding its
    /// transport, receive feedback or committed send history. Receipt-history
    /// storage must fit the receive-runtime budget even before an inbound binding;
    /// fixed sent-history backing must also fit its independent allowance.
    /// Capacity leaves the existing profiles and capability state unchanged.
    pub fn set_rtp_capabilities(
        &mut self,
        capabilities: crate::RtpCapabilities,
    ) -> Result<(), crate::RtpConfigurationError> {
        // Only the typed UDP bootstrap can initialize capabilities with byte records.
        if self.rtp_configuration.capabilities.is_none() && capabilities.contains_opaque() {
            return Err(crate::RtpConfigurationError::Unsupported);
        }
        self.install_rtp_capabilities(capabilities)
    }

    fn install_rtp_capabilities(
        &mut self,
        capabilities: crate::RtpCapabilities,
    ) -> Result<(), crate::RtpConfigurationError> {
        use crate::RtpConfigurationError as Error;
        self.check_writable().map_err(|_| Error::ConnectionState)?;
        let configuration =
            crate::rtp_config::RtpConfigurationState::with_capabilities(capabilities)?;
        let capabilities = configuration
            .capabilities
            .as_ref()
            .ok_or(Error::ConnectionState)?;
        if let Some(current) = &self.rtp_configuration.capabilities {
            return if current == capabilities {
                Ok(())
            } else {
                Err(Error::CapabilityState)
            };
        }
        if [self.feedback, self.inbound_feedback]
            .into_iter()
            .flatten()
            .any(|feedback| feedback != capabilities.feedback)
        {
            return Err(Error::Unsupported);
        }
        let sent_profile = self
            .commit
            .history
            .prepare_feedback_profile(capabilities.feedback)
            .map_err(|error| match error {
                HistoryError::Exhausted => Error::Capacity,
                HistoryError::InvalidCommit => Error::ConnectionState,
            })?;
        self.ingress.set_feedback_profile(capabilities.feedback)?;
        self.feedback = Some(capabilities.feedback);
        self.inbound_feedback = Some(capabilities.feedback);
        sent_profile.commit();
        if !self.has_negotiated_rtp {
            self.transport
                .configure_rtp_mappings(Box::new([]), Box::new([]), []);
        }
        self.rtp_configuration = configuration;
        Ok(())
    }

    /// Atomically replace the complete desired RTP set. Primary/repair identities
    /// are explicit; incomplete sender observations cannot be represented here.
    pub fn configure_rtp(
        &mut self,
        configuration: crate::RtpConfiguration,
    ) -> Result<(), crate::RtpConfigurationError> {
        use crate::RtpConfigurationError as Error;
        self.check_writable().map_err(|_| Error::ConnectionState)?;
        let update = self.rtp_configuration.stage(configuration)?;
        self.apply_rtp_configuration(update)
    }

    /// Atomically update addressed RTP groups and retire explicit primary SSRCs.
    /// On first use, unmatched bootstrap candidates remain reserved but paused.
    /// Later updates may adopt them; configure_rtp instead retires omissions.
    pub fn update_rtp(
        &mut self,
        patch: crate::RtpConfigurationPatch,
    ) -> Result<(), crate::RtpConfigurationError> {
        use crate::RtpConfigurationError as Error;
        self.check_writable().map_err(|_| Error::ConnectionState)?;
        let update = self.rtp_configuration.stage_patch(patch)?;
        self.apply_rtp_configuration(update)
    }

    /// Pause or resume an installed primary without compiling a replacement or
    /// retiring its physical identity. Pausing cancels only that sender's queued
    /// work; sequence, replay, repair and feedback history remain installed.
    pub fn set_rtp_encoding_active(
        &mut self,
        primary: u32,
        active: bool,
    ) -> Result<(), crate::RtpConfigurationError> {
        self.check_writable()
            .map_err(|_| crate::RtpConfigurationError::ConnectionState)?;
        let Some(update) = self.rtp_configuration.stage_activity(primary, active)? else {
            return Ok(());
        };
        if update.outbound {
            self.egress
                .set_encoding_active(primary, active, self.time.last())?;
            self.cancel_paused_offer();
        } else {
            self.ingress.set_encoding_active(primary, active)?;
        }
        self.transport.configure_rtp_mappings(
            self.rtp_configuration
                .activity_payload_types(&update, false),
            self.rtp_configuration.activity_payload_types(&update, true),
            std::iter::once(update.primary)
                .chain(update.repair)
                .filter(|_| !update.outbound)
                .map(|ssrc| (ssrc, update.active)),
        );
        self.rtp_configuration.commit_activity(update);
        Ok(())
    }

    /// Clone the immutable compilation context without sharing a live runtime.
    pub fn rtp_binding_compiler(
        &self,
    ) -> Result<crate::RtpBindingCompiler, crate::RtpConfigurationError> {
        self.rtp_configuration.compiler()
    }

    /// Apply static descriptions against this connection's current registry.
    /// Wrong capability contexts and live conflicts leave all installed state unchanged.
    pub fn configure_compiled_rtp(
        &mut self,
        configuration: crate::CompiledRtpConfiguration,
    ) -> Result<(), crate::RtpConfigurationError> {
        self.check_writable()
            .map_err(|_| crate::RtpConfigurationError::ConnectionState)?;
        let update = self.rtp_configuration.stage_compiled(configuration)?;
        self.apply_rtp_configuration(update)
    }

    /// Replace only the addressed groups, preserving all unrelated bindings.
    pub fn update_compiled_rtp(
        &mut self,
        patch: crate::CompiledRtpConfigurationPatch,
    ) -> Result<(), crate::RtpConfigurationError> {
        self.check_writable()
            .map_err(|_| crate::RtpConfigurationError::ConnectionState)?;
        let update = self.rtp_configuration.stage_compiled_patch(patch)?;
        self.apply_rtp_configuration(update)
    }

    fn apply_rtp_configuration(
        &mut self,
        update: crate::rtp_config::RtpConfigurationUpdate,
    ) -> Result<(), crate::RtpConfigurationError> {
        use crate::RtpConfigurationError as Error;
        let staged = &update.bindings;
        for (physical, _) in staged {
            let encoding = physical.encoding();
            if [Some(encoding.primary), encoding.repair]
                .into_iter()
                .flatten()
                .any(|id| {
                    (if physical.outbound {
                        self.ingress.has_issued_ssrc(id)
                    } else {
                        self.egress.has_issued_ssrc(id)
                    }) || id == self.ingress.control_ssrc()
                })
            {
                return Err(Error::Collision);
            }
        }
        let ingress = self.ingress.stage_configuration(
            staged,
            &update.removed_inbound.iter().copied().collect::<Vec<_>>(),
            update.scope,
        )?;
        let egress = self.egress.stage_configuration(
            staged,
            &self.protocol_randomness,
            &update.removed_outbound.iter().copied().collect::<Vec<_>>(),
            update.scope,
        )?;
        let (reserved, new_inbound) = self.rtp_configuration.inbound_reservation(&update);
        let retiring = self.ingress.retiring_ssrcs(&ingress);
        if !self
            .transport
            .can_admit_ssrcs(reserved, &new_inbound, &retiring)
        {
            return Err(Error::Capacity);
        }
        let inbound = self.rtp_configuration.payload_types(&update, false);
        let outbound = self.rtp_configuration.payload_types(&update, true);
        for ssrc in self.egress.retiring_ssrcs(&egress) {
            // A submitted send still owns its preflighted feedback slot until
            // the writer settles it, even if the sender is removed first.
            if !self.handoff.as_ref().is_some_and(|handoff| {
                !matches!(handoff.state, HandoffState::Offered)
                    && handoff.prepared.rtp.is_some_and(|rtp| rtp.ssrc == ssrc)
            }) {
                self.commit.history.retire_source(ssrc);
            }
        }
        let retired = self.ingress.commit_configuration(ingress);
        debug_assert!(retired.iter().eq(retiring.iter()));
        self.transport.retire_inbound_ssrcs(retired);
        if self.egress.commit_configuration(egress, self.time.last())
            && let Some(handoff) = self.handoff.as_mut()
        {
            if matches!(handoff.state, HandoffState::Offered) {
                self.handoff = None;
            } else {
                handoff.state = HandoffState::SenderRemoved;
            }
        }
        self.cancel_paused_offer();
        self.transport.reserve_inbound_ssrcs(reserved, &new_inbound);
        self.transport.configure_rtp_mappings(
            inbound,
            outbound,
            update
                .inbound_membership
                .iter()
                .map(|(&ssrc, &active)| (ssrc, active)),
        );
        self.rtp_configuration.commit(update);
        Ok(())
    }

    /// Includes issued and retired RTP identities and the local RTCP reporter.
    pub fn rtp_ssrc_reserved(&self, ssrc: u32) -> bool {
        ssrc == self.ingress.control_ssrc()
            || self.ingress.has_issued_ssrc(ssrc)
            || self.egress.has_issued_ssrc(ssrc)
    }

    /// Materialize the accepted typed set. This explicit snapshot is proportional
    /// to the live set; None means no typed update has yet been accepted.
    pub fn rtp_configuration(&self) -> Option<crate::RtpConfiguration> {
        self.rtp_configuration.snapshot()
    }

    /// Installed primary SSRC and payload type for a single-encoding MID, even when paused.
    pub fn rtp_sender(&self, mid: &str) -> Option<(u32, u8)> {
        self.egress.rtp_sender(mid)
    }

    /// Resolve an installed outbound primary, never a retired or repair SSRC.
    pub fn rtp_sender_mid(&self, primary: u32) -> Option<&str> {
        self.egress.sender_mid(primary)
    }

    /// The committed receive metadata for a typed inbound primary SSRC.
    /// Metadata remains available while the encoding is paused, but not after
    /// retirement. A bootstrap-only or outbound identity has no typed binding.
    pub fn rtp_receive_binding(&self, primary: u32) -> Option<crate::RtpReceiveBinding<'_>> {
        if !self.rtp_configuration.is_typed_inbound_primary(primary) {
            return None;
        }
        self.ingress.typed_receive_binding(primary)
    }

    /// Resolve a configured rank only while the complete inbound group still
    /// matches. Paused encodings retain their rank and negotiated metadata.
    pub fn rtp_receive_binding_at(
        &self,
        group: &crate::CompiledRtpBinding,
        rank: usize,
    ) -> Option<crate::RtpReceiveBinding<'_>> {
        let primary = self.rtp_configuration.inbound_primary_at(group, rank)?;
        self.ingress.typed_receive_binding(primary)
    }

    /// Receive metadata for an authenticated, discovered SDP primary in a
    /// single-primary section. This describes transport state, not publication
    /// authorization, and never substitutes for an uncommitted typed binding.
    pub fn sdp_receive_binding(&self, primary: u32) -> Option<crate::RtpReceiveBinding<'_>> {
        self.ingress.sdp_receive_binding(primary)
    }

    /// Negotiated format of this outbound primary, independent of its payload
    /// type. Without an SSRC, the MID must identify a single active encoding.
    pub fn rtp_egress_profile(
        &self,
        mid: &str,
        primary: Option<u32>,
    ) -> Option<crate::CodecProfile> {
        self.egress.profile(mid, primary)
    }

    /// Wire form for the installed primary, including while paused. Without a
    /// primary SSRC the MID must resolve to exactly one active encoding.
    pub fn rtp_egress_extension_form(
        &self,
        mid: &str,
        primary: Option<u32>,
    ) -> Option<crate::RtpExtensionForm> {
        self.egress.extension_form(mid, primary)
    }

    /// Exact video FID declared in the bootstrap answer, including paused
    /// senders. This identifies the pair independently of the negotiated packet
    /// feedback mode and does not prove the peer applied the receive description.
    pub fn rtp_egress_answer_fid(&self, mid: &str, primary: u32) -> Option<[u32; 2]> {
        self.egress.declared_answer_fid(mid, Some(primary))
    }

    /// Highest committed primary index and extended Sender Report timestamp
    /// for the installed primary. Queued and cancelled transmissions do not count.
    pub fn rtp_egress_progress(
        &self,
        mid: &str,
        primary: Option<u32>,
    ) -> Option<crate::RtpEgressProgress> {
        self.egress.progress(mid, primary)
    }

    /// The installed output ID for a caller-supplied semantic media extension.
    pub fn rtp_egress_extension_id(
        &self,
        mid: &str,
        primary: Option<u32>,
        uri: &str,
    ) -> Option<u8> {
        self.egress.extension_id(mid, primary, uri)
    }

    #[allow(
        clippy::result_large_err,
        reason = "return the original packet on rejection"
    )]
    pub fn write_rtp_encoding(
        &mut self,
        at: Instant,
        mid: &str,
        primary: u32,
        packet: RtpWrite,
    ) -> Result<(), RejectedRtp> {
        self.write_rtp_bounded(at, mid, Some(primary), packet, crate::BoundedRtp::PATH)
    }

    #[allow(
        clippy::result_large_err,
        reason = "keep caller-owned input inline instead of allocating an error wrapper"
    )]
    pub fn write_rtp(
        &mut self,
        at: Instant,
        mid: &str,
        packet: RtpWrite,
    ) -> Result<(), RejectedRtp> {
        self.write_rtp_bounded(at, mid, None, packet, crate::BoundedRtp::PATH)
    }

    /// Admit only when both primary and negotiated RTX fit the current leg.
    /// The byte budget is at the selected UDP or ICE-TCP handoff, after SRTP
    /// and any RFC 4571 framing. Rejection leaves the RTP index unconsumed.
    /// When supplied, the output clock anchor identifies the committed output
    /// epoch for canonical Sender Report projection.
    #[allow(
        clippy::result_large_err,
        reason = "return the original packet on rejection"
    )]
    pub fn write_rtp_bounded(
        &mut self,
        at: Instant,
        mid: &str,
        primary: Option<u32>,
        packet: RtpWrite,
        policy: crate::BoundedRtp,
    ) -> Result<(), RejectedRtp> {
        self.prepare_rtp_bounded(at, mid, primary, packet, policy)
            .map(crate::PreparedRtp::submit)
    }

    /// Reserve one exact packet until submitted or cancelled. The exclusive
    /// borrow prevents reconfiguration or path changes between these calls.
    pub fn prepare_rtp_bounded(
        &mut self,
        at: Instant,
        mid: &str,
        primary: Option<u32>,
        packet: RtpWrite,
        policy: crate::BoundedRtp,
    ) -> Result<crate::PreparedRtp<'_>, RejectedRtp> {
        self.prepare_rtp_with_fid(at, mid, primary, packet, policy, None)
    }

    /// Supply the unchanged source payload for this connection's repair miss.
    /// Admission reuses the original output projection and the ordinary RTX writer.
    pub fn restore_repair(&mut self, at: Instant, miss: crate::RepairMiss, payload: &[u8]) -> bool {
        self.check_writable().is_ok()
            && self.transport.can_send_user_data()
            && self
                .egress
                .restore_repair(self.time.observe(at), miss, payload)
                .is_some()
    }

    /// Shared pacing and maintenance wakeup, not a promise of available capacity.
    pub fn rtp_send_deadline(&self, at: Instant) -> Option<Instant> {
        self.transport
            .can_send_user_data()
            .then(|| self.egress.next_deadline(at))
            .flatten()
    }

    /// Admit an opaque packet for a qualified, answer-installed FID pair on direct UDP.
    ///
    /// Uses the minimum authenticated primary layout (base header and codec bytes),
    /// even for RTX-first input. The caller must supply unchanged codec bytes from
    /// the qualified source and confirm that the receiver applied the answer.
    #[allow(
        clippy::result_large_err,
        reason = "return the original packet on rejection"
    )]
    pub fn write_rtp_bounded_answer_fid(
        &mut self,
        at: Instant,
        mid: &str,
        primary: Option<u32>,
        packet: RtpWrite,
        policy: crate::BoundedRtp,
        pair: [u32; 2],
    ) -> Result<(), RejectedRtp> {
        use pulsebeam_core::{
            fabric::SRTP_GCM_TAG_BYTES as GCM_TAG, rtp_wire::RTP_HEADER_BYTES as BASE_RTP_HEADER,
        };
        if policy.scope.is_none()
            || self.feedback != Some(PacketFeedbackKind::Rfc8888)
            || self.transport.rtp_wire_bytes(BASE_RTP_HEADER).ok()
                != Some(BASE_RTP_HEADER + GCM_TAG)
        {
            return Err(RejectedRtp {
                reason: WriteError::InvalidState,
                packet,
            });
        }
        if !packet.extensions.is_empty() {
            return Err(RejectedRtp {
                reason: WriteError::InvalidRtp,
                packet,
            });
        }
        let Some(source_primary_plaintext_bytes) =
            BASE_RTP_HEADER.checked_add(packet.payload.len())
        else {
            return Err(RejectedRtp {
                reason: WriteError::RtpTooLarge,
                packet,
            });
        };
        self.write_rtp_bounded_with_fid(
            at,
            mid,
            primary,
            packet,
            policy,
            Some(AnswerFidBudget {
                pair,
                source_primary_plaintext_bytes: Some(source_primary_plaintext_bytes),
            }),
        )
    }

    /// Permit MID omission at the wire ceiling for an exact FID already known
    /// to the receiver on direct UDP. Other paths retain MID.
    #[allow(
        clippy::result_large_err,
        reason = "return the original packet on rejection"
    )]
    pub fn write_fabric_rtp_bounded(
        &mut self,
        at: Instant,
        mid: &str,
        primary: Option<u32>,
        packet: RtpWrite,
        policy: crate::BoundedRtp,
        pair: [u32; 2],
    ) -> Result<(), RejectedRtp> {
        if policy.scope.is_none() {
            return Err(RejectedRtp {
                reason: WriteError::InvalidState,
                packet,
            });
        }
        let fid = self.fabric_fid_budget(Some(pair));
        self.write_rtp_bounded_with_fid(at, mid, primary, packet, policy, fid)
    }

    fn fabric_fid_budget(&self, pair: Option<[u32; 2]>) -> Option<AnswerFidBudget> {
        pair.filter(|_| self.transport.direct_udp_rtp_epoch().is_some())
            .map(|pair| AnswerFidBudget {
                pair,
                source_primary_plaintext_bytes: None,
            })
    }

    /// Packetization limit on the current client path, retaining MID and
    /// reserving negotiated RTX. Admission rechecks the path for every write.
    pub fn fabric_rtp_payload_budget(
        &self,
        mid: &str,
        primary: Option<u32>,
        extensions: &[crate::RtpExtension],
        max_wire_bytes: usize,
    ) -> Result<pulsebeam_core::media::PacketBudget, WriteError> {
        self.check_writable()?;
        if self.transport.state() != TransportState::Connected {
            return Err(WriteError::InvalidState);
        }
        let (original, repair) = self.egress.rtp_sizes(mid, primary, 0, extensions, true)?;
        let overhead = self.protected_rtp_size(original.max(repair.unwrap_or_default()))?;
        max_wire_bytes
            .min(pulsebeam_core::fabric::MAX_CLIENT_RTP_BYTES)
            .checked_sub(overhead)
            .and_then(pulsebeam_core::media::PacketBudget::new)
            .ok_or(WriteError::RtpTooLarge)
    }

    fn protected_rtp_size(&self, plaintext: usize) -> Result<usize, WriteError> {
        self.transport
            .rtp_wire_bytes(plaintext)
            .map_err(|error| match error {
                pulsebeam_transport::dtls_srtp::SrtpError::OutputTooLarge => {
                    WriteError::RtpTooLarge
                }
                _ => WriteError::InvalidState,
            })
    }

    /// Check the exact layout before staging a packet in a picture transaction.
    pub fn check_fabric_rtp(
        &self,
        mid: &str,
        primary: Option<u32>,
        packet: &RtpWrite,
        policy: crate::BoundedRtp,
        pair: Option<[u32; 2]>,
    ) -> Result<(), WriteError> {
        self.bounded_rtp_layout(mid, primary, packet, policy, self.fabric_fid_budget(pair))
            .map(|_| ())
    }

    // A portable 64 KiB message needs 84 packets at the 782-byte DD budget.
    pub const MAX_RTP_ADMISSION_BATCH: usize = 84;

    /// Admit one sender's ordered RTP writes together, or leave its queue unchanged.
    /// The first write can replace the old queue; the batch must share one scope
    /// owner. A failed handoff abandons the unissued remainder of this unit;
    /// it cannot undo earlier transmissions or reuse a protected index.
    pub fn write_fabric_rtp_batch(
        &mut self,
        at: Instant,
        mid: &str,
        primary: Option<u32>,
        packets: Vec<(RtpWrite, crate::BoundedRtp)>,
        pair: Option<[u32; 2]>,
    ) -> Result<(), WriteError> {
        self.write_scoped_batch(at, mid, primary, packets, pair, BatchStart::Regular)
    }

    fn write_scoped_batch(
        &mut self,
        at: Instant,
        mid: &str,
        primary: Option<u32>,
        packets: Vec<(RtpWrite, crate::BoundedRtp)>,
        pair: Option<[u32; 2]>,
        start: BatchStart,
    ) -> Result<(), WriteError> {
        let at = self.time.observe(at);
        let owner = packets
            .first()
            .and_then(|(_, policy)| policy.scope)
            .ok_or(WriteError::InvalidRtp)?
            .owner();
        if packets.len() > Self::MAX_RTP_ADMISSION_BATCH {
            return Err(WriteError::InvalidRtp);
        }
        let answer_budget = self.fabric_fid_budget(pair);
        let mut writes = Vec::with_capacity(packets.len());
        let mut previous = None;
        for (packet, policy) in packets {
            if policy.scope.is_none_or(|scope| scope.owner() != owner)
                || previous
                    .is_some_and(|sequence| policy.replace_queued || packet.sequence <= sequence)
            {
                return Err(WriteError::InvalidRtp);
            }
            let layout = self.bounded_rtp_layout(mid, primary, &packet, policy, answer_budget)?;
            previous = Some(packet.sequence);
            writes.push((packet, policy, layout, 0));
        }
        self.egress.admit_batch(at, mid, primary, start, writes)
    }

    /// Preserve negotiated extensions while allowing MID omission for an exact
    /// FID already known to the receiver on direct UDP. The caller must supply
    /// the matched protected primary size and the pair from the receive binding.
    #[allow(
        clippy::result_large_err,
        reason = "return the original packet on rejection"
    )]
    pub fn write_rtp_bounded_matched_primary(
        &mut self,
        at: Instant,
        mid: &str,
        primary: Option<u32>,
        packet: RtpWrite,
        policy: crate::BoundedRtp,
        pair: [u32; 2],
    ) -> Result<(), RejectedRtp> {
        if policy.scope.is_none() || policy.max_primary_wire_bytes.is_none() {
            return Err(RejectedRtp {
                reason: WriteError::InvalidState,
                packet,
            });
        }
        self.write_rtp_bounded_with_fid(
            at,
            mid,
            primary,
            packet,
            policy,
            Some(AnswerFidBudget {
                pair,
                source_primary_plaintext_bytes: None,
            }),
        )
    }

    #[allow(
        clippy::result_large_err,
        reason = "return the original packet on rejection"
    )]
    fn write_rtp_bounded_with_fid(
        &mut self,
        at: Instant,
        mid: &str,
        primary: Option<u32>,
        packet: RtpWrite,
        policy: crate::BoundedRtp,
        answer_budget: Option<AnswerFidBudget>,
    ) -> Result<(), RejectedRtp> {
        self.prepare_rtp_with_fid(at, mid, primary, packet, policy, answer_budget)
            .map(crate::PreparedRtp::submit)
    }

    fn prepare_rtp_with_fid(
        &mut self,
        at: Instant,
        mid: &str,
        primary: Option<u32>,
        packet: RtpWrite,
        policy: crate::BoundedRtp,
        answer_budget: Option<AnswerFidBudget>,
    ) -> Result<crate::PreparedRtp<'_>, RejectedRtp> {
        let at = self.time.observe(at);
        let layout = match self.bounded_rtp_layout(mid, primary, &packet, policy, answer_budget) {
            Ok(layout) => layout,
            Err(reason) => return Err(RejectedRtp { reason, packet }),
        };
        self.egress
            .prepare_with_policy(at, mid, primary, packet, policy, layout)
            .map_err(|(reason, packet)| RejectedRtp { reason, packet })
    }

    pub(crate) fn check_rtp_layout(
        &self,
        mid: &str,
        primary: u32,
        packet: &RtpWrite,
        policy: crate::BoundedRtp,
    ) -> Result<(), WriteError> {
        self.bounded_rtp_layout(mid, Some(primary), packet, policy, None)
            .map(|_| ())
    }

    fn bounded_rtp_layout(
        &self,
        mid: &str,
        primary: Option<u32>,
        packet: &RtpWrite,
        policy: crate::BoundedRtp,
        answer_budget: Option<AnswerFidBudget>,
    ) -> Result<MediaLayout, WriteError> {
        let check_size = |emit_mid| {
            let (original, repair) = self
                .egress
                .plaintext_rtp_sizes(mid, primary, packet, emit_mid)?;
            if answer_budget
                .and_then(|budget| budget.source_primary_plaintext_bytes)
                .is_some_and(|limit| original > limit)
            {
                return Err(WriteError::RtpTooLarge);
            }
            for (bytes, primary_limit) in std::iter::once((original, policy.max_primary_wire_bytes))
                .chain(repair.map(|repair| (repair, None)))
            {
                let protected = self.protected_rtp_size(bytes)?;
                if protected > policy.max_wire_bytes
                    || primary_limit.is_some_and(|limit| protected > limit)
                {
                    return Err(WriteError::RtpTooLarge);
                }
            }
            Ok(())
        };
        self.check_writable()?;
        if self.transport.state() != TransportState::Connected {
            return Err(WriteError::InvalidState);
        }
        let path = if let Some(budget) = answer_budget {
            if self.egress.fid(
                mid,
                primary,
                budget.source_primary_plaintext_bytes.is_some(),
            ) != Some(budget.pair)
                || self.egress.progress(mid, primary).is_none()
            {
                return Err(WriteError::InvalidState);
            }
            Some(
                self.transport
                    .direct_udp_rtp_epoch()
                    .ok_or(WriteError::InvalidState)?,
            )
        } else if policy.scope.is_some() {
            Some(
                self.transport
                    .authenticated_rtp_epoch()
                    .ok_or(WriteError::InvalidState)?,
            )
        } else {
            None
        };
        let emit_mid = match check_size(true) {
            Ok(()) => true,
            Err(WriteError::RtpTooLarge) if answer_budget.is_some() => {
                check_size(false)?;
                false
            }
            Err(reason) => return Err(reason),
        };
        Ok(MediaLayout { emit_mid, path })
    }

    fn check_writable(&self) -> Result<(), WriteError> {
        match self.lifecycle {
            Lifecycle::Open => Ok(()),
            Lifecycle::Closing { .. } => Err(WriteError::InvalidState),
            Lifecycle::ClosedPending(_) | Lifecycle::Closed(_) => Err(WriteError::Closed),
        }
    }

    /// Aggregate application demand in media-payload bits/s, not capacity or a reservation.
    /// None and zero clear speculative padding demand without preventing primary RTP.
    pub fn set_desired_bitrate(&mut self, bitrate: Option<MediaPayloadBitrate>) {
        self.egress.set_desired_bitrate(bitrate);
    }

    /// Discard uncommitted writes without resetting primary numbering, repairs or congestion history.
    pub fn discard_pending_rtp(&mut self, mid: &str) -> Result<(), WriteError> {
        self.check_writable()?;
        if self.egress.pending_primary_mid() == Some(mid) {
            self.withdraw_handoff(false)?;
        }
        self.egress.discard_pending(mid)
    }

    /// Drop unsent primary media for this scope, including a protected
    /// datagram not yet accepted by the adapter. Committed repair is retained.
    pub fn discard_pending_rtp_scope(
        &mut self,
        scope: crate::MediaScope,
    ) -> Result<(), WriteError> {
        self.check_writable()?;
        if self
            .egress
            .pending_primary_scope()
            .is_some_and(|pending| scope.includes(pending))
        {
            self.withdraw_handoff(false)?;
        }
        self.egress.discard_pending_scope(scope);
        Ok(())
    }

    /// Cancel a retired branch's unsent media and stop generating sender reports
    /// and padding for it. The next committed primary can establish a new scope.
    pub fn retire_rtp_scope(&mut self, scope: crate::MediaScope) -> Result<(), WriteError> {
        self.check_writable()?;
        if self
            .egress
            .pending_scope()
            .is_some_and(|pending| scope.includes(pending))
        {
            self.withdraw_handoff(true)?;
        }
        self.egress.retire_scope(scope);
        Ok(())
    }

    /// Ask the live RTX sender to replay a previously received primary once.
    /// The caller owns downstream eligibility, coalescing and the response deadline.
    pub fn request_rtp_repair(&mut self, ssrc: u32, position: u64) -> Result<(), WriteError> {
        self.check_writable()?;
        self.send_feedback(self.ingress.repair_control(ssrc, position)?)
    }

    /// Issue a fresh FIR on a negotiated, already discovered primary. A
    /// suppressed request is not queued for retry.
    pub fn request_full_intra(&mut self, at: Instant, ssrc: u32) -> Result<(), WriteError> {
        self.check_writable()?;
        self.ingress
            .request_full_intra(self.time.observe(at), ssrc, |packet| {
                self.transport
                    .send_rtcp(packet)
                    .map_err(|_| WriteError::InvalidState)
            })
    }

    /// Report picture loss to a negotiated PLI sender.
    pub fn request_keyframe(&mut self, ssrc: u32) -> Result<(), WriteError> {
        self.check_writable()?;
        self.send_feedback(self.ingress.keyframe_control(ssrc)?)
    }

    fn send_feedback(&mut self, packet: Vec<u8>) -> Result<(), WriteError> {
        self.transport
            .send_rtcp(&packet)
            .map_err(|_| WriteError::InvalidState)?;
        self.ingress.control_queued(&packet);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn assert_rtp_only(&self) {
        assert!(
            self.sctp.is_none(),
            "RTP-only sessions cannot own SCTP streams or deadlines"
        );
    }

    #[cfg(test)]
    pub(crate) fn test_feedback_received_packets(&self) -> u64 {
        self.commit.history.counters().received
    }

    #[cfg(test)]
    pub(crate) fn test_receive_runtime_bytes(&self) -> usize {
        self.ingress.test_runtime_bytes()
    }

    #[cfg(test)]
    pub(crate) fn test_inbound_guard_bytes(&self) -> (usize, usize) {
        (
            self.ingress.test_terminal_guard_bytes(),
            self.transport.test_retired_guard_bytes(),
        )
    }

    pub fn retire_encoding(&mut self, ssrc: u32) -> Result<(), WriteError> {
        self.check_writable()?;
        if self.rtp_configuration.is_control_primary(ssrc) {
            return Err(WriteError::InvalidState);
        }
        let identities = self.ingress.retire(ssrc)?;
        self.transport
            .retire_inbound_ssrcs(identities.into_iter().flatten());
        Ok(())
    }

    /// Smaller of the local receive reservation and peer send ceiling, available before open.
    pub fn data_message_limit(&self) -> Option<usize> {
        self.sctp.as_ref().map(Association::message_limit)
    }

    /// Actual bidirectional SCTP stream count, not the number of free channels.
    /// IDs must be below this count. None means SCTP is not connected/available.
    pub fn data_channel_capacity(&self) -> Option<u16> {
        self.sctp.as_ref().and_then(Association::stream_capacity)
    }

    /// Unsent SCTP payload bytes for one known channel, without a stats snapshot.
    /// Excludes payload already in flight and is not the retained send-credit charge.
    /// Returns None when the association or channel is absent.
    pub fn data_channel_queued_payload_bytes(
        &self,
        installation: crate::DataChannelInstallation,
    ) -> Option<usize> {
        self.sctp
            .as_ref()?
            .channel_queued_payload_bytes(installation)
    }

    /// Install an exact explicitly identified negotiated channel. RTC retains a
    /// funded request while SCTP connects or the prior SID lifetime resets.
    /// Admission consumes no caller retry loop and does not imply usability.
    pub fn install_data_channel(
        &mut self,
        at: Instant,
        config: DataChannelConfig,
    ) -> Result<crate::DataChannelInstallation, (WriteError, DataChannelConfig)> {
        let at = self.time.observe(at);
        if let Err(reason) = self.check_writable() {
            return Err((reason, config));
        }
        let Some(sctp) = self.sctp.as_mut() else {
            return Err((WriteError::InvalidState, config));
        };
        sctp.install(at, config)
    }

    /// Read the actual state of this installation lifetime, not the current SID
    /// occupant. Existing channel events wake the caller; query this token before
    /// attaching a completion. None means canceled, failed, retired or unavailable.
    pub fn data_channel_installation(
        &self,
        installation: crate::DataChannelInstallation,
    ) -> Option<crate::DataChannelInstallationState> {
        self.sctp.as_ref()?.installation_state(installation)
    }

    /// Cancel only this installation. Before physical admission no reset is
    /// needed; after admission closure still retains RTC's full reuse barrier.
    /// Stale tokens are no-ops and cannot close a replacement.
    pub fn cancel_data_channel_installation(
        &mut self,
        at: Instant,
        installation: crate::DataChannelInstallation,
    ) -> Result<(), WriteError> {
        let at = self.time.observe(at);
        self.sctp
            .as_mut()
            .ok_or(WriteError::InvalidState)?
            .cancel_installation(at, installation)
    }

    /// Accept one message only on this open installation lifetime. Success is
    /// SCTP send admission, not delivery to the peer.
    pub fn send_installed_data(
        &mut self,
        at: Instant,
        installation: crate::DataChannelInstallation,
        message: bytes::Bytes,
    ) -> Result<(), RejectedData> {
        let at = self.time.observe(at);
        if let Err(reason) = self.check_writable() {
            return Err(RejectedData { reason, message });
        }
        let Some(sctp) = self.sctp.as_mut() else {
            return Err(RejectedData {
                reason: WriteError::InvalidState,
                message,
            });
        };
        sctp.send_installed(at, installation, message)
            .map_err(|(reason, message)| RejectedData { reason, message })
    }

    pub fn close(&mut self, at: Instant, deadline: Instant) -> Result<(), WriteError> {
        let at = self.time.observe(at);
        if matches!(self.lifecycle, Lifecycle::Closing { .. }) {
            return Ok(());
        }
        self.check_writable()?;
        self.lifecycle = Lifecycle::Closing { deadline };
        self.handoff = None;
        self.egress.begin_shutdown();
        if let Some(sctp) = self.sctp.as_mut() {
            sctp.begin_shutdown(at, deadline);
        }
        Ok(())
    }

    /// Whether the caller can advance to the next datagram without losing
    /// attribution of the previous datagram's transport events or changing
    /// the path underneath a protected transmit awaiting disposition.
    pub fn can_advance_ingress(&self) -> bool {
        self.handoff.is_none() && !self.transport.has_pending_events()
    }

    pub fn receive(
        &mut self,
        at: Instant,
        arrival: Instant,
        input: NetworkInput,
    ) -> Result<(), ReceiveError> {
        let at = self.time.observe(at);
        if matches!(
            self.lifecycle,
            Lifecycle::ClosedPending(_) | Lifecycle::Closed(_)
        ) {
            return Err(ReceiveError::Closed);
        }
        if arrival > at {
            return Err(ReceiveError::InvalidObservation);
        }
        self.transport
            .receive(at, arrival, input)
            .map_err(|error| match error {
                crate::transport::TransportError::Closed => ReceiveError::Closed,
                crate::transport::TransportError::QueueFull => ReceiveError::InputLimitExceeded,
                _ => ReceiveError::InvalidNetworkEnvelope,
            })
    }

    pub fn sender_report_due(&self, at: Instant) -> bool {
        self.egress.sender_report_due(at)
    }

    /// Supply the caller's authoritative report instant for the next poll at `at`.
    /// An unrepresentable UTC label (`None`) defers RTCP without deferring RTP.
    pub fn set_sender_report_time(&mut self, at: Instant, time: Option<crate::SenderReportTime>) {
        self.egress.set_sender_report_time(at, time);
    }

    /// Performs one bounded service turn and returns an owned value.
    /// Callers may collect a bounded batch, then must service it promptly before
    /// requesting more finalized work. Budget exhaustion needs an immediate
    /// continuation; an `Idle` wakeup due now also denotes runnable work.
    /// After `Closed`, later polls return `Idle` without a wakeup.
    pub fn poll(&mut self, at: Instant) -> Output {
        self.poll_inner(at, None, false)
    }

    /// Performs the same bounded service turn as `poll`, with a synchronous
    /// observation of any resolved authenticated RTP attempt before primary
    /// deduplication or RTX normalization. Does not change RTC delivery.
    pub fn poll_with_rtp_observer(
        &mut self,
        at: Instant,
        observer: &mut impl for<'packet> FnMut(AuthenticatedRtp<'packet>),
    ) -> Output {
        self.poll_inner(at, Some(observer), false)
    }

    /// Poll with an explicit adapter handoff for protected media and Sender
    /// Reports. Resolve `Output::Handoff` before polling this connection again.
    /// Protocol and SCTP outputs keep the `Output::Transmit` contract.
    pub fn poll_for_handoff(
        &mut self,
        at: Instant,
        observer: Option<&mut dyn for<'packet> FnMut(AuthenticatedRtp<'packet>)>,
    ) -> Output {
        self.poll_inner(at, observer, true)
    }

    /// Test that the offered datagram still belongs to the selected path. The
    /// adapter must also check its own socket and forwarding authorization.
    pub fn handoff_pending(&self, id: u64) -> bool {
        self.handoff.as_ref().is_some_and(|handoff| {
            handoff.id == id && self.transport.prepared_path_is_current(&handoff.prepared)
        })
    }

    /// Transfer disposition to an asynchronous writer. After this point
    /// scope withdrawal cannot decide whether the write reached the socket.
    /// The adapter must resolve even a refused enqueue.
    pub fn submit_handoff(&mut self, id: u64) -> bool {
        let Some(handoff) = self.handoff.as_mut().filter(|handoff| {
            handoff.id == id
                && matches!(handoff.state, HandoffState::Offered)
                && self.transport.prepared_path_is_current(&handoff.prepared)
        }) else {
            return false;
        };
        handoff.state = HandoffState::Submitted;
        true
    }

    fn cancel_paused_offer(&mut self) {
        if let Some(handoff) = &self.handoff
            && matches!(handoff.state, HandoffState::Offered)
            && self.egress.pending_sender_paused()
        {
            self.resolve_handoff(handoff.id, false);
        }
    }

    fn withdraw_handoff(&mut self, retire: bool) -> Result<(), WriteError> {
        let handoff = self.handoff.as_mut().ok_or(WriteError::InvalidState)?;
        if matches!(handoff.state, HandoffState::Offered) {
            let id = handoff.id;
            self.resolve_handoff(id, false);
        } else if retire {
            handoff.state = HandoffState::Retired;
        }
        Ok(())
    }

    /// Resolve one protected send from the final adapter acceptance result.
    /// An unknown or already resolved ID does not mutate send state. A pending
    /// datagram from a retired path is discarded without committing it.
    pub fn resolve_handoff(&mut self, id: u64, accepted: bool) -> bool {
        let Some(handoff) = self.handoff.take_if(|handoff| handoff.id == id) else {
            return false;
        };
        let removed = matches!(handoff.state, HandoffState::SenderRemoved);
        let retired = matches!(handoff.state, HandoffState::Retired)
            .then(|| self.egress.pending_primary_scope())
            .flatten();
        let current = self.transport.prepared_path_is_current(&handoff.prepared);
        if !accepted || !current {
            let refused = current && matches!(handoff.state, HandoffState::Submitted);
            self.egress.reject_protected(handoff.at, refused);
        } else if self
            .commit
            .record_transport(
                handoff.at,
                &handoff.prepared,
                (!removed).then_some(&mut self.egress),
            )
            .is_err()
        {
            self.abort();
            return false;
        } else if removed {
            // Keep wire and congestion accounting, never rebuild retired RTX state.
            self.egress.commit_wire(
                handoff.at,
                &handoff.prepared,
                self.commit.history.controller_inputs().bytes_in_flight,
            );
        } else if let Some(scope) = retired {
            // Committing a first primary normally activates periodic reports.
            self.egress.retire_scope(scope);
        }
        if removed && let Some(rtp) = handoff.prepared.rtp {
            self.commit.history.retire_source(rtp.ssrc);
        }
        true
    }

    fn poll_inner(
        &mut self,
        at: Instant,
        observer: Option<&mut RtpObserver<'_>>,
        defer_media: bool,
    ) -> Output {
        if self.handoff.is_some() {
            return Output::Idle {
                next_wakeup: Some(at),
            };
        }
        let at = self.time.observe(at);

        match self.lifecycle {
            Lifecycle::Closed(_) => return Output::Idle { next_wakeup: None },
            Lifecycle::ClosedPending(reason) => {
                self.lifecycle = Lifecycle::Closed(reason);
                return Output::Closed(reason);
            }
            Lifecycle::Open | Lifecycle::Closing { .. } => {}
        }

        if self.time.take_warning() {
            return Output::Event(Event::Warning(ConnectionWarning::ClockRegression));
        }

        if !matches!(
            self.lifecycle,
            Lifecycle::ClosedPending(_) | Lifecycle::Closed(_)
        ) && self
            .transport
            .next_deadline()
            .is_some_and(|deadline| at >= deadline)
            && let Err(error) = self.transport.handle_timeout(at)
            && !matches!(error, TransportError::NotDue)
        {
            let reason = close_reason(error);
            self.lifecycle = Lifecycle::Closed(reason);
            return Output::Closed(reason);
        }

        if let Some(event) = self.transport.poll_event()
            && let Some(output) = self.handle_transport_event(at, event, observer)
        {
            return output;
        }

        if let Some(event) = self.ingress.poll_event() {
            return Output::Event(event);
        }

        if let Some(event) = self.sctp.as_mut().and_then(|sctp| sctp.poll_event(at)) {
            return Output::Event(event);
        }

        // Preserve committed flight before expiration or batched ACKs retire it.
        self.egress
            .observe_bytes_in_flight(self.commit.history.controller_inputs().bytes_in_flight);
        self.commit.history.expire(at, MAX_EXPIRATIONS_PER_POLL);

        if let Some(feedback) = self.ingress.poll_feedback() {
            self.commit.history.process_feedback(feedback);
        }
        if self.commit.history.controller_inputs().exhausted {
            self.lifecycle = Lifecycle::Closed(CloseReason::TransportFailure);
            return Output::Closed(CloseReason::TransportFailure);
        }
        for request in self.ingress.poll_keyframes() {
            self.egress.request_keyframe(request);
        }
        let inputs = self.commit.history.controller_inputs();
        self.controller_feedback.clear();
        self.controller_feedback
            .extend(self.commit.history.controller_samples(at));
        let path_change = inputs
            .path_change
            .map(|change| (change.epoch.0, change.available));
        let feedback_hold = inputs
            .timing
            .and_then(|timing| timing.feedback_hold)
            .unwrap_or_default();
        let fresh_network_feedback = inputs.fresh_network_feedback;
        let bytes_in_flight = inputs.bytes_in_flight;
        let Ok(application_limited) = self.egress.update_controller(
            at,
            path_change,
            &self.controller_feedback,
            feedback_hold,
            fresh_network_feedback,
            bytes_in_flight,
        ) else {
            self.lifecycle = Lifecycle::Closed(CloseReason::TransportFailure);
            return Output::Closed(CloseReason::TransportFailure);
        };
        self.commit.history.clear_controller_inputs();
        self.commit
            .history
            .set_application_limited(application_limited);

        if let Some(repair) = self.ingress.poll_repair()
            && let Some(miss) = self
                .egress
                .request_repair(at, repair.media_ssrc, repair.sequence)
        {
            return Output::Event(Event::RepairMiss(miss));
        }
        if let Some(event) = self.egress.poll_event(at) {
            return Output::Event(event);
        }

        if let Lifecycle::Closing { deadline } = self.lifecycle {
            let sctp_stopped = self.sctp.as_ref().is_none_or(Association::is_stopped);
            if sctp_stopped || at >= deadline {
                if let Some(sctp) = self.sctp.as_mut() {
                    sctp.abort();
                }
                let _ = self.transport.close(at);
                if let Some(prepared) = self.transport.poll_prepared() {
                    return match self.commit.commit_transport(at, prepared, None) {
                        Ok(transmit) => {
                            self.lifecycle = Lifecycle::ClosedPending(CloseReason::Graceful);
                            Output::Transmit(transmit)
                        }
                        Err(_) => {
                            self.lifecycle = Lifecycle::Closed(CloseReason::TransportFailure);
                            Output::Closed(CloseReason::TransportFailure)
                        }
                    };
                }
                self.lifecycle = Lifecycle::Closed(CloseReason::Graceful);
                return Output::Closed(CloseReason::Graceful);
            }
        }

        if matches!(self.lifecycle, Lifecycle::Open)
            && self.transport.can_send_user_data()
            && let Some(packet) = self.ingress.poll_control(at)
        {
            match self.transport.send_rtcp(&packet) {
                Ok(()) => self.ingress.control_queued(&packet),
                Err(TransportError::QueueFull) => (),
                Err(error) => {
                    let reason = close_reason(error);
                    self.lifecycle = Lifecycle::Closed(reason);
                    return Output::Closed(reason);
                }
            }
        }

        if !matches!(
            self.lifecycle,
            Lifecycle::ClosedPending(_) | Lifecycle::Closed(_)
        ) && let Some(prepared) = self.transport.poll_prepared()
        {
            return match self.commit.commit_transport(at, prepared, None) {
                Ok(transmit) => Output::Transmit(transmit),
                Err(_) => {
                    self.lifecycle = Lifecycle::Closed(CloseReason::TransportFailure);
                    Output::Closed(CloseReason::TransportFailure)
                }
            };
        }

        let sctp_ready = self.transport.can_send_user_data()
            && self.sctp.as_ref().is_some_and(Association::has_packet);
        let selected_lane = self.service.select(true, sctp_ready);
        if !matches!(
            self.lifecycle,
            Lifecycle::ClosedPending(_) | Lifecycle::Closed(_)
        ) && selected_lane == Some(UserLane::Sctp)
            && let Some(output) = self.prepare_sctp(at)
        {
            return output;
        }

        if matches!(self.lifecycle, Lifecycle::Open) {
            let history = &mut self.commit.history;
            let mut admission = |rtp, epoch, wire_len| {
                history
                    .prepare_commit(TransmitCommitContext {
                        at,
                        kind: DatagramKind::Rtp,
                        wire_len,
                        path_epoch: Some(epoch),
                        rtp: Some(rtp),
                    })
                    .map_err(|_| TransportError::Admission)
            };
            match self.egress.prepare_one(
                at,
                bytes_in_flight,
                &mut self.transport,
                !sctp_ready,
                &mut admission,
            ) {
                PrepareResult::Prepared => {
                    let Some(mut prepared) = self.transport.poll_prepared() else {
                        self.lifecycle = Lifecycle::Closed(CloseReason::TransportFailure);
                        return Output::Closed(CloseReason::TransportFailure);
                    };
                    let scope = self.egress.pending_scope();
                    if defer_media || scope.is_some() {
                        let context = TransmitCommitContext {
                            at,
                            kind: prepared.kind,
                            wire_len: prepared.wire_len,
                            path_epoch: prepared.path_epoch,
                            rtp: prepared.rtp,
                        };
                        if self.commit.history.preflight_commit(context).is_err()
                            || !self.egress.preflight_commit(&prepared)
                        {
                            self.abort();
                            return Output::Closed(CloseReason::TransportFailure);
                        }
                        let Some(id) = self.next_handoff_id.checked_add(1) else {
                            self.abort();
                            return Output::Closed(CloseReason::TransportFailure);
                        };
                        self.next_handoff_id = id;
                        let transmit = take_transmit(&mut prepared);
                        self.handoff = Some(MediaHandoff {
                            id,
                            at,
                            prepared,
                            state: HandoffState::Offered,
                        });
                        return Output::Handoff {
                            id,
                            scope,
                            transmit,
                        };
                    }
                    return match self
                        .commit
                        .commit_transport(at, prepared, Some(&mut self.egress))
                    {
                        Ok(transmit) => Output::Transmit(transmit),
                        Err(_) => {
                            self.lifecycle = Lifecycle::Closed(CloseReason::TransportFailure);
                            Output::Closed(CloseReason::TransportFailure)
                        }
                    };
                }
                PrepareResult::Fatal => {
                    self.lifecycle = Lifecycle::Closed(CloseReason::TransportFailure);
                    return Output::Closed(CloseReason::TransportFailure);
                }
                PrepareResult::Blocked => {}
            }
        }

        if !matches!(
            self.lifecycle,
            Lifecycle::ClosedPending(_) | Lifecycle::Closed(_)
        ) && selected_lane != Some(UserLane::Sctp)
            && sctp_ready
            && let Some(output) = self.prepare_sctp(at)
        {
            return output;
        }

        if let Some(event) = self.egress.poll_event(at) {
            return Output::Event(event);
        }

        Output::Idle {
            next_wakeup: (!matches!(self.lifecycle, Lifecycle::Closed(_)))
                .then(|| {
                    [
                        // A SACK may unblock a writer without an application event.
                        (self
                            .sctp
                            .as_mut()
                            .is_some_and(Association::take_write_retry)
                            || self.transport.has_pending_output()
                            || self.ingress.has_pending_output()
                            || self.sctp.as_ref().is_some_and(|sctp| {
                                sctp.has_pending_events()
                                    || (self.transport.can_send_user_data() && sctp.has_packet())
                            }))
                        .then_some(at),
                        self.transport.next_deadline(),
                        self.commit.history.next_deadline(at),
                        (matches!(self.lifecycle, Lifecycle::Open)
                            && self.transport.can_send_user_data())
                        .then(|| self.ingress.next_deadline())
                        .flatten(),
                        matches!(self.lifecycle, Lifecycle::Open)
                            .then(|| self.egress.maintenance_deadline(at))
                            .flatten(),
                        self.rtp_send_deadline(at),
                        self.sctp.as_ref().and_then(Association::next_deadline),
                        match self.lifecycle {
                            Lifecycle::Closing { deadline } => Some(deadline),
                            _ => None,
                        },
                    ]
                    .into_iter()
                    .flatten()
                    .min()
                })
                .flatten(),
        }
    }

    fn handle_transport_event(
        &mut self,
        at: Instant,
        event: TransportEvent,
        observer: Option<&mut RtpObserver<'_>>,
    ) -> Option<Output> {
        match event {
            TransportEvent::AuthenticatedPath(path) => {
                Some(Output::Event(Event::AuthenticatedPath(path)))
            }
            TransportEvent::StateChanged(TransportState::Connected) => {
                if let Some(sctp) = self.sctp.as_mut() {
                    sctp.connect(at);
                }
                Some(Output::Event(Event::Connected))
            }
            TransportEvent::StateChanged(TransportState::Failed) => {
                self.lifecycle = Lifecycle::Closed(CloseReason::TransportFailure);
                Some(Output::Closed(CloseReason::TransportFailure))
            }
            TransportEvent::StateChanged(_) | TransportEvent::IceStateChanged(_) => None,
            TransportEvent::SelectedPathChanged { current, epoch, .. } => {
                self.commit.history.path_changed(epoch, current.is_some());
                None
            }
            TransportEvent::Rtp {
                arrival,
                path_epoch,
                bytes,
                protected_bytes,
                index,
                ecn,
            } => {
                let protection = crate::rtp::RtpProtection {
                    bytes: protected_bytes,
                    index,
                    current_full_tag: self.transport.authenticated_rtp_epoch() == Some(path_epoch)
                        && protected_bytes.checked_sub(bytes.len()) == Some(16),
                };
                self.ingress
                    .accept_rtp_observed(arrival, bytes, ecn, Some(protection), observer);
                self.ingress.poll_event().map(Output::Event)
            }
            TransportEvent::Rtcp {
                arrival,
                path_epoch,
                bytes,
            } => {
                let (receipts, retired) =
                    self.ingress
                        .accept_rtcp(arrival, bytes, path_epoch, self.feedback, |packet| {
                            self.egress.filter_rtcp(packet);
                        });
                self.transport.retire_inbound_ssrcs(retired);
                for receipt in receipts {
                    self.egress.observe_receipt(arrival, receipt);
                }
                None
            }
            TransportEvent::Data(bytes) => {
                if let Some(sctp) = self.sctp.as_mut() {
                    sctp.handle_input(at, &bytes);
                }
                None
            }
            TransportEvent::Closed => {
                self.lifecycle = Lifecycle::Closed(CloseReason::Graceful);
                Some(Output::Closed(CloseReason::Graceful))
            }
        }
    }

    fn prepare_sctp(&mut self, at: Instant) -> Option<Output> {
        if !self.transport.can_send_user_data() {
            return None;
        }
        let packet = self.sctp.as_mut()?.poll_packet()?;
        if self.transport.send_sctp(&packet, at).is_err() {
            self.lifecycle = Lifecycle::Closed(CloseReason::TransportFailure);
            return Some(Output::Closed(CloseReason::TransportFailure));
        }
        let Some(prepared) = self.transport.poll_prepared() else {
            self.lifecycle = Lifecycle::Closed(CloseReason::TransportFailure);
            return Some(Output::Closed(CloseReason::TransportFailure));
        };
        match self.commit.commit_transport(at, prepared, None) {
            Ok(transmit) => Some(Output::Transmit(transmit)),
            Err(_) => {
                self.lifecycle = Lifecycle::Closed(CloseReason::TransportFailure);
                Some(Output::Closed(CloseReason::TransportFailure))
            }
        }
    }

    #[cfg(all(test, feature = "interop"))]
    pub(crate) fn test_pacing_profile(&self) -> (u64, u64) {
        self.egress.test_pacing_profile()
    }

    pub fn stats(&self) -> StatsSnapshot {
        let (egress, senders) = self.egress.stats();
        let history = self.commit.history.counters();
        let (state, close_reason) = match self.lifecycle {
            Lifecycle::Open => (ConnectionState::Open, None),
            Lifecycle::Closing { .. } => (ConnectionState::Closing, None),
            Lifecycle::ClosedPending(reason) | Lifecycle::Closed(reason) => {
                (ConnectionState::Closed, Some(reason))
            }
        };
        let committed = self.commit.counters;
        StatsSnapshot {
            connection: ConnectionStats {
                state,
                feedback: self.feedback,
                close_reason,
                clock_regressions: self.time.regressions(),
                rtp_bytes_in_flight: self.commit.history.controller_inputs().bytes_in_flight,
                bandwidth_estimate: MediaPayloadBitrate::from_bps(egress.bandwidth_estimate),
                pacing_bitrate: egress.pacing_bitrate,
                queued_media_bytes: egress.queued_transport_bytes,
                buffered_data_bytes: self
                    .sctp
                    .as_ref()
                    .map_or(0, Association::buffered_payload_bytes),
                transmitted_rtp_bytes: committed.rtp_bytes,
                transmitted_rtcp_bytes: committed.rtcp_bytes,
                transmitted_sctp_bytes: committed.sctp_bytes,
                incomplete_sctp_messages: self.sctp.as_ref().map_or(0, |s| s.incomplete_messages),
                unconfirmed_sctp_messages: self.sctp.as_ref().map_or(0, |s| s.unconfirmed_messages),
                transmitted_protocol_bytes: committed.protocol_bytes,
                transmitted_padding_bytes: committed.padding_bytes,
                dropped_network_inputs: self
                    .transport
                    .dropped_inputs()
                    .saturating_add(self.ingress.dropped()),
                unknown_feedback: history.unknown_feedback,
                duplicate_feedback: history.duplicate_feedback,
                stale_feedback: history.stale_feedback,
                wrong_path_feedback: history.wrong_path_feedback,
            },
            senders,
            encodings: self.ingress.stats(),
        }
    }

    pub fn abort(&mut self) {
        if matches!(
            self.lifecycle,
            Lifecycle::ClosedPending(_) | Lifecycle::Closed(_)
        ) {
            return;
        }
        self.handoff = None;
        self.transport.abort();
        self.ingress.abort();
        self.egress.abort();
        if let Some(sctp) = self.sctp.as_mut() {
            sctp.abort();
        }
        self.lifecycle = Lifecycle::ClosedPending(CloseReason::Aborted);
    }

    pub fn accept(
        config: ConnectionConfig,
        offer: SdpOffer,
        at: Instant,
        entropy: ConnectionEntropy,
    ) -> Result<AcceptedConnection, AcceptError> {
        Self::accept_with(config, || crate::ValidatedOffer::parse(offer), at, entropy)
    }

    pub fn accept_validated(
        config: ConnectionConfig,
        offer: impl std::borrow::Borrow<crate::ValidatedOffer>,
        at: Instant,
        entropy: ConnectionEntropy,
    ) -> Result<AcceptedConnection, AcceptError> {
        Self::accept_with(config, || Ok(offer), at, entropy)
    }

    fn accept_with<O: std::borrow::Borrow<crate::ValidatedOffer>>(
        config: ConnectionConfig,
        offer: impl FnOnce() -> Result<O, AcceptError>,
        at: Instant,
        entropy: ConnectionEntropy,
    ) -> Result<AcceptedConnection, AcceptError> {
        let config = config.validate()?;
        if config.local_candidates.is_empty() {
            return Err(AcceptError::InvalidConfiguration);
        }
        let mut entropy = EntropyConsumer::new(entropy);
        let negotiated = negotiation::negotiate(&config, offer()?.borrow(), at, &mut entropy)?;
        let transport = crate::transport::from_session(&negotiated.facts, config.limits, at)
            .map_err(|_| AcceptError::CryptographicFailure)?;
        let mut connection = Self::start(
            transport,
            config.limits,
            config.rtp_capabilities,
            InitialSession {
                ingress: negotiated.facts.ingress_media(),
                egress: negotiated.facts.egress_senders(),
                bundle_reduced_size: negotiated.facts.bundle_reduced_size(),
                feedback: negotiated.facts.feedback(),
                inbound_feedback: negotiated.facts.inbound_feedback(),
                sctp: negotiated.facts.sctp(),
                protocol_randomness: *negotiated.facts.protocol_randomness(),
            },
            at,
            &mut entropy,
        )?;
        if let Some((mid, ssrc)) = negotiated.audio_template {
            connection
                .rtp_configuration
                .reserve_audio_template(mid, ssrc)
                .map_err(|_| AcceptError::SessionLimitExceeded)?;
        }
        Ok(AcceptedConnection {
            connection,
            answer: negotiated.answer,
            session: negotiated.session,
            rtp_templates: negotiated.rtp_templates,
        })
    }

    pub(crate) fn start_rtp(
        transport: Transport,
        limits: crate::ConnectionLimits,
        capabilities: crate::RtpCapabilities,
        at: Instant,
        entropy: &mut EntropyConsumer,
    ) -> Result<Self, AcceptError> {
        let protocol_randomness = entropy.take(b"protocol randomness");
        Self::start(
            transport,
            limits,
            Some(capabilities),
            InitialSession {
                protocol_randomness,
                ..InitialSession::default()
            },
            at,
            entropy,
        )
    }

    fn start(
        transport: Transport,
        limits: crate::ConnectionLimits,
        capabilities: Option<crate::RtpCapabilities>,
        InitialSession {
            ingress: ingress_media,
            egress: egress_senders,
            bundle_reduced_size,
            feedback,
            inbound_feedback,
            sctp,
            protocol_randomness,
        }: InitialSession,
        at: Instant,
        entropy: &mut EntropyConsumer,
    ) -> Result<Self, AcceptError> {
        let has_negotiated_rtp = !ingress_media.is_empty() || !egress_senders.is_empty();
        let ingress = IngressOwner::new(
            ingress_media,
            limits.max_queued_media_bytes,
            limits.max_receive_runtime_bytes,
            u32::from_be_bytes(entropy.take(b"receive-rtcp-ssrc")).max(1),
            negotiation::local_cname(&protocol_randomness),
            crate::receive_feedback::ReceiveFeedback::new(inbound_feedback, at),
        )?;
        let egress = MediaEgress::new(
            egress_senders,
            bundle_reduced_size,
            &protocol_randomness,
            limits.max_queued_media_bytes,
            limits.max_retransmission_bytes,
            limits.max_send_runtime_bytes,
            at,
        )?;
        let sctp = sctp
            .map(|facts| {
                let installation_context = Sha256::new()
                    .chain_update(b"pulsebeam.rtc.channel-installation.v1")
                    .chain_update(protocol_randomness)
                    .finalize()
                    .into();
                Association::new(facts, limits, at, installation_context)
            })
            .transpose()?;
        let mut connection = Self {
            feedback,
            inbound_feedback,
            protocol_randomness,
            has_negotiated_rtp,
            rtp_configuration: crate::rtp_config::RtpConfigurationState::default(),
            time: MonotonicObserver::starting_at(at),
            transport,
            ingress,
            egress,
            controller_feedback: Vec::new(),
            sctp,
            service: ServiceArbiter::default(),
            next_handoff_id: 0,
            handoff: None,
            commit: CommitCoordinator::new(feedback, limits.max_sent_history_bytes, at)
                .map_err(|_| AcceptError::SessionLimitExceeded)?,
            lifecycle: Lifecycle::Open,
            _not_sync: PhantomData,
        };
        if let Some(capabilities) = capabilities {
            connection
                .install_rtp_capabilities(capabilities)
                .map_err(|error| match error {
                    crate::RtpConfigurationError::Capacity => AcceptError::SessionLimitExceeded,
                    crate::RtpConfigurationError::Unsupported => AcceptError::CapabilityConflict,
                    _ => AcceptError::InvalidConfiguration,
                })?;
        }
        Ok(connection)
    }
}

#[derive(Default)]
struct InitialSession {
    ingress: Box<[negotiation::IngressMediaFacts]>,
    egress: Box<[negotiation::EgressSenderFacts]>,
    bundle_reduced_size: bool,
    feedback: Option<PacketFeedbackKind>,
    inbound_feedback: Option<PacketFeedbackKind>,
    sctp: Option<negotiation::SctpSessionFacts>,
    protocol_randomness: [u8; 32],
}

fn close_reason(error: TransportError) -> CloseReason {
    match error {
        TransportError::Timeout => CloseReason::Timeout,
        _ => CloseReason::TransportFailure,
    }
}

pub(crate) struct EntropyConsumer {
    seed: [u8; 32],
    counter: u32,
}

impl EntropyConsumer {
    pub(crate) fn new(entropy: ConnectionEntropy) -> Self {
        Self {
            seed: entropy.into_bytes(),
            counter: 0,
        }
    }

    pub(crate) fn take<const N: usize>(&mut self, domain: &[u8]) -> [u8; N] {
        let mut output = [0; N];
        for chunk in output.chunks_mut(32) {
            let mut hash = Sha256::new();
            hash.update(b"pulsebeam-rtc-v3\0");
            hash.update(domain);
            hash.update(self.counter.to_be_bytes());
            hash.update(self.seed);
            let digest = hash.finalize();
            for (target, source) in chunk.iter_mut().zip(digest) {
                *target = source;
            }
            self.counter = self.counter.wrapping_add(1);
        }
        output
    }
}

impl Drop for EntropyConsumer {
    fn drop(&mut self) {
        self.seed.fill(0);
    }
}

#[cfg(all(test, feature = "interop"))]
#[path = "connection_feedback_trace.rs"]
mod feedback_trace;

#[cfg(test)]
#[path = "../qa/send_handoff.rs"]
mod send_handoff;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "interop")]
    use crate::test_support::{
        NetworkPolicy, PeerFixture, assert_native_rtp_pacing, rtp_write, sample,
    };
    #[cfg(feature = "interop")]
    use std::time::Duration;

    #[cfg(feature = "interop")]
    #[test]
    fn native_answer_fid_startup_and_repair_fit_and_are_fenced_on_path_change() {
        let mut fixture = PeerFixture::connected_video_with_rfc8888();
        let mid = fixture.sender_mid.clone();
        let fid = fixture.installed_answer_fid(&mid);
        let budget = AnswerFidBudget {
            pair: fid,
            source_primary_plaintext_bytes: Some(1_198),
        };
        let packets = fixture.send_fragmented_video_source(None);
        assert!(fixture.take_video_wire_packets().is_empty());
        let scope = crate::MediaScope::new(std::num::NonZeroU128::MIN);
        fixture.lose_next_handoff(1_001);
        fixture.record_transmits();
        let policy = crate::BoundedRtp {
            max_wire_bytes: 1_216,
            max_primary_wire_bytes: None,
            clock: None,
            scope: Some(scope),
            replace_queued: false,
        };
        let mut startup = rtp_write(packets[1].clone(), 1_001);
        startup.extensions.clear();
        let mut payload = startup.payload.to_vec();
        assert!(payload.len() <= 1_186);
        payload.resize(1_186, 0x55);
        startup.payload = payload.into();
        let (primary, repair) = fixture
            .connection
            .egress
            .plaintext_rtp_sizes(&mid, None, &startup, true)
            .unwrap();
        assert!(
            fixture
                .connection
                .transport
                .rtp_wire_bytes(primary)
                .unwrap()
                > 1_216
        );
        assert!(
            fixture
                .connection
                .transport
                .rtp_wire_bytes(repair.unwrap())
                .unwrap()
                > 1_216
        );
        let rejected = fixture
            .connection
            .write_rtp_bounded(fixture.at(), &mid, None, startup, policy)
            .expect_err(
                "production startup MID must not turn a full fragment into an oversize write",
            );
        assert_eq!(rejected.reason, crate::WriteError::RtpTooLarge);
        let wrong = fixture
            .connection
            .write_rtp_bounded_with_fid(
                fixture.at(),
                &mid,
                None,
                rejected.packet,
                policy,
                Some(AnswerFidBudget {
                    pair: [fid[1], fid[0]],
                    ..budget
                }),
            )
            .expect_err("the exact installed FID is required for the alternate layout");
        assert_eq!(wrong.reason, crate::WriteError::InvalidState);
        assert_eq!(fixture.connection.stats().connection.queued_media_bytes, 0);

        for (offset, packet) in packets.into_iter().enumerate() {
            let mut write = rtp_write(packet, 1_000 + u64::try_from(offset).unwrap());
            write.extensions.clear();
            if offset == 1 {
                // The synthetic encoded frame exercises the repair size boundary.
                let mut payload = write.payload.to_vec();
                assert!(payload.len() <= 1_186);
                payload.resize(1_187, 0x55);
                write.payload = payload.into();
                assert_eq!(
                    fixture
                        .connection
                        .egress
                        .plaintext_rtp_sizes(&mid, None, &write, false),
                    Ok((1_199, Some(1_201)))
                );
                assert_eq!(
                    fixture.connection.transport.rtp_wire_bytes(1_201),
                    Ok(1_217)
                );
                let oversized = fixture
                    .connection
                    .write_rtp_bounded_with_fid(
                        fixture.at(),
                        &mid,
                        None,
                        write,
                        policy,
                        Some(AnswerFidBudget {
                            source_primary_plaintext_bytes: Some(1_199),
                            ..budget
                        }),
                    )
                    .expect_err("1,217-byte RTX must reject the write even when the primary fits");
                assert_eq!(oversized.reason, crate::WriteError::RtpTooLarge);
                write = oversized.packet;
                write.payload.truncate(1_186);
            }
            fixture
                .connection
                .write_rtp_bounded_matched_primary(
                    fixture.at(),
                    &mid,
                    None,
                    write,
                    crate::BoundedRtp {
                        max_primary_wire_bytes: Some(1_214),
                        ..policy
                    },
                    fid,
                )
                .expect("bounded primary and negotiated repair with a separate ceiling");
        }
        let frame = fixture.receive_video_frame();
        assert!(frame.data.len() >= 3_500);
        assert!(fixture.handoff_losses_consumed());
        let headers = fixture.take_video_wire_packets();
        assert!(!headers.is_empty());
        assert!(headers.iter().all(|header| {
            header.ext_vals.dependency_descriptor.is_none()
                && header.ext_vals.transport_cc.is_none()
                && header.wire_bytes <= 1_216
        }));
        let repair = fixture
            .take_transmit_observations()
            .into_iter()
            .find_map(|(_, kind)| match kind {
                crate::TransmitKind::Repair { ssrc } => Some(ssrc),
                _ => None,
            })
            .expect("RTC transmitted a repair");
        assert!(headers.iter().any(|header| header.ssrc == repair
            && header.wire_bytes == 1_216
            && header.ext_vals.mid.is_none()));
        let primary = headers
            .iter()
            .find(|header| header.ssrc != repair)
            .expect("native received primary RTP")
            .ssrc;
        assert_eq!([primary, repair], fid);
        assert!(
            headers
                .iter()
                .any(|header| header.ssrc == primary && header.ext_vals.mid.is_some())
        );

        fixture.drive_for(Duration::from_millis(20));
        assert!(
            fixture.connection.test_feedback_received_packets() > 0,
            "libwebrtc returned CCFB for the negotiated FID"
        );
        let mut next = wrong.packet;
        next.sequence = 2_000;
        fixture
            .connection
            .write_rtp_bounded_with_fid(
                fixture.at(),
                &mid,
                None,
                next.clone(),
                policy,
                Some(budget),
            )
            .expect("queue an original on the old path");
        let mut standard = next.clone();
        standard.sequence = 2_001;
        standard.payload = vec![0x55; 64].into();
        fixture
            .connection
            .write_rtp_bounded(fixture.at(), &mid, None, standard, policy)
            .expect("queue a scoped standard-layout original on the old path");
        assert!(fixture.connection.stats().connection.queued_media_bytes > 0);
        let at = fixture.at();
        fixture.connection.egress.request_repair(at, primary, 1_001);
        assert_eq!(
            fixture
                .connection
                .egress
                .test_retained_repair_pending(primary, 1_001),
            Some(true)
        );
        let sealed_repair = (0..200)
            .find_map(|_| {
                let output = fixture.connection.poll(fixture.at());
                if let Output::Handoff { id, transmit, .. } = output {
                    assert_eq!(transmit.kind, crate::TransmitKind::Repair { ssrc: repair });
                    assert_eq!(transmit.payload.len(), 1_216);
                    return Some(id);
                }
                fixture.advance_clock_without_poll(Duration::from_millis(1));
                None
            })
            .expect("repair sealed on the old path, but not yet submitted");
        assert!(fixture.connection.handoff_pending(sealed_repair));
        let old = fixture.connection.transport.direct_udp_rtp_epoch().unwrap();
        fixture
            .connection
            .transport
            .reselect_path_for_test()
            .unwrap();
        assert_ne!(
            fixture.connection.transport.direct_udp_rtp_epoch(),
            Some(old)
        );

        assert!(!fixture.connection.handoff_pending(sealed_repair));
        let committed = fixture.connection.commit.counters.rtp_bytes;
        assert!(fixture.connection.resolve_handoff(sealed_repair, true));
        assert_eq!(fixture.connection.commit.counters.rtp_bytes, committed);
        assert!(!fixture.connection.resolve_handoff(sealed_repair, false));
        let at = fixture.at();
        fixture.connection.egress.request_repair(at, primary, 1_001);
        assert_eq!(
            fixture
                .connection
                .egress
                .test_retained_repair_pending(primary, 1_001),
            Some(true),
            "a repeated request must still encounter the retired layout fence"
        );
        fixture.record_transmits();
        fixture.drive_for(Duration::from_millis(250));
        assert_eq!(fixture.connection.stats().connection.queued_media_bytes, 0);
        assert_eq!(
            fixture
                .connection
                .egress
                .test_retained_repair_pending(primary, 1_001),
            None
        );
        assert!(
            !fixture
                .take_transmit_observations()
                .iter()
                .any(|(_, kind)| {
                    matches!(
                        kind,
                        crate::TransmitKind::Original { .. } | crate::TransmitKind::Repair { .. }
                    )
                })
        );

        fixture
            .connection
            .write_rtp_bounded_with_fid(fixture.at(), &mid, None, next, policy, Some(budget))
            .expect("fresh admission on the replacement path");
        let fresh = fixture.receive_video_wire_packet();
        assert_eq!((fresh.ssrc, fresh.sequence_number), (primary, 2_000));
        assert!(fresh.ext_vals.mid.is_none() && fresh.wire_bytes <= 1_216);
    }

    #[cfg(feature = "interop")]
    #[test]
    fn scoped_batch_tail_refusal_preserves_the_incumbent() {
        let mut fixture = PeerFixture::connected_with_media_limit(150);
        let mid = fixture.sender_mid.clone();
        let incumbent = crate::BoundedRtp {
            max_wire_bytes: 1_216,
            max_primary_wire_bytes: None,
            clock: None,
            scope: Some(crate::MediaScope::new(std::num::NonZeroU128::MIN)),
            replace_queued: false,
        };
        let successor = crate::BoundedRtp {
            scope: Some(crate::MediaScope::new(std::num::NonZeroU128::MAX)),
            ..incumbent
        };
        let replacement = |tail| {
            vec![
                (
                    sample(200, 50, 48_000),
                    crate::BoundedRtp {
                        replace_queued: true,
                        ..successor
                    },
                ),
                (sample(201, tail, 48_000), successor),
            ]
        };
        fixture
            .connection
            .write_rtp_bounded(fixture.at(), &mid, None, sample(100, 40, 48_000), incumbent)
            .unwrap();
        let incumbent_bytes = fixture.connection.stats().connection.queued_media_bytes;
        for (tail, error) in [
            (1_216, WriteError::RtpTooLarge),
            (61, WriteError::WouldBlock),
        ] {
            assert_eq!(
                fixture.connection.write_fabric_rtp_batch(
                    fixture.at(),
                    &mid,
                    None,
                    replacement(tail),
                    None
                ),
                Err(error)
            );
            assert_eq!(
                fixture.connection.stats().connection.queued_media_bytes,
                incumbent_bytes
            );
        }
        fixture.drive_for(Duration::from_millis(250));
        assert_eq!(
            fixture
                .connection
                .rtp_egress_progress(&mid, None)
                .unwrap()
                .primary,
            Some(100)
        );
        assert_eq!(fixture.connection.stats().senders[0].transmitted_packets, 1);

        fixture
            .connection
            .write_rtp_bounded(fixture.at(), &mid, None, sample(101, 40, 48_000), incumbent)
            .unwrap();
        fixture
            .connection
            .write_fabric_rtp_batch(fixture.at(), &mid, None, replacement(60), None)
            .unwrap();
        assert_eq!(
            fixture.connection.stats().connection.queued_media_bytes,
            110 + 2 * (incumbent_bytes - 40)
        );
        fixture.drive_for(Duration::from_millis(250));
        assert_eq!(
            fixture
                .connection
                .rtp_egress_progress(&mid, None)
                .unwrap()
                .primary,
            Some(201)
        );
        assert_eq!(fixture.connection.stats().senders[0].transmitted_packets, 3);
    }

    #[cfg(feature = "interop")]
    #[test]
    fn answer_fid_primary_does_not_expand_stock_source_datagrams() {
        const CAP: usize = 1_216;
        const GCM_TAG: usize = 16;
        const FIRST: u64 = 1_000;
        let mut fixture = PeerFixture::connected_video_with_rfc8888();
        let mid = fixture.sender_mid.clone();
        assert!(matches!(
            fixture.native_media_srtp_profile(&mid),
            Some(0x0007 | 0x0008)
        ));
        let pair = fixture.installed_answer_fid(&mid);
        let source = fixture.send_stock_h264_keyframe_with_sizes();
        let policy = crate::BoundedRtp {
            max_wire_bytes: CAP,
            max_primary_wire_bytes: None,
            clock: None,
            scope: Some(crate::MediaScope::new(std::num::NonZeroU128::MIN)),
            replace_queued: false,
        };

        for (i, (packet, source_udp_bytes)) in source.iter().enumerate() {
            let mut write = rtp_write(packet.clone(), FIRST + u64::try_from(i).unwrap());
            write.extensions.clear();
            let observed = source_udp_bytes.checked_sub(GCM_TAG).unwrap();
            let mut budget = AnswerFidBudget {
                pair,
                source_primary_plaintext_bytes: Some(observed),
            };
            if i == 0 {
                // Model the guaranteed bound when none of the incoming header
                // extensions can be counted toward the output.
                let (bare, repair) = fixture
                    .connection
                    .egress
                    .plaintext_rtp_sizes(&mid, None, &write, false)
                    .unwrap();
                let (with_mid, with_mid_repair) = fixture
                    .connection
                    .egress
                    .plaintext_rtp_sizes(&mid, None, &write, true)
                    .unwrap();
                assert!(bare <= observed && with_mid > bare);
                assert!(with_mid + GCM_TAG <= CAP && with_mid_repair.unwrap() + GCM_TAG <= CAP);
                assert_eq!(repair, Some(bare + 2));
                budget.source_primary_plaintext_bytes = Some(bare - 1);
                let rejected = fixture
                    .connection
                    .write_rtp_bounded_with_fid(
                        fixture.at(),
                        &mid,
                        None,
                        write,
                        policy,
                        Some(budget),
                    )
                    .expect_err("even below the path ceiling, primary growth is forbidden");
                assert_eq!(rejected.reason, WriteError::RtpTooLarge);
                assert_eq!(fixture.connection.stats().connection.queued_media_bytes, 0);
                write = rejected.packet;
                budget.source_primary_plaintext_bytes = Some(bare);
            }
            fixture
                .connection
                .write_rtp_bounded_with_fid(fixture.at(), &mid, None, write, policy, Some(budget))
                .expect("bounded whole-source remap");
        }
        for (i, (_, source_udp_bytes)) in source.iter().enumerate() {
            let received = fixture.receive_video_wire_packet();
            assert_eq!(
                received.sequence_number,
                u16::try_from(FIRST).unwrap() + u16::try_from(i).unwrap()
            );
            assert_eq!(received.ssrc, pair[0]);
            assert!(received.wire_bytes <= *source_udp_bytes && received.wire_bytes <= CAP);
            if i == 0 {
                assert!(received.ext_vals.mid.is_none());
                assert_eq!(
                    received.wire_bytes,
                    12 + source[0].0.payload.len() + GCM_TAG
                );
            }
        }
        assert!(fixture.receive_video_frame().key_frame);
    }

    #[test]
    fn reduced_twcc_uses_the_bundle_tag_even_without_a_sender_on_that_mid() {
        let now = Instant::now();
        let offer = include_str!("../tests/fixtures/firefox-representative.sdp");
        for reduced_tag in [false, true] {
            // Only MID 1 sends to the browser. It has no local rtcp-rsize line.
            let sdp = if reduced_tag {
                offer.replace("a=mid:0", "a=mid:0\na=rtcp-rsize")
            } else {
                offer.to_owned()
            };
            let mut connection = RtcConnection::accept(
                ConnectionConfig {
                    local_candidates: vec![crate::LocalCandidate::Udp(
                        "192.0.2.2:41000".parse().unwrap(),
                    )],
                    ..ConnectionConfig::default()
                },
                SdpOffer::new(sdp),
                now,
                ConnectionEntropy::new([43; 32]),
            )
            .unwrap()
            .connection;
            let (ssrc, _) = connection.egress.rtp_sender("1").unwrap();
            let mut bytes = vec![
                0x8f, 205, 0, 5, 0, 0, 0, 9, 0, 0, 0, 0, 0, 1, 0, 2, 0, 0, 0, 1, 0x20, 2, 1, 1,
            ];
            // The reduced NACK targets MID 1, unlike the transport receipts.
            bytes.extend_from_slice(&[0x81, 205, 0, 3, 0, 0, 0, 9]);
            bytes.extend_from_slice(&ssrc.to_be_bytes());
            bytes.extend_from_slice(&[0, 1, 0, 0]);
            connection.handle_transport_event(
                now,
                TransportEvent::Rtcp {
                    arrival: now,
                    path_epoch: crate::transport::PathEpoch::from_value(1),
                    bytes,
                },
                None,
            );
            assert_eq!(connection.ingress.poll_feedback().is_some(), reduced_tag);
            assert!(!connection.ingress.has_pending_output());
        }
    }

    #[test]
    fn retired_sender_cleanup_progresses_without_transport_send_readiness() {
        let now = Instant::now();
        let mut connection = RtcConnection::accept(
            ConnectionConfig {
                local_candidates: vec![crate::LocalCandidate::Udp(
                    "192.0.2.2:41000".parse().unwrap(),
                )],
                ..ConnectionConfig::default()
            },
            SdpOffer::new(
                include_str!("../tests/fixtures/chrome-representative.sdp")
                    .replace("a=sendonly", "a=sendrecv"),
            ),
            now,
            ConnectionEntropy::new([43; 32]),
        )
        .unwrap()
        .connection;
        let mid = connection.stats().senders.first().unwrap().mid.clone();
        // Model buffered media left behind by unavailable transport, below the
        // public write API's connected-state gate.
        for sequence in 0..769 {
            connection
                .egress
                .admit(
                    now,
                    &mid,
                    RtpWrite {
                        sequence,
                        timestamp: 0,
                        marker: false,
                        payload: vec![7].into(),
                        extensions: vec![],
                    },
                )
                .unwrap();
        }
        assert!(!connection.transport.can_send_user_data());
        let charged = connection.stats().connection.queued_media_bytes;
        let update = connection
            .egress
            .stage_configuration(&[], &[43; 32], &[], true)
            .unwrap();
        connection
            .egress
            .commit_configuration(update, connection.time.last());
        assert!(connection.stats().senders.is_empty());
        assert_eq!(connection.stats().connection.queued_media_bytes, charged);
        let mut observed_successor = false;
        for turn in 0..20 {
            let output = connection.poll(now);
            let remaining = connection.stats().connection.queued_media_bytes;
            if turn == 0 {
                assert!(remaining > 0 && remaining < charged);
            }
            if remaining == 0 {
                break;
            }
            if let Output::Idle { next_wakeup } = output {
                assert!(
                    next_wakeup.is_some_and(|at| at <= now),
                    "cleanup is ready without transport"
                );
                observed_successor = true;
            }
        }
        assert!(
            observed_successor,
            "pending cleanup never advertised an idle successor"
        );
        assert_eq!(connection.stats().connection.queued_media_bytes, 0);
    }

    #[cfg(feature = "interop")]
    #[test]
    fn aggregate_demand_obtains_native_rtx_feedback_without_primary_media() {
        let mut fixture = PeerFixture::connected_video().without_egress_observation();
        fixture.observe_pacing_profile(RtcConnection::test_pacing_profile);
        fixture.configure_rtc_wakeup_quantum(Duration::from_millis(1));
        fixture.configure_network(
            0x6602,
            NetworkPolicy {
                delay: Duration::from_millis(50),
                ..NetworkPolicy::default()
            },
        );
        fixture.configure_bottleneck(4_000_000);
        fixture.observe_native_target(|connection| {
            let envelope = connection.egress.test_envelope().expect("native envelope");
            assert!(
                connection.stats().connection.rtp_bytes_in_flight
                    <= envelope.max_rtp_bytes_in_flight
            );
            if let Some(rate) = connection.egress.test_startup_probe_rate() {
                assert!(
                    rate <= envelope.pacing_transport_rate,
                    "startup uses the native transport-byte pacing ceiling"
                );
            }
            envelope.native_queue_delay_target
        });
        fixture.configure_time_quantum(Duration::from_millis(5));
        fixture.drive_for(Duration::from_millis(200));
        assert_eq!(
            fixture
                .connection
                .stats()
                .connection
                .transmitted_padding_bytes,
            0
        );
        fixture.set_desired_bitrate(Some(MediaPayloadBitrate::from_bps(0)));
        fixture.drive_for(Duration::from_millis(200));
        assert_eq!(
            fixture
                .connection
                .stats()
                .connection
                .transmitted_padding_bytes,
            0
        );
        fixture.set_desired_bitrate(Some(MediaPayloadBitrate::from_bps(2_000_000)));
        let received_before = fixture.connection.commit.history.counters().received;
        let mut saw_fresh_delivery = false;
        let mut trace = Vec::new();
        for tick in 1..=160 {
            fixture.drive_for(Duration::from_millis(50));
            let envelope = fixture
                .connection
                .egress
                .test_envelope()
                .expect("controller envelope");
            saw_fresh_delivery |=
                !envelope.feedback_stale && envelope.delivered_rtp_transport_rate > 0;
            if tick % 20 == 0 {
                trace.push((tick / 20, envelope));
            }
        }
        let stats = fixture.connection.stats().connection;
        assert_eq!(
            stats.feedback,
            Some(crate::PacketFeedbackKind::TransportWide)
        );
        assert_eq!(stats.transmitted_rtp_bytes, 0);
        assert!(stats.transmitted_padding_bytes > 0);
        let initial_started = fixture
            .connection
            .egress
            .test_initial_probe_started_at()
            .expect("ordinary startup probe");
        assert_native_rtp_pacing(fixture.emitted_rtp(), fixture.pacing_trace());
        assert!(
            saw_fresh_delivery
                && fixture.connection.commit.history.counters().received > received_before,
            "aggregate-demand feedback: stats={stats:?} trace={trace:?}",
        );
        fixture.drive_for(Duration::from_secs(22));
        let bootstrap = fixture.connection.stats().connection;
        assert_eq!(bootstrap.transmitted_rtp_bytes, 0);
        assert!(
            bootstrap.bandwidth_estimate.as_bps() >= 1_100_000,
            "aggregate-demand demand must bootstrap native capacity within 30s: stats={bootstrap:?}",
        );
        assert_native_rtp_pacing(fixture.emitted_rtp(), fixture.pacing_trace());
        assert_eq!(
            fixture.connection.egress.test_initial_probe_started_at(),
            Some(initial_started)
        );
        fixture.set_desired_bitrate(None);
        let padding = fixture
            .connection
            .stats()
            .connection
            .transmitted_padding_bytes;
        fixture.drive_for(Duration::from_secs(1));
        assert_eq!(
            fixture
                .connection
                .stats()
                .connection
                .transmitted_padding_bytes,
            padding
        );

        fixture.record_transmits();
        let mid = fixture.sender_mid.clone();
        let at = fixture.at();
        fixture
            .connection
            .write_rtp(at, &mid, sample(42, 200, 90_000))
            .expect("primary for repair");
        fixture.drive_for(Duration::from_millis(100));
        let ssrc = fixture
            .connection
            .stats()
            .senders
            .iter()
            .find(|sender| sender.mid.as_ref() == mid.as_str())
            .expect("video sender")
            .ssrc;
        let at = fixture.at();
        fixture.connection.egress.request_repair(at, ssrc, 42);
        fixture.drive_for(Duration::from_millis(100));
        assert_eq!(
            fixture
                .take_transmit_observations()
                .iter()
                .filter(|(_, kind)| matches!(kind, crate::TransmitKind::Repair { .. }))
                .count(),
            1,
            "one requested repair must commit through the shared RTP budget"
        );
    }

    #[cfg(feature = "interop")]
    #[test]
    fn production_no_rtx_feedback_outage_path_replacement_and_pause_recover() {
        let mut fixture = PeerFixture::connected().without_egress_observation();
        fixture.observe_pacing_profile(RtcConnection::test_pacing_profile);
        fixture.configure_network(
            0x6601,
            NetworkPolicy {
                delay: Duration::from_millis(25),
                ..NetworkPolicy::default()
            },
        );
        fixture.configure_bottleneck(2_000_000);
        fixture.configure_time_quantum(Duration::from_millis(5));
        assert!(!fixture.connection.egress.test_has_repair_senders());
        fixture.set_desired_bitrate(Some(MediaPayloadBitrate::from_bps(2_000_000)));
        let mid = fixture.sender_mid.clone();
        let mut frame = 0;
        for (feedback_enabled, replace_path) in
            [(true, false), (false, false), (true, false), (true, true)]
        {
            fixture.set_feedback_enabled(feedback_enabled);
            if replace_path {
                assert_native_rtp_pacing(fixture.emitted_rtp(), fixture.pacing_trace());
                for _ in 0..2 {
                    fixture
                        .connection
                        .transport
                        .reselect_path_for_test()
                        .expect("replace selected path");
                }
            }
            let start = fixture.at();
            let before = fixture.connection.stats().connection.transmitted_rtp_bytes;
            for tick in 1..=600 {
                let at = start + Duration::from_millis(tick * 5);
                fixture.drive_for(at.saturating_duration_since(fixture.at()));
                frame += 1;
                let media = sample(frame, 1_000, 48_000);
                match fixture.connection.write_rtp(fixture.at(), &mid, media) {
                    Ok(())
                    | Err(crate::RejectedRtp {
                        reason: WriteError::WouldBlock,
                        ..
                    }) => {}
                    Err(error) => panic!("unexpected media error: {error:?}"),
                }
            }
            let envelope = fixture
                .connection
                .egress
                .test_envelope()
                .expect("controller output");
            assert_eq!(
                envelope.feedback_stale,
                !feedback_enabled,
                "feedback={feedback_enabled} replace_path={replace_path} stats={:?} envelope={envelope:?}",
                fixture.connection.stats().connection
            );
            assert!(fixture.connection.stats().connection.transmitted_rtp_bytes > before);
        }
        fixture
            .connection
            .discard_pending_rtp(&mid)
            .expect("caller pauses production");
        fixture.drive_for(Duration::from_secs(1));
        let paused = fixture.connection.stats().connection.transmitted_rtp_bytes;
        let settled = fixture
            .connection
            .egress
            .test_envelope()
            .expect("settled native output");
        fixture.drive_for(Duration::from_secs(2));
        assert_eq!(
            fixture.connection.stats().connection.transmitted_rtp_bytes,
            paused
        );
        let quiet = fixture
            .connection
            .egress
            .test_envelope()
            .expect("quiet native output");
        assert!(quiet.feedback_stale);
        // No packets means no new native ALR or window evidence. Polling must
        // neither manufacture classification nor decay nominal capacity.
        assert_eq!(quiet.application_limited, settled.application_limited);
        assert_eq!(quiet.reference_window, settled.reference_window);
        assert_eq!(
            quiet.target_media_payload_rate,
            settled.target_media_payload_rate
        );
        let start = fixture.at();
        for tick in 1..=600 {
            let at = start + Duration::from_millis(tick * 5);
            fixture.drive_for(at.saturating_duration_since(fixture.at()));
            frame += 1;
            let media = sample(frame, 1_000, 48_000);
            match fixture.connection.write_rtp(fixture.at(), &mid, media) {
                Ok(())
                | Err(crate::RejectedRtp {
                    reason: WriteError::WouldBlock,
                    ..
                }) => {}
                Err(error) => panic!("unexpected media error: {error:?}"),
            }
        }
        assert!(fixture.connection.stats().connection.transmitted_rtp_bytes > paused);
        assert!(
            !fixture
                .connection
                .egress
                .test_envelope()
                .expect("controller output")
                .feedback_stale
        );
        assert_native_rtp_pacing(fixture.emitted_rtp(), fixture.pacing_trace());
        fixture
            .connection
            .discard_pending_rtp(&mid)
            .expect("caller stops production");
        fixture.drive_for(Duration::from_secs(1));
        let stopped = fixture.connection.stats().connection.transmitted_rtp_bytes;
        fixture.drive_for(Duration::from_secs(6));
        assert_eq!(
            fixture.connection.stats().connection.transmitted_rtp_bytes,
            stopped
        );
        assert_native_rtp_pacing(fixture.emitted_rtp(), fixture.pacing_trace());
    }
    #[cfg(feature = "interop")]
    #[test]
    #[should_panic(expected = "native RTP pacing budget")]
    fn pacing_oracle_rejects_unpaced_primary_bytes() {
        let now = Instant::now();
        assert_native_rtp_pacing(
            &[(now, 1_000, false), (now, 1, false)],
            &[(now, 0, 80_000, 0)],
        );
    }

    #[cfg(feature = "interop")]
    #[test]
    #[should_panic(expected = "native RTP pacing budget")]
    fn pacing_oracle_rejects_unpaced_padding_bytes() {
        let now = Instant::now();
        assert_native_rtp_pacing(
            &[(now, 1_000, true), (now, 1, true)],
            &[(now, 0, 80_000, 0)],
        );
    }

    #[cfg(feature = "interop")]
    #[test]
    #[should_panic(expected = "native RTP pacing budget")]
    fn pacing_oracle_rejects_future_same_time_rate_credit() {
        let now = Instant::now();
        assert_native_rtp_pacing(
            &[(now, 1_000, true), (now, 1, true), (now, 1, false)],
            &[(now, 0, 80_000, 0), (now, 2, 8_000_000, 0)],
        );
    }

    #[cfg(feature = "interop")]
    #[test]
    #[should_panic(expected = "native RTP pacing budget")]
    fn pacing_oracle_rate_changes_do_not_clear_debt() {
        let now = Instant::now();
        assert_native_rtp_pacing(
            &[(now, 1_000, true), (now, 1, true)],
            &[(now, 0, 80_000, 0), (now, 1, 40_000, 0)],
        );
    }

    #[cfg(feature = "interop")]
    #[test]
    fn pacing_oracle_fresh_path_resets_only_its_own_byte_debt() {
        let now = Instant::now();
        assert_native_rtp_pacing(
            &[(now, 1_000, true), (now, 1_000, true)],
            &[(now, 0, 80_000, 1), (now, 1, 80_000, 2)],
        );
    }

    #[cfg(feature = "interop")]
    #[test]
    #[should_panic(expected = "native RTP pacing budget")]
    fn pacing_oracle_idle_time_cannot_bank_unbounded_service() {
        let now = Instant::now();
        let later = now + Duration::from_secs(10);
        assert_native_rtp_pacing(
            &[(later, 1_000, false), (later, 1, false)],
            &[(now, 0, 80_000, 0)],
        );
    }
    #[cfg(feature = "interop")]
    #[test]
    fn native_authenticated_feedback_survives_primary_wrap_and_inbound_retirement() {
        let mut fixture = PeerFixture::connected().without_egress_observation();
        let source = fixture.send_source(b"late-hole");
        let before = fixture.connection.commit.history.counters().received;
        for index in [65_534, 65_536, 65_535, 65_538, 65_537] {
            fixture
                .write_rtp(crate::test_support::rtp_write(source.clone(), index))
                .expect("caller-numbered primary");
        }
        fixture.drive_for(Duration::from_secs(1));
        assert_eq!(fixture.connection.stats().senders[0].transmitted_packets, 5);
        assert!(
            fixture.connection.commit.history.counters().received >= before + 5,
            "native TWCC only acknowledges packets after SRTP authentication"
        );
        fixture.drive_for(Duration::from_secs(5));
        let report = fixture
            .receiver_report
            .as_ref()
            .expect("authenticated native RR");
        assert_eq!(report.mid.as_ref(), fixture.sender_mid);
        assert_eq!(report.ssrc, fixture.connection.stats().senders[0].ssrc);
        assert_eq!(report.extended_highest_sequence, 65_538);
        let (observed, input) = fixture.observe_source(b"late-after-retirement");
        let protected = match &input {
            NetworkInput::Udp { payload, .. } | NetworkInput::IceTcp { payload, .. } => {
                payload.clone()
            }
        };
        assert_eq!(
            crate::ingress::SSRC_GUARD_BYTES,
            2 * std::mem::size_of::<u32>()
        );
        let (ingress_before, transport_before) = fixture.connection.test_inbound_guard_bytes();
        fixture
            .connection
            .ingress
            .test_limit_runtime_to_current_usage();
        fixture
            .connection
            .retire_encoding(source.header.ssrc)
            .unwrap();
        let (ingress_after, transport_after) = fixture.connection.test_inbound_guard_bytes();
        assert!(ingress_after > ingress_before);
        assert_eq!(
            ingress_after - ingress_before,
            transport_after - transport_before,
            "retirement at the full pool installs both prepaid native guard copies"
        );
        assert!(fixture.connection.stats().encodings.is_empty());
        fixture
            .connection
            .receive(observed, observed, input)
            .unwrap();
        assert_eq!(
            fixture
                .connection
                .transport
                .test_unprotect_unretired_rtp(&protected),
            Err(crate::transport::SrtpError::Replay),
            "the permanent fence must reject after replay storage is reclaimed"
        );
        fixture
            .write_rtp(crate::test_support::rtp_write(source, 65_539))
            .unwrap();
        fixture.drive_for(Duration::from_secs(1));
        assert!(fixture.connection.stats().encodings.is_empty());
        assert_eq!(fixture.connection.stats().senders[0].transmitted_packets, 6);
        assert!(fixture.connection.commit.history.counters().received >= before + 6);
        fixture.connection.abort();
        assert_eq!(fixture.connection.test_inbound_guard_bytes(), (0, 0));
        assert_eq!(fixture.connection.ingress.test_runtime_bytes(), 0);
    }

    #[cfg(feature = "interop")]
    #[test]
    fn production_two_megabit_capacity_and_native_window() {
        let mut fixture = PeerFixture::connected().without_egress_observation();
        fixture.observe_pacing_profile(RtcConnection::test_pacing_profile);
        fixture.configure_network(
            0x2201,
            NetworkPolicy {
                delay: Duration::from_millis(25),
                ..NetworkPolicy::default()
            },
        );
        fixture.configure_bottleneck(2_000_000);
        fixture.configure_time_quantum(Duration::from_millis(2));
        fixture.set_desired_bitrate(Some(MediaPayloadBitrate::from_bps(4_000_000)));
        let mid = fixture.sender_mid.clone();
        fixture.observe_native_target(|connection| {
            let envelope = connection
                .egress
                .test_envelope()
                .expect("active native controller");
            assert!(
                connection.stats().connection.rtp_bytes_in_flight
                    <= envelope.max_rtp_bytes_in_flight,
                "each committed RTP emission must fit the native send window"
            );
            envelope.native_queue_delay_target
        });
        let start = fixture.at();
        for id in 1..=6_000_u64 {
            let media = sample(id, 1_000, 48_000);
            match fixture
                .connection
                .write_rtp(fixture.at(), &mid, media)
                .map_err(|rejected| rejected.reason)
            {
                Ok(()) | Err(WriteError::WouldBlock) => {}
                Err(error) => panic!("admission: {error:?}"),
            }
            fixture.drive_for(Duration::from_millis(2));
        }
        let end = fixture.at();
        let stable_start = start + Duration::from_secs(2);
        let cohort = fixture
            .emitted_rtp()
            .iter()
            .filter(|(at, _, _)| *at >= stable_start && *at < end)
            .map(|(_, bytes, _)| *bytes)
            .sum::<u64>();
        fixture
            .connection
            .discard_pending_rtp(&mid)
            .expect("caller ends the offered cohort");
        fixture.set_desired_bitrate(None);
        fixture.drive_for(Duration::from_secs(2));
        assert_native_rtp_pacing(fixture.emitted_rtp(), fixture.pacing_trace());
        let delivered = fixture
            .delivered_rtp()
            .iter()
            .filter(|(at, _)| *at >= stable_start && *at < end)
            .map(|(_, bytes)| *bytes)
            .sum::<u64>();
        let service = 2_000_000_u128 * end.duration_since(stable_start).as_micros() / 8_000_000;
        eprintln!(
            "2mbps seed=0x2201 stable_emitted={cohort} stable_delivered={delivered} service={service} duration={:?}",
            end.duration_since(stable_start)
        );
        assert!(end.duration_since(stable_start) >= Duration::from_secs(10));
        assert_eq!(delivered, cohort, "all emission-cohort RTP must drain");
        assert!(fixture.bottleneck_samples().0.len() >= 1_000);
        assert!(u128::from(delivered) * 100 >= service * 85);
        assert_eq!(fixture.network_counters().1, 0);
        assert_eq!(
            fixture
                .delivered_rtp()
                .iter()
                .map(|(_, bytes)| *bytes)
                .sum::<u64>(),
            fixture
                .connection
                .stats()
                .connection
                .transmitted_rtp_bytes
                .saturating_add(
                    fixture
                        .connection
                        .stats()
                        .connection
                        .transmitted_padding_bytes
                ),
            "only delivered RTP may enter queue percentiles"
        );
        let stable_end = end;
        let eligible = |at: &Instant| {
            *at >= stable_start
                && *at < stable_end
                && !fixture.emitted_rtp().iter().any(|(probe_at, _, probe)| {
                    *probe
                        && *at >= *probe_at
                        && at.saturating_duration_since(*probe_at) < Duration::from_millis(120)
                })
        };
        let mut raw = fixture
            .rtp_queue_samples()
            .iter()
            .filter(|(at, _, _)| eligible(at))
            .map(|(_, sojourn, _)| *sojourn)
            .collect::<Vec<_>>();
        raw.sort_unstable();
        let mut excess = fixture
            .rtp_queue_samples()
            .iter()
            .filter(|(at, _, _)| eligible(at))
            .map(|(_, sojourn, target)| sojourn.saturating_sub(*target))
            .collect::<Vec<_>>();
        excess.sort_unstable();
        assert!(excess.len() >= 1_000);
        let p99 = excess[(excess.len() * 99).div_ceil(100) - 1];
        eprintln!(
            "production queue seed=0x2201 samples={} raw_p50={:?} raw_p95={:?} raw_p99={:?} excess_p99={p99:?}",
            excess.len(),
            raw[(raw.len() * 50).div_ceil(100) - 1],
            raw[(raw.len() * 95).div_ceil(100) - 1],
            raw[(raw.len() * 99).div_ceil(100) - 1],
        );
        // Native transport pacing exceeds the payload estimate. The removed payload
        // pacer imposed the old 10 ms excess-sojourn bound, not SCReAM itself.
    }

    #[cfg(feature = "interop")]
    #[test]
    fn feedback_driven_alr_tracks_sparse_media_after_saturated_service() {
        let mut fixture = PeerFixture::connected();
        let mut source = PeerFixture::connected();
        fixture.configure_network(
            0x6603,
            NetworkPolicy {
                delay: Duration::from_millis(25),
                ..NetworkPolicy::default()
            },
        );
        fixture.configure_bottleneck(2_000_000);
        fixture.set_desired_bitrate(Some(MediaPayloadBitrate::from_bps(4_000_000)));
        // Establish a real flight-supported reference window before reducing the
        // source. A low offered rate alone is not native SCReAM ALR evidence.
        for id in 1..=150 {
            source.drive_for(Duration::from_millis(20));
            fixture.drive_for(Duration::from_millis(20));
            fixture
                .write_rtp(crate::test_support::rtp_write(
                    source.send_source(&[0x5a; 1_000]),
                    id,
                ))
                .expect("warm native flight");
        }
        for id in 151..=170 {
            source.drive_for(Duration::from_millis(100));
            fixture.drive_for(Duration::from_millis(100));
            fixture
                .write_rtp(crate::test_support::rtp_write(
                    source.send_source(&[0x5a; 1_000]),
                    id,
                ))
                .expect("sparse actual media");
        }
        fixture.drive_for(Duration::from_millis(300));
        let (offered, application_limited) = fixture.connection.egress.observed_offer();
        assert!(offered <= 100_000, "actual sparse offer={offered}");
        assert!(
            application_limited,
            "native sparse-flow envelope={:?}",
            fixture.connection.egress.test_envelope()
        );
        assert!(fixture.connection.stats().connection.transmitted_rtp_bytes > 0);
    }
    #[test]
    fn secure_transport_history_admission_precedes_crypto_commit() {
        use crate::TransmitKind;

        let (now, mut connection) = super::send_handoff::local_send_owner();
        let epoch = connection.commit.history.test_active_epoch().unwrap();
        let left = &mut connection.transport;
        assert!(left.poll_prepared().is_none());
        let original = [0x80, 111, 0, 0, 0, 0, 0, 1, 0, 0, 0, 7, 0x55];
        let probe = SentHistory::new(PacketFeedbackKind::Rfc8888, now);
        let fixed_bytes = probe.assert_storage();
        drop(probe);
        let mut blocked =
            SentHistory::with_limit(PacketFeedbackKind::Rfc8888, fixed_bytes, now).unwrap();
        blocked.path_changed(epoch, true);
        let context = |rtp, epoch, wire_len| TransmitCommitContext {
            at: now,
            kind: DatagramKind::Rtp,
            wire_len,
            path_epoch: Some(epoch),
            rtp: Some(rtp),
        };
        assert_eq!(
            left.send_rtp_with_info(
                &original,
                0,
                TransmitKind::Original { ssrc: 7 },
                None,
                &mut |rtp, epoch, bytes| blocked
                    .prepare_commit(context(rtp, epoch, bytes))
                    .map_err(|_| TransportError::Admission),
            ),
            Err(TransportError::Admission)
        );
        assert_eq!(blocked.assert_storage(), fixed_bytes);
        assert!(left.poll_prepared().is_none());
        drop(blocked);

        // This index matches the RTP header's low bits, but cannot be
        // protected. Refusing admission must take precedence over that error.
        for (decision, expected) in [
            (Err(TransportError::Admission), TransportError::Admission),
            (Ok(()), TransportError::Crypto),
        ] {
            let mut decision = Some(decision);
            let invalid_index = 1_u64 << 48;
            assert_eq!(
                left.send_rtp_with_info(
                    &original,
                    invalid_index,
                    TransmitKind::Original { ssrc: 7 },
                    None,
                    &mut |identity, _, _| {
                        assert_eq!(identity.index, invalid_index);
                        decision.take().expect("a single admission check")
                    },
                ),
                Err(expected)
            );
            assert!(decision.is_none());
            assert!(left.poll_prepared().is_none());
        }
        let mut history = SentHistory::new(PacketFeedbackKind::Rfc8888, now);
        history.path_changed(epoch, true);
        let mut admitted_context = None;
        left.send_rtp_with_info(
            &original,
            0,
            TransmitKind::Original { ssrc: 7 },
            None,
            &mut |rtp, epoch, bytes| {
                let context = context(rtp, epoch, bytes);
                history
                    .prepare_commit(context)
                    .map_err(|_| TransportError::Admission)?;
                admitted_context = Some(context);
                Ok(())
            },
        )
        .unwrap();
        let prepared = left.poll_prepared().unwrap();
        assert_eq!(prepared.rtp.unwrap().index, 0);
        let admitted_context = admitted_context.unwrap();
        assert_eq!(admitted_context.rtp, prepared.rtp);
        assert_eq!(admitted_context.path_epoch, prepared.path_epoch);
        assert_eq!(admitted_context.wire_len, prepared.wire_len);
        history.preflight_commit(admitted_context).unwrap();
        let prepared_bytes = history.assert_storage();
        history.commit_preflighted(admitted_context).unwrap();
        assert_eq!(history.assert_storage(), prepared_bytes);
        assert_eq!(
            history.controller_inputs().bytes_in_flight,
            prepared.wire_len as u64
        );
    }

    #[cfg(feature = "interop")]
    #[test]
    fn poll_observes_committed_flight_before_batched_ack_retirement() {
        for kind in [
            PacketFeedbackKind::TransportWide,
            PacketFeedbackKind::Rfc8888,
        ] {
            batched_feedback_retires_committed_flight(kind);
        }
    }

    #[cfg(feature = "interop")]
    fn batched_feedback_retires_committed_flight(kind: PacketFeedbackKind) {
        use crate::rtcp::{
            ArrivalOffset, FeedbackBatch, FeedbackReport, Rfc8888Report, Rfc8888Status, TwccStatus,
        };
        use crate::transport::{PreparedRtpIdentity, RtpService};

        let mut fixture = PeerFixture::connected();
        fixture.set_feedback_enabled(false);
        let epoch = fixture
            .connection
            .commit
            .history
            .test_active_epoch()
            .expect("connected path");
        // Parsed report injection does not claim native RFC 8888 interoperability.
        fixture.connection.commit.history = SentHistory::new(kind, fixture.at());
        fixture.connection.commit.history.path_changed(epoch, true);
        let _ = fixture.connection.poll(fixture.at());
        for sequence in 1..=16 {
            let context = TransmitCommitContext {
                at: fixture.at(),
                kind: DatagramKind::Rtp,
                wire_len: 1_200,
                path_epoch: Some(epoch),
                rtp: Some(PreparedRtpIdentity {
                    ssrc: 7,
                    index: u64::from(sequence),
                    sequence,
                    twcc_sequence: (kind == PacketFeedbackKind::TransportWide).then_some(sequence),
                    service: RtpService::Padding,
                }),
            };
            fixture
                .connection
                .commit
                .history
                .prepare_commit(context)
                .expect("funded history preparation");
            fixture
                .connection
                .commit
                .history
                .preflight_commit(context)
                .expect("valid commit");
            fixture
                .connection
                .commit
                .history
                .commit_preflighted(context)
                .expect("preflighted history commit");
        }
        assert_eq!(
            fixture
                .connection
                .commit
                .history
                .controller_inputs()
                .bytes_in_flight,
            19_200
        );
        assert!(fixture.connection.egress.test_flight_peak() < 19_200);
        fixture.advance_clock_without_poll(Duration::from_millis(50));
        for feedback_count in 1..=8 {
            fixture
                .connection
                .ingress
                .test_queue_feedback(FeedbackBatch {
                    received_at: fixture.at(),
                    path_epoch: epoch,
                    sender_ssrc: 9,
                    report: match kind {
                        PacketFeedbackKind::TransportWide => FeedbackReport::Twcc {
                            media_ssrc: 7,
                            base_sequence: 1,
                            reference_time: 0,
                            feedback_count,
                            statuses: vec![TwccStatus::Received { delta_250us: 1 }; 16].into(),
                        },
                        PacketFeedbackKind::Rfc8888 => FeedbackReport::Rfc8888 {
                            reports: vec![Rfc8888Report {
                                ssrc: 7,
                                begin_sequence: 1,
                                statuses: (1..=16)
                                    .rev()
                                    .map(|ticks| Rfc8888Status::Received {
                                        ecn: 0,
                                        arrival_offset: ArrivalOffset::Ticks(ticks),
                                    })
                                    .collect(),
                            }]
                            .into(),
                            report_timestamp: u32::from(feedback_count),
                        },
                    },
                })
                .expect("controlled feedback fits the queue");
        }
        let mut immediate_yields = 0_usize;
        for _ in 0..32 {
            let output = fixture.connection.poll(fixture.at());
            assert!(
                !matches!(output, Output::Closed(_)),
                "unexpected closure: {output:?}"
            );
            if fixture.connection.ingress.has_pending_output()
                && let Output::Idle { next_wakeup } = output
            {
                assert_eq!(next_wakeup, Some(fixture.at()));
                immediate_yields = immediate_yields.saturating_add(1);
            }
            if fixture.connection.commit.history.counters().received == 16
                && !fixture.connection.ingress.has_pending_output()
            {
                break;
            }
        }
        assert_eq!(
            fixture.connection.commit.history.counters().received,
            16,
            "queued ACK must retire the committed batch: {:?}",
            fixture.connection.commit.history.counters(),
        );
        assert!(
            immediate_yields > 0,
            "queued feedback must yield an immediate continuation"
        );
        assert!(
            fixture
                .connection
                .commit
                .history
                .controller_inputs()
                .bytes_in_flight
                < 19_200
        );
        assert_eq!(fixture.connection.egress.test_flight_peak(), 19_200);
    }
}
