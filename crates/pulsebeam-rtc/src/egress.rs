#![allow(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "packet construction uses bounded offsets and validated wire lengths"
)]

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};

use crate::{
    Event, MediaKind, MediaPayloadBitrate, PictureRequest, RtpWrite, SenderStats, WriteError,
    congestion::{
        Config, ControllerInput, EcnValidation, FeedbackSample, Readiness, SafeRtpEnvelope,
        ScreamController, UpdateError,
    },
    negotiation::EgressSenderFacts,
    packet::RtpPacket,
    scheduler::SenderScheduler,
    transport::{
        DatagramKind, PathEpoch, PreparedRtpIdentity, PreparedTransmit, RtpAdmission, RtpService,
        Transport, TransportError,
    },
};

mod layout;
mod runtime;

const MAX_PACED_TRANSPORT_BYTES: usize = 8 * 1024 * 1024;
const RTP_TRANSPORT_ALLOWANCE: usize = 96;
const REPAIR_MAINTENANCE_BUDGET: usize = 256;
pub(crate) struct MediaEgress {
    senders: BTreeMap<u64, Sender>,
    next_sender: Option<u64>,
    by_mid: BTreeMap<Box<str>, BTreeSet<u64>>,
    // Both identities point to a non-reused sender key, even after retirement.
    issued_ssrcs: BTreeMap<u32, u64>,
    retiring: VecDeque<RetiringSender>,
    retirement_slots: usize,
    rtcp_senders: BTreeSet<u64>,
    padding_senders: BTreeSet<u64>,
    keyframe_ready: BTreeSet<u64>,
    report_ready: BTreeSet<u64>,
    queued_packets: usize,
    eligible: BTreeMap<u64, usize>,
    queued_payload_bytes: usize,
    queued_transport_bytes: usize,
    queue_time_updated_at: Instant,
    queue_active_time: Duration,
    queue_paused: bool,
    queue_enqueued_time_sum: u128,
    max_payload_bytes: usize,
    max_retransmission_bytes: usize,
    max_runtime_bytes: usize,
    runtime_bytes: usize,
    original_workspace: Vec<u8>,
    retained: BTreeMap<u64, BTreeMap<u16, RetainedPacket>>,
    repair_scopes: BTreeMap<RepairScope, Retention>,
    // Each retained position is in exactly one index. Evicting a payload
    // transfers its existing expiry slot without extending the packet's life.
    retained_expiry: BTreeSet<(Instant, RetainedKey)>,
    mapping_expiry: BTreeSet<(Instant, RetainedKey)>,
    retained_bytes: usize,
    retained_runtime_bytes: usize,
    repair_requests: BTreeMap<RepairRequest, RetainedKey>,
    next_repair_request: Option<u64>,
    bundle_reduced_size: bool,
    next_twcc: u64,
    pending: Option<PendingTransmit>,
    // One handoff at a time; poll_event precedes the next media preparation.
    primary_loss: Option<(u64, crate::MediaScope, Option<u64>)>,
    last_send_attempt: Option<Instant>,
    scheduler: SenderScheduler,
    controller: ScreamController,
    controller_origin: Instant,
    envelope: Option<SafeRtpEnvelope>,
    active_path: Option<u64>,
    path_available: bool,
    bandwidth_estimate: u64,
    desired_bitrate: u64,
    sender_report_time: Option<(Instant, Option<crate::SenderReportTime>)>,
    estimate_changed: Option<MediaPayloadBitrate>,
    next_rtcp: Instant,
    rtcp_round: Option<(u64, u64)>,
    offer_window_started: Instant,
    offered_bytes: u64,
    offered_rate: u64,
    rtp_bytes_in_flight: u64,
}

pub(crate) struct EgressUpdate {
    new_senders: BTreeMap<u64, Sender>,
    adopted: BTreeSet<u64>,
    removed: BTreeSet<u64>,
    active: BTreeMap<u64, bool>,
    next_sender: Option<u64>,
    retirement: runtime::RetirementReservation,
}

struct RetiringSender {
    sender: u64,
    queue: VecDeque<QueuedMedia>,
    repairs: BTreeMap<u64, RepairRequest>,
}

struct Sender {
    facts: EgressSenderFacts,
    bootstrap: bool,
    declared_in_answer: bool,
    runtime_bytes: usize,
    retirement_reserved: bool,
    active: bool,
    rid: Option<String>,
    rid_extension_id: Option<u8>,
    repaired_rid_extension_id: Option<u8>,
    ssrc: u32,
    rtx_ssrc: u32,
    next_rtx_sequence: u64,
    latest_rtp: Option<u64>,
    canonical_offset: Option<u32>,
    media_scope: Option<crate::MediaScope>,
    scope_retired: bool,
    highest_sequence: Option<u64>,
    highest_issued: Option<u64>,
    highest_sender_report: Option<u64>,
    queue: VecDeque<QueuedMedia>,
    queued_payload_bytes: usize,
    requested_repairs: BTreeMap<u64, RepairRequest>,
    refresh: PendingRefresh,
    refresh_window: RefreshWindow,
    reported_sequence: Option<u32>,
    pending_report: Option<(Instant, u32)>,
    fir_sequences: BTreeMap<u32, u8>,
    committed_packets: u64,
    committed_payload_bytes: u64,
}

impl Sender {
    fn live(&self) -> bool {
        self.active && !self.scope_retired
    }

    fn reduced_size(&self) -> bool {
        self.facts
            .rtcp
            .as_ref()
            .is_some_and(|rtcp| rtcp.reduced_size)
    }

    fn allows_refresh(&self, request: &crate::rtcp::KeyframeRequest) -> bool {
        if request.fir.is_some() {
            return self.live() && self.facts.fir;
        }
        self.facts.pli
            && !self.scope_retired
            && match self.refresh_window {
                RefreshWindow::Live | RefreshWindow::Entry(_) => self.active,
                RefreshWindow::Initial(since) => request.received_at >= since,
                RefreshWindow::LiveAfter(at) => self.active && request.received_at > at,
            }
    }
}

enum RefreshWindow {
    Live,
    // An opaque PLI may overtake the control reply activating its sender.
    Initial(Instant),
    // On first issue or resume, fence requests still in the receive queue.
    LiveAfter(Instant),
    // First committed primary of the current independent decoder chain.
    Entry(Instant),
}

#[derive(Default)]
struct PendingRefresh {
    pli: Option<RefreshScope>,
    fir: Option<RefreshScope>,
}

enum RefreshScope {
    Initial(Instant),
    Ssrc,
    Scoped(crate::MediaScope, u64),
}

#[derive(Clone, Copy)]
pub(crate) struct MediaLayout {
    pub(crate) emit_mid: bool,
    pub(crate) path: Option<PathEpoch>,
}

impl MediaLayout {
    #[cfg(test)]
    pub(crate) const STANDARD: Self = Self {
        emit_mid: true,
        path: None,
    };

    fn matches_path(self, transport: &Transport) -> bool {
        self.path
            .is_none_or(|epoch| Some(epoch) == transport.authenticated_rtp_epoch())
    }
}

#[derive(Default)]
struct MediaCost {
    packets: usize,
    payload: usize,
    transport: usize,
    extensions: usize,
    workspace: usize,
}

/// Exclusive, uncommitted local admission. Cancellation consumes no sequence,
/// queue capacity or offered traffic, and cannot displace an incumbent.
#[must_use]
pub struct PreparedRtp<'a> {
    egress: &'a mut MediaEgress,
    at: Instant,
    index: u64,
    packet: RtpWrite,
    policy: crate::BoundedRtp,
    layout: MediaLayout,
    transport: usize,
    reservation: runtime::MediaReservation,
}

impl PreparedRtp<'_> {
    pub fn cancel(self) -> RtpWrite {
        self.packet
    }

    pub fn submit(self) {
        self.egress.commit_media(
            self.at,
            self.index,
            self.reservation,
            self.policy.replace_queued,
            BatchStart::Regular,
            std::iter::once((self.packet, self.policy, self.layout, self.transport)),
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BatchStart {
    Regular,
    DecoderEntry,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnitBoundary {
    Start(BatchStart),
    Continuation,
    Discard,
}

struct QueuedMedia {
    boundary: UnitBoundary,
    enqueued_at: Duration,
    media: RtpWrite,
    layout: MediaLayout,
    clock: Option<crate::RtpClockAnchor>,
    scope: Option<crate::MediaScope>,
    payload_bytes: usize,
    transport_estimate: usize,
}

// A queued NACK names the retained original, not the next packet with the same
// wire sequence after rollover. Expiry uses the same exact identity.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct RetainedKey {
    sender: u64,
    index: u64,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct RepairRequest {
    eligible_at: Instant,
    id: u64,
}

/// The submitted output and its source coordinates, not a new send reservation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RepairMiss {
    key: RetainedKey,
    scope: crate::MediaScope,
    expires: Instant,
}

impl RepairMiss {
    pub fn scope(self) -> crate::MediaScope {
        self.scope
    }
    pub fn expires(self) -> Instant {
        self.expires
    }
}

// Retiring a branch must not walk every cached packet. One fence lives
// exactly as long as its last retained payload or repair mapping.
type RepairScope = (std::num::NonZeroU128, Option<std::num::NonZeroU64>);

fn repair_scope(scope: crate::MediaScope) -> RepairScope {
    (scope.owner(), scope.provenance())
}

#[derive(Default)]
struct Retention {
    packets: usize,
    retired: bool,
}

struct RetainedPacket {
    missing: Option<std::num::NonZeroU16>,
    index: u64,
    scope: Option<crate::MediaScope>,
    layout: MediaLayout,
    timestamp: u32,
    packet: Vec<u8>,
    expires: Instant,
    last_repair_at: Option<Instant>,
    transport_bytes: usize,
}

enum PendingTransmit {
    Original {
        sender: u64,
        sequence: u16,
        timestamp: u32,
        twcc: Option<u16>,
        packet: Vec<u8>,
    },
    Repair {
        sender: u64,
        request: RepairRequest,
        original_index: u64,
        sequence: u16,
        twcc: Option<u16>,
    },
    Control {
        sender: u64,
        timestamp: u64,
    },
    Padding {
        sender: u64,
        ssrc: u32,
        sequence: u16,
        twcc: Option<u16>,
    },
}

impl PendingTransmit {
    fn sender(&self) -> u64 {
        match *self {
            Self::Original { sender, .. }
            | Self::Repair { sender, .. }
            | Self::Control { sender, .. }
            | Self::Padding { sender, .. } => sender,
        }
    }
}

pub(crate) enum PrepareResult {
    Prepared,
    Blocked,
    Fatal,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct EgressStats {
    pub(crate) queued_transport_bytes: usize,
    pub(crate) bandwidth_estimate: u64,
    pub(crate) pacing_bitrate: u64,
}

impl MediaEgress {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        facts: Box<[EgressSenderFacts]>,
        bundle_reduced_size: bool,
        randomness: &[u8; 32],
        max_payload_bytes: usize,
        max_retransmission_bytes: usize,
        max_runtime_bytes: usize,
        accepted_at: Instant,
    ) -> Result<Self, crate::AcceptError> {
        let mut senders: BTreeMap<_, _> = facts
            .into_vec()
            .into_iter()
            .map(|facts| {
                let (ssrc, rtx_ssrc, rtx_sequence) = sender_rtp_identity(randomness, facts.id);
                (
                    facts.id.value(),
                    Sender {
                        bootstrap: true,
                        declared_in_answer: true,
                        active: true,
                        runtime_bytes: 0,
                        retirement_reserved: true,
                        rid: None,
                        rid_extension_id: None,
                        repaired_rid_extension_id: None,
                        ssrc,
                        rtx_ssrc,
                        next_rtx_sequence: u64::from(rtx_sequence),
                        latest_rtp: None,
                        canonical_offset: None,
                        media_scope: None,
                        scope_retired: false,
                        highest_sequence: None,
                        highest_issued: None,
                        highest_sender_report: None,
                        queue: VecDeque::new(),
                        queued_payload_bytes: 0,
                        requested_repairs: BTreeMap::new(),
                        refresh: PendingRefresh::default(),
                        refresh_window: RefreshWindow::Live,
                        reported_sequence: None,
                        pending_report: None,
                        fir_sequences: BTreeMap::new(),
                        committed_packets: 0,
                        committed_payload_bytes: 0,
                        facts,
                    },
                )
            })
            .collect();
        let twcc_seed = sender_seed(randomness, u64::MAX);
        let next_sender = senders
            .last_key_value()
            .map_or(Some(1), |(&id, _)| id.checked_add(1));
        let mut by_mid: BTreeMap<Box<str>, BTreeSet<u64>> = BTreeMap::new();
        let mut issued_ssrcs = BTreeMap::new();
        let mut padding_senders = BTreeSet::new();
        for (&id, s) in &senders {
            by_mid.entry(s.facts.mid.clone()).or_default().insert(id);
            if issued_ssrcs.insert(s.ssrc, id).is_some() {
                return Err(crate::AcceptError::CapabilityConflict);
            }
            if s.facts.retransmission_payload_type.is_some() {
                if issued_ssrcs.insert(s.rtx_ssrc, id).is_some() {
                    return Err(crate::AcceptError::CapabilityConflict);
                }
                padding_senders.insert(id);
            }
        }
        let retirement_slots = senders.len();
        let mut retiring = VecDeque::new();
        let runtime_bytes = runtime::bootstrap(
            &mut senders,
            &by_mid,
            &issued_ssrcs,
            &mut retiring,
            max_runtime_bytes,
        )?;
        let mut owner = Self {
            senders,
            next_sender,
            by_mid,
            issued_ssrcs,
            retiring,
            retirement_slots,
            rtcp_senders: BTreeSet::new(),
            padding_senders,
            keyframe_ready: BTreeSet::new(),
            report_ready: BTreeSet::new(),
            queued_packets: 0,
            eligible: BTreeMap::new(),
            queued_payload_bytes: 0,
            queued_transport_bytes: 0,
            queue_time_updated_at: accepted_at,
            queue_active_time: Duration::ZERO,
            queue_paused: true,
            queue_enqueued_time_sum: 0,
            max_payload_bytes,
            max_retransmission_bytes,
            max_runtime_bytes,
            runtime_bytes,
            retained: BTreeMap::new(),
            repair_scopes: BTreeMap::new(),
            retained_expiry: BTreeSet::new(),
            mapping_expiry: BTreeSet::new(),
            retained_bytes: 0,
            retained_runtime_bytes: 0,
            original_workspace: Vec::new(),
            repair_requests: BTreeMap::new(),
            next_repair_request: Some(0),
            bundle_reduced_size,
            next_twcc: u64::from(u16::from_be_bytes([twcc_seed[0], twcc_seed[1]])),
            pending: None,
            primary_loss: None,
            last_send_attempt: None,
            scheduler: SenderScheduler::default(),
            controller: ScreamController::new(Config::default())
                .map_err(|_| crate::AcceptError::InvalidConfiguration)?,
            controller_origin: accepted_at,
            envelope: None,
            active_path: None,
            path_available: false,
            bandwidth_estimate: 0,
            desired_bitrate: 0,
            sender_report_time: None,
            estimate_changed: None,
            next_rtcp: accepted_at
                .checked_add(Duration::from_secs(1))
                .unwrap_or(accepted_at),
            rtcp_round: None,
            offer_window_started: accepted_at,
            offered_bytes: 0,
            offered_rate: 0,
            rtp_bytes_in_flight: 0,
        };
        owner.update_estimate(owner.controller.snapshot().target_media_payload_rate);
        owner.estimate_changed = None;
        Ok(owner)
    }

    #[allow(
        clippy::result_large_err,
        reason = "keep caller-owned input inline instead of allocating an error wrapper"
    )]
    #[cfg(test)]
    pub(crate) fn admit(
        &mut self,
        at: Instant,
        mid: &str,
        media: RtpWrite,
    ) -> Result<(), (WriteError, RtpWrite)> {
        self.admit_encoding(at, mid, None, media)
    }

    #[allow(
        clippy::result_large_err,
        reason = "preserve caller-owned packet on rejection"
    )]
    fn active_sender(&self, mid: &str, ssrc: Option<u32>) -> Option<u64> {
        let mut matches = self.by_mid.get(mid)?.iter().copied().filter(|id| {
            self.senders
                .get(id)
                .is_some_and(|sender| sender.active && ssrc.is_none_or(|ssrc| sender.ssrc == ssrc))
        });
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    pub(crate) fn declared_answer_fid(&self, mid: &str, primary: Option<u32>) -> Option<[u32; 2]> {
        self.fid(mid, primary, true)
    }

    pub(crate) fn fid(
        &self,
        mid: &str,
        primary: Option<u32>,
        answer_only: bool,
    ) -> Option<[u32; 2]> {
        let sender = self.sender_description(mid, primary)?;
        ((!answer_only || sender.declared_in_answer)
            && sender.facts.profile.kind() == MediaKind::Video
            && sender.facts.retransmission_payload_type.is_some()
            && sender.rid.is_none()
            && sender.ssrc != sender.rtx_ssrc)
            .then_some([sender.ssrc, sender.rtx_ssrc])
    }

    pub(crate) fn rtp_sender(&self, mid: &str) -> Option<(u32, u8)> {
        let keys = self.by_mid.get(mid)?;
        if keys.len() != 1 {
            return None;
        }
        let sender = self.senders.get(keys.first()?)?;
        Some((sender.ssrc, sender.facts.payload_type))
    }

    pub(crate) fn sender_mid(&self, primary: u32) -> Option<&str> {
        Some(&self.senders.get(&self.primary_key(primary)?)?.facts.mid)
    }

    fn primary_key(&self, ssrc: u32) -> Option<u64> {
        let key = *self.issued_ssrcs.get(&ssrc)?;
        (self.senders.get(&key)?.ssrc == ssrc).then_some(key)
    }

    fn sender_description(&self, mid: &str, primary: Option<u32>) -> Option<&Sender> {
        // A specific installed sender has a wire description even while paused.
        // Without a primary, only an unambiguous active sender identifies a binding.
        let key = match primary {
            Some(primary) => self.primary_key(primary)?,
            None => self.active_sender(mid, None)?,
        };
        let sender = self.senders.get(&key)?;
        (sender.facts.mid.as_ref() == mid).then_some(sender)
    }

    pub(crate) fn profile(&self, mid: &str, primary: Option<u32>) -> Option<crate::CodecProfile> {
        Some(self.sender_description(mid, primary)?.facts.profile)
    }

    pub(crate) fn extension_form(
        &self,
        mid: &str,
        primary: Option<u32>,
    ) -> Option<crate::RtpExtensionForm> {
        self.sender_description(mid, primary)
            .map(sender_extension_form)
    }

    pub(crate) fn extension_id(&self, mid: &str, primary: Option<u32>, uri: &str) -> Option<u8> {
        media_extension_id(self.sender_description(mid, primary)?, uri)
    }

    pub(crate) fn idle_primary(&self, mid: &str, primary: u32) -> Result<(), WriteError> {
        let sender = self
            .sender_description(mid, Some(primary))
            .filter(|sender| sender.active)
            .ok_or(WriteError::UnknownStream)?;
        if !sender.queue.is_empty() {
            return Err(WriteError::WouldBlock);
        }
        Ok(())
    }

    pub(crate) fn progress(
        &self,
        mid: &str,
        primary: Option<u32>,
    ) -> Option<crate::RtpEgressProgress> {
        let sender = self.sender_description(mid, primary)?;
        Some(crate::RtpEgressProgress {
            sender: sender.facts.id,
            primary: sender.highest_sequence,
            issued: sender.highest_issued,
            sender_report: sender.highest_sender_report,
        })
    }

    pub(crate) fn plaintext_rtp_sizes(
        &self,
        mid: &str,
        primary: Option<u32>,
        media: &RtpWrite,
        emit_mid: bool,
    ) -> Result<(usize, Option<usize>), WriteError> {
        self.rtp_sizes(
            mid,
            primary,
            media.payload.len(),
            &media.extensions,
            emit_mid,
        )
    }

    pub(crate) fn rtp_sizes(
        &self,
        mid: &str,
        primary: Option<u32>,
        payload: usize,
        extensions: &[crate::RtpExtension],
        emit_mid: bool,
    ) -> Result<(usize, Option<usize>), WriteError> {
        let sender = self
            .senders
            .get(
                &self
                    .active_sender(mid, primary)
                    .ok_or(WriteError::UnknownStream)?,
            )
            .ok_or(WriteError::UnknownStream)?;
        let bytes = |repair| {
            layout::packet(sender, payload, extensions, emit_mid, repair)
                .map(layout::PacketLayout::wire_bytes)
                .ok_or(WriteError::InvalidRtp)
        };
        let repair = sender
            .facts
            .retransmission_payload_type
            .map(|_| bytes(true))
            .transpose()?;
        Ok((bytes(false)?, repair))
    }

    #[cfg(test)]
    pub(crate) fn admit_encoding(
        &mut self,
        at: Instant,
        mid: &str,
        ssrc: Option<u32>,
        media: RtpWrite,
    ) -> Result<(), (WriteError, RtpWrite)> {
        self.admit_with_policy(
            at,
            mid,
            ssrc,
            media,
            crate::BoundedRtp::PATH,
            MediaLayout::STANDARD,
        )
    }

    #[cfg(test)]
    fn admit_with_policy(
        &mut self,
        at: Instant,
        mid: &str,
        ssrc: Option<u32>,
        media: RtpWrite,
        policy: crate::BoundedRtp,
        media_layout: MediaLayout,
    ) -> Result<(), (WriteError, RtpWrite)> {
        self.prepare_with_policy(at, mid, ssrc, media, policy, media_layout)
            .map(PreparedRtp::submit)
    }

    pub(crate) fn prepare_with_policy(
        &mut self,
        at: Instant,
        mid: &str,
        ssrc: Option<u32>,
        media: RtpWrite,
        policy: crate::BoundedRtp,
        layout: MediaLayout,
    ) -> Result<PreparedRtp<'_>, (WriteError, RtpWrite)> {
        let mut cost = MediaCost::default();
        let result = (|| {
            let index = self.admission_sender(mid, ssrc, policy.replace_queued)?;
            let transport = self.measure_media(index, &media, layout, &mut cost)?;
            let reservation = self.fund_media(index, &cost)?;
            Ok((index, transport, reservation))
        })();
        match result {
            Ok((index, transport, reservation)) => Ok(PreparedRtp {
                egress: self,
                at,
                index,
                packet: media,
                policy,
                layout,
                transport,
                reservation,
            }),
            Err(error) => Err((error, media)),
        }
    }

    pub(crate) fn admit_batch(
        &mut self,
        at: Instant,
        mid: &str,
        primary: Option<u32>,
        start: BatchStart,
        mut writes: Vec<(RtpWrite, crate::BoundedRtp, MediaLayout, usize)>,
    ) -> Result<(), WriteError> {
        let replace = writes
            .first()
            .ok_or(WriteError::InvalidRtp)?
            .1
            .replace_queued;
        let index = self.admission_sender(mid, primary, replace)?;
        let mut cost = MediaCost::default();
        for (packet, _, layout, transport) in &mut writes {
            *transport = self.measure_media(index, packet, *layout, &mut cost)?;
        }
        let reservation = self.fund_media(index, &cost)?;
        self.commit_media(at, index, reservation, replace, start, writes);
        Ok(())
    }

    fn admission_sender(
        &self,
        mid: &str,
        primary: Option<u32>,
        replace: bool,
    ) -> Result<u64, WriteError> {
        let index = self
            .active_sender(mid, primary)
            .ok_or(WriteError::UnknownStream)?;
        if replace && self.pending_primary() == Some(index) {
            return Err(WriteError::WouldBlock);
        }
        Ok(index)
    }

    fn measure_media(
        &self,
        index: u64,
        media: &RtpWrite,
        media_layout: MediaLayout,
        cost: &mut MediaCost,
    ) -> Result<usize, WriteError> {
        if media.sequence >= (1_u64 << 48) {
            return Err(WriteError::IndexExhausted);
        }
        let state = self.senders.get(&index).ok_or(WriteError::UnknownStream)?;
        let layout =
            layout::original(state, media, media_layout.emit_mid).ok_or(WriteError::InvalidRtp)?;
        let payload = media.payload.len();
        let transport = payload
            .saturating_add(RTP_TRANSPORT_ALLOWANCE)
            .saturating_add(
                media
                    .extensions
                    .iter()
                    .map(|value| value.value.len().saturating_add(2))
                    .sum::<usize>(),
            );
        if layout.wire_bytes() > usize::from(u16::MAX) || transport > usize::from(u16::MAX) {
            return Err(WriteError::InvalidRtp);
        }
        cost.packets += 1;
        cost.payload = cost.payload.saturating_add(payload);
        cost.transport = cost.transport.saturating_add(transport);
        cost.extensions = cost
            .extensions
            .saturating_add(runtime::extension_bytes(media));
        cost.workspace = cost.workspace.max(layout.wire_bytes());
        Ok(transport)
    }

    fn fund_media(
        &mut self,
        index: u64,
        cost: &MediaCost,
    ) -> Result<runtime::MediaReservation, WriteError> {
        // Keep the incumbent funded until all newcomer writes fit together.
        if cost.payload
            <= self
                .max_payload_bytes
                .saturating_sub(self.queued_payload_bytes)
            && cost.transport
                <= MAX_PACED_TRANSPORT_BYTES.saturating_sub(self.queued_transport_bytes)
            && let Some(reservation) =
                self.prepare_media(index, cost.packets, cost.extensions, cost.workspace)
        {
            return Ok(reservation);
        }
        self.offered_bytes = self.offered_bytes.saturating_add(cost.payload as u64);
        Err(WriteError::WouldBlock)
    }

    fn commit_media(
        &mut self,
        at: Instant,
        index: u64,
        reservation: runtime::MediaReservation,
        replace: bool,
        start: BatchStart,
        writes: impl IntoIterator<Item = (RtpWrite, crate::BoundedRtp, MediaLayout, usize)>,
    ) {
        self.commit_reservation(index, reservation);
        if replace {
            self.primary_loss.take_if(|(key, ..)| *key == index);
            while self.pop_head(index).is_some() {}
        }
        let enqueued_at = self.queue_time_at(at);
        #[allow(
            clippy::expect_used,
            reason = "fund_media reserved this sender synchronously"
        )]
        let state = self.senders.get_mut(&index).expect("reserved sender");
        for (offset, (media, policy, layout, transport_estimate)) in writes.into_iter().enumerate()
        {
            let payload_bytes = media.payload.len();
            self.offered_bytes = self.offered_bytes.saturating_add(payload_bytes as u64);
            self.queued_payload_bytes += payload_bytes;
            self.queued_transport_bytes += transport_estimate;
            self.queued_packets += 1;
            state.queued_payload_bytes += payload_bytes;
            self.queue_enqueued_time_sum = self
                .queue_enqueued_time_sum
                .saturating_add(enqueued_at.as_nanos());
            self.eligible.entry(index).or_insert(transport_estimate);
            state.queue.push_back(QueuedMedia {
                boundary: if offset == 0 {
                    UnitBoundary::Start(start)
                } else {
                    UnitBoundary::Continuation
                },
                enqueued_at,
                media,
                layout,
                clock: policy.clock,
                scope: policy.scope,
                payload_bytes,
                transport_estimate,
            });
        }
        self.refresh_pacer_queue(at);
    }

    pub(crate) fn set_desired_bitrate(&mut self, bitrate: Option<MediaPayloadBitrate>) {
        self.desired_bitrate = bitrate.map_or(0, MediaPayloadBitrate::as_bps);
    }

    fn pending_primary(&self) -> Option<u64> {
        let PendingTransmit::Original { sender, .. } = self.pending.as_ref()? else {
            return None;
        };
        Some(*sender)
    }

    pub(crate) fn pending_primary_mid(&self) -> Option<&str> {
        Some(&self.senders.get(&self.pending_primary()?)?.facts.mid)
    }

    pub(crate) fn pending_sender_paused(&self) -> bool {
        self.pending
            .as_ref()
            .and_then(|pending| self.senders.get(&pending.sender()))
            .is_some_and(|sender| !sender.active)
    }

    fn discard_unsent(&mut self, index: u64) {
        // A submitted primary still needs its head for the writer receipt.
        let keep = usize::from(self.pending_primary() == Some(index));
        let Some(state) = self.senders.get_mut(&index) else {
            return;
        };
        for queued in state.queue.drain(keep..) {
            state.queued_payload_bytes = state
                .queued_payload_bytes
                .saturating_sub(queued.payload_bytes);
            Self::debit_queue(
                &queued,
                &mut self.runtime_bytes,
                &mut self.queue_enqueued_time_sum,
                &mut self.queued_packets,
                &mut self.queued_payload_bytes,
                &mut self.queued_transport_bytes,
            );
        }
        if state.queue.is_empty() {
            self.eligible.remove(&index);
        }
    }

    pub(crate) fn discard_pending(&mut self, mid: &str) -> Result<(), WriteError> {
        let indexes = self.by_mid.get(mid).ok_or(WriteError::UnknownStream)?;
        let indexes: Vec<_> = indexes.iter().copied().collect();
        for index in indexes {
            self.discard_unsent(index);
        }
        self.refresh_pacer_queue(self.queue_time_updated_at);
        Ok(())
    }

    pub(crate) fn retire_scope(&mut self, scope: crate::MediaScope) {
        self.primary_loss
            .take_if(|(_, lost, _)| scope.includes(*lost));
        self.discard_pending_scope(scope);
        let first = repair_scope(scope);
        let last = (first.0, first.1.or(Some(std::num::NonZeroU64::MAX)));
        for (_, retention) in self.repair_scopes.range_mut(first..=last) {
            retention.retired = true;
        }
        for (&key, sender) in &mut self.senders {
            if sender
                .media_scope
                .is_some_and(|current| scope.includes(current))
            {
                sender.scope_retired = true;
                sender.refresh = PendingRefresh::default();
                self.keyframe_ready.remove(&key);
                self.rtcp_senders.remove(&key);
                self.padding_senders.remove(&key);
            }
        }
    }

    pub(crate) fn pending_primary_scope(&self) -> Option<crate::MediaScope> {
        self.senders
            .get(&self.pending_primary()?)?
            .queue
            .front()?
            .scope
    }

    pub(crate) fn discard_pending_scope(&mut self, scope: crate::MediaScope) {
        let pending = self.pending_primary();
        for (&index, state) in &mut self.senders {
            let before = state.queue.len();
            // A unit can span several parents. Removing just the matching
            // fragments would leave an unsendable prefix or tail.
            let mut issued = pending == Some(index);
            for unit in state
                .queue
                .make_contiguous()
                .chunk_by_mut(|_, next| next.boundary == UnitBoundary::Continuation)
            {
                let protected = usize::from(std::mem::take(&mut issued));
                if unit
                    .iter()
                    .any(|q| q.scope.is_some_and(|s| scope.includes(s)))
                {
                    // The issued head belongs to the writer until settlement.
                    for queued in unit.iter_mut().skip(protected) {
                        queued.boundary = UnitBoundary::Discard;
                    }
                }
            }
            state.queue.retain(|queued| {
                if queued.boundary != UnitBoundary::Discard {
                    return true;
                }
                Self::debit_queue(
                    queued,
                    &mut self.runtime_bytes,
                    &mut self.queue_enqueued_time_sum,
                    &mut self.queued_packets,
                    &mut self.queued_payload_bytes,
                    &mut self.queued_transport_bytes,
                );
                state.queued_payload_bytes = state
                    .queued_payload_bytes
                    .saturating_sub(queued.payload_bytes);
                false
            });
            if state.queue.len() == before {
                continue;
            }
            if let Some(next) = state.queue.front() {
                self.eligible.insert(index, next.transport_estimate);
            } else {
                self.eligible.remove(&index);
            }
        }
        self.refresh_pacer_queue(self.queue_time_updated_at);
    }

    pub(crate) fn stage_configuration(
        &self,
        desired: &[(crate::rtp_config::PhysicalBinding, bool)],
        randomness: &[u8; 32],
        removed: &[u32],
        scope: impl Into<crate::rtp_config::ConfigurationScope>,
    ) -> Result<EgressUpdate, crate::RtpConfigurationError> {
        use crate::{RtpConfigurationError as Error, rtp_config::ConfigurationScope};
        let scope = scope.into();
        let mut update = EgressUpdate {
            new_senders: BTreeMap::new(),
            adopted: BTreeSet::new(),
            removed: BTreeSet::new(),
            active: if scope == ConfigurationScope::Bootstrap {
                self.senders.keys().map(|&key| (key, false)).collect()
            } else {
                BTreeMap::new()
            },
            next_sender: self.next_sender,
            retirement: runtime::RetirementReservation::current(self),
        };
        let mut issued = BTreeSet::new();
        for (physical, active) in desired.iter().filter(|(physical, _)| physical.outbound) {
            let encoding = physical.encoding();
            if let Some(keys) = self.by_mid.get(physical.binding.mid.as_str()) {
                update.removed.extend(
                    keys.iter()
                        .copied()
                        .filter(|key| self.senders.get(key).is_some_and(|sender| sender.bootstrap)),
                );
            }
            if let Some(key) = self.primary_key(encoding.primary) {
                let sender = self.senders.get(&key).ok_or(Error::ConnectionState)?;
                let mut facts = physical.egress_facts(sender.facts.id)?;
                // Typed adoption cannot renegotiate an established SDP wire form.
                if physical
                    .binding
                    .extmap_allow_mixed
                    .is_some_and(|mixed| mixed != sender.facts.allow_mixed_extensions)
                {
                    return Err(Error::Collision);
                }
                facts.allow_mixed_extensions = sender.facts.allow_mixed_extensions;
                let mut previous = sender.facts.clone();
                previous
                    .forwarded_extensions
                    .sort_by_key(|extension| extension.0);
                if previous != facts
                    || encoding.repair.is_some_and(|ssrc| ssrc != sender.rtx_ssrc)
                    || sender.rid != encoding.rid
                {
                    return Err(Error::Collision);
                }
                update.adopted.insert(key);
                update.active.insert(key, *active);
                continue;
            }
            for ssrc in std::iter::once(encoding.primary).chain(encoding.repair) {
                if self.issued_ssrcs.contains_key(&ssrc) || !issued.insert(ssrc) {
                    return Err(Error::Collision);
                }
            }
            let key = update.next_sender.ok_or(Error::Capacity)?;
            let id = crate::id::SenderId::new(key).ok_or(Error::Capacity)?;
            update.next_sender = key.checked_add(1);
            let facts = physical.egress_facts(id)?;
            let (_, fallback_repair, rtx_sequence) = sender_rtp_identity(randomness, id);
            update.new_senders.insert(
                key,
                Sender {
                    facts,
                    bootstrap: false,
                    declared_in_answer: false,
                    active: *active,
                    runtime_bytes: 0,
                    retirement_reserved: true,
                    rid: encoding.rid.clone(),
                    rid_extension_id: physical.extension_id(crate::RID_EXTENSION),
                    repaired_rid_extension_id: physical.extension_id(crate::REPAIRED_RID_EXTENSION),
                    ssrc: encoding.primary,
                    rtx_ssrc: encoding.repair.unwrap_or(fallback_repair),
                    next_rtx_sequence: u64::from(rtx_sequence),
                    latest_rtp: None,
                    canonical_offset: None,
                    media_scope: None,
                    scope_retired: false,
                    highest_sequence: None,
                    highest_issued: None,
                    highest_sender_report: None,
                    queue: VecDeque::new(),
                    queued_payload_bytes: 0,
                    requested_repairs: BTreeMap::new(),
                    refresh: PendingRefresh::default(),
                    refresh_window: RefreshWindow::Live,
                    reported_sequence: None,
                    pending_report: None,
                    fir_sequences: BTreeMap::new(),
                    committed_packets: 0,
                    committed_payload_bytes: 0,
                },
            );
            update.active.insert(key, *active);
        }
        for primary in removed {
            let key = self.primary_key(*primary).ok_or(Error::Invalid)?;
            if update.active.contains_key(&key) {
                return Err(Error::Invalid);
            }
            update.removed.insert(key);
        }
        if scope == ConfigurationScope::Complete {
            update.removed.extend(
                self.senders
                    .keys()
                    .filter(|key| !update.active.contains_key(key))
                    .copied(),
            );
        }
        update.removed.retain(|key| !update.adopted.contains(key));
        for key in &update.removed {
            update.active.remove(key);
        }
        self.stage_runtime(&mut update)?;
        Ok(update)
    }

    pub(crate) fn retiring_ssrcs<'a>(
        &'a self,
        update: &'a EgressUpdate,
    ) -> impl Iterator<Item = u32> + 'a {
        update
            .removed
            .iter()
            .filter_map(|key| self.senders.get(key))
            .flat_map(|sender| {
                std::iter::once(sender.ssrc).chain(
                    sender
                        .facts
                        .retransmission_payload_type
                        .map(|_| sender.rtx_ssrc),
                )
            })
    }

    pub(crate) fn set_encoding_active(
        &mut self,
        primary: u32,
        active: bool,
        at: Instant,
    ) -> Result<(), crate::RtpConfigurationError> {
        let key = self
            .primary_key(primary)
            .ok_or(crate::RtpConfigurationError::ConnectionState)?;
        self.set_sender_active(key, active, at);
        Ok(())
    }

    fn set_sender_active(&mut self, key: u64, active: bool, at: Instant) {
        let Some(sender) = self.senders.get_mut(&key) else {
            return;
        };
        if !sender.active && matches!(sender.refresh_window, RefreshWindow::Initial(_)) {
            if !active {
                return;
            }
            if sender.refresh.pli.is_some() {
                self.keyframe_ready.insert(key);
            }
        } else if sender.active != active && sender.facts.profile == crate::CodecProfile::Opaque {
            sender.refresh_window = RefreshWindow::LiveAfter(at);
        }
        sender.active = active;
        if !active {
            sender.refresh = PendingRefresh::default();
            self.keyframe_ready.remove(&key);
            self.rtcp_senders.remove(&key);
            self.padding_senders.remove(&key);
            if self.pending_primary() == Some(key) {
                self.discard_unsent(key);
            } else {
                self.cancel_sender_work(key);
            }
        } else if !sender.scope_retired {
            if sender.canonical_offset.is_some() {
                self.rtcp_senders.insert(key);
            }
            if sender.facts.retransmission_payload_type.is_some() {
                self.padding_senders.insert(key);
            }
        }
    }

    /// Returns whether retirement detached the pending transmit from its sender.
    pub(crate) fn commit_configuration(&mut self, update: EgressUpdate, at: Instant) -> bool {
        let cancel_pending = self
            .pending
            .as_ref()
            .is_some_and(|pending| update.removed.contains(&pending.sender()));
        for key in update.removed {
            self.retire_sender(key);
        }
        // Pausing can release queued bytes from the staged reservation.
        self.commit_retirement(update.retirement);
        for (&key, &active) in &update.active {
            if let Some(sender) = self.senders.get_mut(&key)
                && update.adopted.contains(&key)
            {
                sender.bootstrap = false;
            }
            self.set_sender_active(key, active, at);
        }
        for (key, mut sender) in update.new_senders {
            if !sender.active
                && sender.facts.profile == crate::CodecProfile::Opaque
                && sender.facts.pli
            {
                sender.refresh_window = RefreshWindow::Initial(at);
            }
            self.by_mid
                .entry(sender.facts.mid.clone())
                .or_default()
                .insert(key);
            self.issued_ssrcs.insert(sender.ssrc, key);
            if sender.facts.retransmission_payload_type.is_some() {
                self.issued_ssrcs.insert(sender.rtx_ssrc, key);
                if sender.active {
                    self.padding_senders.insert(key);
                }
            }
            self.senders.insert(key, sender);
        }
        if cancel_pending {
            self.reject_protected(self.queue_time_updated_at, false);
        }
        if self.senders.is_empty() {
            self.runtime_bytes = self
                .runtime_bytes
                .saturating_sub(self.original_workspace.capacity());
            self.original_workspace = Vec::new();
        }
        self.next_sender = update.next_sender;
        self.refresh_pacer_queue(self.queue_time_updated_at);
        cancel_pending
    }

    fn retire_sender(&mut self, key: u64) {
        self.primary_loss.take_if(|(sender, ..)| *sender == key);
        let Some(sender) = self.senders.remove(&key) else {
            return;
        };
        if let Some(keys) = self.by_mid.get_mut(sender.facts.mid.as_ref()) {
            keys.remove(&key);
            if keys.is_empty() {
                self.by_mid.remove(sender.facts.mid.as_ref());
                self.runtime_bytes = self
                    .runtime_bytes
                    .saturating_sub(runtime::MID_GROUP_BYTES)
                    .saturating_sub(sender.facts.mid.len());
            }
        }
        self.eligible.remove(&key);
        self.scheduler.retire(key);
        self.rtcp_senders.remove(&key);
        self.padding_senders.remove(&key);
        self.keyframe_ready.remove(&key);
        self.report_ready.remove(&key);
        self.runtime_bytes = self
            .runtime_bytes
            .saturating_sub(sender.runtime_bytes)
            .saturating_sub(
                sender
                    .fir_sequences
                    .len()
                    .saturating_mul(runtime::FIR_BYTES),
            );
        let queue_bytes = runtime::queue_bytes(&sender.queue);
        if sender.retirement_reserved {
            if !sender.queue.is_empty()
                || !sender.requested_repairs.is_empty()
                || self.retained.contains_key(&key)
            {
                self.enqueue_retirement(RetiringSender {
                    sender: key,
                    queue: sender.queue,
                    repairs: sender.requested_repairs,
                });
            } else {
                self.retirement_slots = self.retirement_slots.saturating_sub(1);
                self.runtime_bytes = self.runtime_bytes.saturating_sub(queue_bytes);
            }
        } else {
            self.runtime_bytes = self.runtime_bytes.saturating_sub(queue_bytes);
            // A paused job already owns the cleanup reservation and will also
            // reclaim this terminal sender's cache without a second allocation.
            debug_assert!(sender.queue.is_empty() && sender.requested_repairs.is_empty());
        }
    }

    fn finish_paused_primary(&mut self, key: u64) {
        if self.senders.get(&key).is_some_and(|sender| !sender.active) {
            self.cancel_sender_work(key);
        }
    }

    fn cancel_sender_work(&mut self, key: u64) {
        let Some(sender) = self.senders.get_mut(&key) else {
            return;
        };
        let queue = std::mem::take(&mut sender.queue);
        let repairs = std::mem::take(&mut sender.requested_repairs);
        sender.queued_payload_bytes = 0;
        self.eligible.remove(&key);
        if !queue.is_empty() || !repairs.is_empty() {
            debug_assert!(sender.retirement_reserved);
            sender.retirement_reserved = false;
            self.enqueue_retirement(RetiringSender {
                sender: key,
                queue,
                repairs,
            });
        } else {
            self.runtime_bytes = self
                .runtime_bytes
                .saturating_sub(runtime::queue_bytes(&queue));
        }
    }

    fn clean_retired(&mut self, at: Instant) {
        if self.retiring.is_empty() {
            self.release_idle_retirement();
            return;
        }
        for _ in 0..REPAIR_MAINTENANCE_BUDGET {
            let Some(job) = self.retiring.front_mut() else {
                break;
            };
            if let Some(queued) = job.queue.pop_front() {
                self.runtime_bytes = self
                    .runtime_bytes
                    .saturating_sub(runtime::extension_bytes(&queued.media));
                self.queue_enqueued_time_sum = self
                    .queue_enqueued_time_sum
                    .saturating_sub(queued.enqueued_at.as_nanos());
                self.queued_packets = self.queued_packets.saturating_sub(1);
                self.queued_payload_bytes = self
                    .queued_payload_bytes
                    .saturating_sub(queued.payload_bytes);
                self.queued_transport_bytes = self
                    .queued_transport_bytes
                    .saturating_sub(queued.transport_estimate);
            } else if let Some((_, request)) = job.repairs.pop_first() {
                self.runtime_bytes = self
                    .runtime_bytes
                    .saturating_sub(runtime::REPAIR_OWNER_BYTES);
                self.release_repair_index(request);
            } else if let Some(packet) = (!self.senders.contains_key(&job.sender))
                .then(|| self.retained.get(&job.sender))
                .flatten()
                .and_then(|packets| packets.first_key_value())
                .map(|(_, packet)| packet)
            {
                let key = RetainedKey {
                    sender: job.sender,
                    index: packet.index,
                };
                self.remove_retained(key);
            } else {
                if let Some(job) = self.retiring.pop_front() {
                    self.runtime_bytes = self
                        .runtime_bytes
                        .saturating_sub(runtime::queue_bytes(&job.queue));
                    self.release_retirement(job.sender);
                }
            }
        }
        self.release_idle_retirement();
        self.refresh_pacer_queue(at);
    }

    pub(crate) fn has_issued_ssrc(&self, ssrc: u32) -> bool {
        self.issued_ssrcs.contains_key(&ssrc)
    }

    #[cfg(test)]
    pub(crate) fn test_retained_repair_pending(&self, ssrc: u32, sequence: u16) -> Option<bool> {
        let sender = self.primary_key(ssrc)?;
        let index = self.retained.get(&sender)?.get(&sequence)?.index;
        Some(
            self.requested_repair(RetainedKey { sender, index })
                .is_some(),
        )
    }

    #[cfg(test)]
    pub(crate) const fn test_runtime_bytes(&self) -> usize {
        self.runtime_bytes
    }

    #[cfg(all(test, feature = "interop"))]
    pub(crate) fn test_flight_peak(&self) -> u64 {
        self.controller.diagnostics().flight_peak
    }

    #[cfg(test)]
    pub(crate) fn test_handoff_accounting(&self) -> (u128, u64) {
        (self.controller.diagnostics().charged_bytes, self.next_twcc)
    }

    pub(crate) fn observe_bytes_in_flight(&mut self, bytes: u64) {
        self.controller.observe_bytes_in_flight(bytes);
    }

    pub(crate) fn update_controller(
        &mut self,
        at: Instant,
        path_change: Option<(u64, bool)>,
        feedback: &[FeedbackSample],
        feedback_hold: Duration,
        fresh_network_feedback: bool,
        bytes_in_flight: u64,
    ) -> Result<bool, UpdateError> {
        if let Some((epoch, available)) = path_change {
            self.active_path = Some(epoch);
            self.path_available = available;
            self.offer_window_started = at;
            self.offered_bytes = 0;
            self.offered_rate = 0;
        }
        let interval = at.saturating_duration_since(self.offer_window_started);
        if interval >= Duration::from_millis(200) {
            let micros = interval.as_micros().max(1);
            self.offered_rate =
                u64::try_from(u128::from(self.offered_bytes).saturating_mul(8_000_000) / micros)
                    .unwrap_or(u64::MAX);
            self.offered_bytes = 0;
            self.offer_window_started = at;
        }
        let desired = self.desired_bitrate();
        let now = at.saturating_duration_since(self.controller_origin);
        let output = self.controller.update(
            now,
            ControllerInput {
                path_epoch: self.active_path,
                path_available: self.path_available,
                feedback,
                feedback_hold,
                fresh_network_feedback,
                bytes_in_flight,
                paced_queue_bytes: self.queued_transport_bytes as u64,
                desired_media_rate: desired,
                ecn: EcnValidation::default(),
            },
        )?;
        self.advance_queue_time(at);
        self.queue_paused =
            !self.path_available || bytes_in_flight >= output.max_rtp_bytes_in_flight;
        self.rtp_bytes_in_flight = bytes_in_flight;
        self.envelope = Some(output);
        self.refresh_pacer_queue(at);
        self.update_estimate(output.target_media_payload_rate);
        Ok(output.application_limited)
    }

    pub(crate) fn filter_rtcp(&self, packet: &mut crate::rtcp::ParsedRtcp) {
        use crate::rtcp::{FeedbackReport, PacketForm};

        let reduced = packet.form == PacketForm::Reduced;
        let source = |ssrc| {
            self.issued_ssrcs
                .get(&ssrc)
                .and_then(|key| self.senders.get(key))
                .filter(|s| s.live() && (!reduced || s.reduced_size()))
        };
        let sender = |ssrc| source(ssrc).filter(|s| s.ssrc == ssrc);
        packet
            .repair
            .retain(|request| sender(request.media_ssrc).is_some_and(|s| s.facts.nack));
        packet.keyframes.retain(|request| {
            self.primary_key(request.media_ssrc)
                .and_then(|key| self.senders.get(&key))
                .is_some_and(|s| (!reduced || s.reduced_size()) && s.allows_refresh(request))
        });
        packet
            .receipts
            .retain(|receipt| sender(receipt.ssrc).is_some());
        packet
            .feedback
            .retain_mut(|feedback| match &mut feedback.report {
                FeedbackReport::Rfc8888 { reports, .. } => {
                    let mut blocks = std::mem::take(reports).into_vec();
                    blocks.retain(|report| source(report.ssrc).is_some());
                    *reports = blocks.into_boxed_slice();
                    !reports.is_empty()
                }
                // TWCC addresses the transport sequence space, not one encoding.
                FeedbackReport::Twcc { .. } => {
                    let mut live = self.senders.values().filter(|s| s.live()).peekable();
                    live.peek().is_some()
                        && (!reduced || self.bundle_reduced_size || live.all(Sender::reduced_size))
                }
            });
    }

    pub(crate) fn request_keyframe(&mut self, request: crate::rtcp::KeyframeRequest) {
        let Some(key) = self.primary_key(request.media_ssrc) else {
            return;
        };
        let Some(sender) = self
            .senders
            .get_mut(&key)
            .filter(|s| s.allows_refresh(&request))
        else {
            return;
        };
        if request.fir.is_none() && matches!(sender.refresh_window, RefreshWindow::Initial(_)) {
            sender
                .refresh
                .pli
                .get_or_insert(RefreshScope::Initial(request.received_at));
            if sender.active {
                self.keyframe_ready.insert(key);
            }
            return;
        }
        if let Some((requester, sequence)) = request.fir {
            if let Some(previous) = sender.fir_sequences.get_mut(&requester) {
                let distance = sequence.wrapping_sub(*previous);
                if distance == 0 || distance >= 128 {
                    return;
                }
                *previous = sequence;
            } else {
                // Preserve duplicate suppression for known requesters rather than evicting
                // their state when an authenticated peer supplies unbounded identities.
                let Some(total) = self
                    .runtime_bytes
                    .checked_add(runtime::FIR_BYTES)
                    .filter(|bytes| *bytes <= self.max_runtime_bytes)
                else {
                    return;
                };
                sender.fir_sequences.insert(requester, sequence);
                self.runtime_bytes = total;
            }
        }
        // A report can wait in the receive queue across a splice. Consume
        // its FIR sequence first so a retry cannot target the new chain.
        if let RefreshWindow::Entry(at) = sender.refresh_window
            && request.received_at < at
        {
            return;
        }
        let pending = if request.fir.is_some() {
            &mut sender.refresh.fir
        } else {
            &mut sender.refresh.pli
        };
        *pending = Some(match sender.media_scope {
            None => RefreshScope::Ssrc,
            Some(scope) => {
                let Some(primary) = sender.highest_sequence else {
                    return;
                };
                RefreshScope::Scoped(scope.installation(), primary)
            }
        });
        self.keyframe_ready.insert(key);
    }

    fn repair_live(&self, packet: &RetainedPacket) -> bool {
        packet.scope.is_none_or(|scope| {
            self.repair_scopes
                .get(&repair_scope(scope))
                .is_some_and(|r| !r.retired)
        })
    }

    pub(crate) fn request_repair(
        &mut self,
        at: Instant,
        media_ssrc: u32,
        sequence: u16,
    ) -> Option<RepairMiss> {
        let sender = self.primary_key(media_ssrc)?;
        let state = self
            .senders
            .get(&sender)
            .filter(|state| state.live() && state.facts.nack)?;
        let packet = self.retained.get(&sender)?.get(&sequence)?;
        let key = RetainedKey {
            sender,
            index: packet.index,
        };
        if at >= packet.expires
            || !self.repair_live(packet)
            || state.requested_repairs.contains_key(&key.index)
        {
            return None;
        }
        if packet.missing.is_some() {
            return Some(RepairMiss {
                key,
                scope: packet.scope?,
                expires: packet.expires,
            });
        }
        let id = self.next_repair_request?;
        // A repeat NACK may precede our RTT estimate. Retain one request while
        // it cools down instead of relying on the receiver to ask again.
        let rtt = self
            .envelope
            .map_or(Duration::from_millis(50), |envelope| envelope.smoothed_rtt);
        let eligible_at = packet
            .last_repair_at
            .and_then(|last| last.checked_add(rtt))
            .map_or(at, |due| due.max(at));
        if !self.reserve_repair_request(sender) {
            return None;
        }
        let request = RepairRequest { eligible_at, id };
        self.next_repair_request = id.checked_add(1);
        if let Some(state) = self.senders.get_mut(&sender) {
            state.requested_repairs.insert(key.index, request);
        }
        self.repair_requests.insert(request, key);
        None
    }

    pub(crate) fn restore_repair(
        &mut self,
        at: Instant,
        miss: RepairMiss,
        payload: &[u8],
    ) -> Option<()> {
        let key = miss.key;
        let ssrc = self
            .senders
            .get(&key.sender)
            .filter(|state| state.live() && state.facts.nack)?
            .ssrc;
        let retained = self.retained_packet(key)?;
        if !self.repair_live(retained)
            || retained.scope != Some(miss.scope)
            || retained.expires != miss.expires
            || at >= retained.expires
            || usize::from(retained.missing?.get()) != payload.len()
        {
            return None;
        }
        let wire = retained.transport_bytes;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(retained.packet.len().checked_add(payload.len())?)
            .ok()?;
        bytes.extend_from_slice(&retained.packet);
        bytes.extend_from_slice(payload);
        let charge = bytes.capacity().checked_sub(retained.packet.capacity())?;
        for _ in 0..REPAIR_MAINTENANCE_BUDGET {
            if wire
                <= self
                    .max_retransmission_bytes
                    .saturating_sub(self.retained_bytes)
            {
                break;
            }
            let (_, oldest) = *self.retained_expiry.first()?;
            self.release_payload(oldest);
        }
        let total = self.runtime_bytes.checked_add(charge)?;
        let funded = self.retained_bytes.checked_add(wire)?;
        if total > self.max_runtime_bytes || funded > self.max_retransmission_bytes {
            return None;
        }
        let sequence = wire_u16(key.index);
        let packet = self.retained.get_mut(&key.sender)?.get_mut(&sequence)?;
        packet.packet = bytes;
        packet.missing = None;
        self.runtime_bytes = total;
        self.retained_runtime_bytes = self.retained_runtime_bytes.saturating_add(charge);
        self.retained_bytes = funded;
        self.mapping_expiry.remove(&(miss.expires, key));
        self.retained_expiry.insert((miss.expires, key));
        self.request_repair(at, ssrc, sequence);
        self.requested_repair(key).map(|_| ())
    }

    pub(crate) fn observe_receipt(
        &mut self,
        arrival: Instant,
        receipt: crate::rtcp::ReportReceipt,
    ) {
        let Some(key) = self.primary_key(receipt.ssrc) else {
            return;
        };
        let Some(sender) = self.senders.get_mut(&key) else {
            return;
        };
        let sequence = receipt.highest_sequence;
        if sender.reported_sequence.is_some_and(|previous| {
            let advance = sequence.wrapping_sub(previous);
            advance == 0 || advance >= (1_u32 << 31)
        }) {
            return;
        }
        sender.reported_sequence = Some(sequence);
        sender.pending_report = Some((arrival, sequence));
        self.report_ready.insert(key);
    }

    pub(crate) fn poll_event(&mut self, at: Instant) -> Option<Event> {
        if let Some((_, scope, refused_continuation)) = self.primary_loss.take() {
            return Some(Event::ScopedPrimaryLost {
                scope,
                refused_continuation,
            });
        }
        if let Some(estimate) = self.estimate_changed.take() {
            return Some(Event::BandwidthEstimate(estimate));
        }
        if let Some(key) = self.keyframe_ready.pop_first() {
            let sender = self.senders.get_mut(&key)?;
            let (kind, target) = if let Some(pli) = sender.refresh.pli.take() {
                if sender.refresh.fir.is_some() {
                    self.keyframe_ready.insert(key);
                }
                (PictureRequest::Pli, pli)
            } else {
                (PictureRequest::Fir, sender.refresh.fir.take()?)
            };
            return Some(match target {
                RefreshScope::Initial(arrival)
                    if at.saturating_duration_since(arrival) >= Duration::from_secs(5)
                        || sender.highest_issued.is_some() =>
                {
                    return None;
                }
                RefreshScope::Initial(_) | RefreshScope::Ssrc => Event::KeyframeRequested {
                    ssrc: sender.ssrc,
                    kind,
                },
                RefreshScope::Scoped(scope, last_primary) => Event::ScopedKeyframeRequested {
                    scope,
                    last_primary,
                    kind,
                },
            });
        }
        let key = self.report_ready.pop_first()?;
        let sender = self.senders.get_mut(&key)?;
        let (arrival, sequence) = sender.pending_report.take()?;
        Some(Event::ReceiverReport(crate::ReceiverReport {
            mid: sender.facts.mid.as_ref().into(),
            ssrc: sender.ssrc,
            arrival,
            extended_highest_sequence: sequence,
        }))
    }

    pub(crate) fn abort(&mut self) {
        self.begin_shutdown();
        self.estimate_changed = None;
    }

    pub(crate) fn begin_shutdown(&mut self) {
        self.primary_loss = None;
        for sender in self.senders.values_mut() {
            for queued in sender.queue.drain(..) {
                self.runtime_bytes = self
                    .runtime_bytes
                    .saturating_sub(runtime::extension_bytes(&queued.media));
            }
            sender.queued_payload_bytes = 0;
            self.runtime_bytes = self.runtime_bytes.saturating_sub(
                sender
                    .requested_repairs
                    .len()
                    .saturating_mul(runtime::REPAIR_OWNER_BYTES),
            );
            sender.requested_repairs.clear();
        }
        self.queued_packets = 0;
        self.queued_payload_bytes = 0;
        self.queued_transport_bytes = 0;
        self.queue_enqueued_time_sum = 0;
        self.queue_paused = true;
        while let Some(job) = self.retiring.pop_front() {
            self.runtime_bytes = self
                .runtime_bytes
                .saturating_sub(runtime::queue_bytes(&job.queue));
            for queued in job.queue {
                self.runtime_bytes = self
                    .runtime_bytes
                    .saturating_sub(runtime::extension_bytes(&queued.media));
            }
            self.runtime_bytes = self.runtime_bytes.saturating_sub(
                job.repairs
                    .len()
                    .saturating_mul(runtime::REPAIR_OWNER_BYTES),
            );
            self.release_retirement(job.sender);
        }
        self.release_idle_retirement();
        self.eligible.clear();
        self.retained.clear();
        self.repair_scopes.clear();
        self.retained_expiry.clear();
        self.mapping_expiry.clear();
        self.retained_bytes = 0;
        self.runtime_bytes = self
            .runtime_bytes
            .saturating_sub(self.retained_runtime_bytes);
        self.retained_runtime_bytes = 0;
        self.runtime_bytes = self.runtime_bytes.saturating_sub(
            self.repair_requests
                .len()
                .saturating_mul(runtime::REPAIR_INDEX_BYTES),
        );
        self.repair_requests.clear();
        if let Some(PendingTransmit::Original { packet, .. }) = self.pending.take() {
            self.runtime_bytes = self.runtime_bytes.saturating_sub(packet.capacity());
        }
        self.runtime_bytes = self
            .runtime_bytes
            .saturating_sub(self.original_workspace.capacity());
        self.original_workspace = Vec::new();
    }

    pub(crate) fn stats(&self) -> (EgressStats, Vec<SenderStats>) {
        let senders = self
            .senders
            .values()
            .map(|sender| SenderStats {
                mid: sender.facts.mid.clone().into(),
                ssrc: sender.ssrc,
                queued_packets: sender.queue.len(),
                queued_payload_bytes: sender.queued_payload_bytes,
                transmitted_packets: sender.committed_packets,
                transmitted_payload_bytes: sender.committed_payload_bytes,
            })
            .collect();
        (
            EgressStats {
                queued_transport_bytes: self.queued_transport_bytes,
                bandwidth_estimate: self.bandwidth_estimate,
                pacing_bitrate: self
                    .envelope
                    .map_or(0, |envelope| envelope.pacing_transport_rate),
            },
            senders,
        )
    }

    fn begin_send(&mut self, at: Instant, bytes_in_flight: u64) -> bool {
        self.last_send_attempt = Some(at);
        let now = at.saturating_duration_since(self.controller_origin);
        if self.controller.ready(now, bytes_in_flight, 1) == Readiness::Ready {
            return true;
        }
        // Advancing debt can reopen the burst window at this very tick.
        // The attempted-send fence suppresses another wake at the same time.
        self.controller.process_idle(now);
        self.controller.ready(now, bytes_in_flight, 1) == Readiness::Ready
    }

    pub(crate) fn prepare_one(
        &mut self,
        at: Instant,
        bytes_in_flight: u64,
        transport: &mut Transport,
        allow_padding: bool,
        admission: &mut RtpAdmission<'_>,
    ) -> PrepareResult {
        if self.pending.is_some() {
            return PrepareResult::Fatal;
        }
        self.clean_retired(at);
        self.expire_repair(at);
        self.clean_repair_requests();
        if !transport.can_send_user_data() {
            return PrepareResult::Blocked;
        }
        if at >= self.next_rtcp
            && let Some(result) = self.prepare_rtcp(at, transport)
        {
            return result;
        }
        if !self.begin_send(at, bytes_in_flight) {
            return PrepareResult::Blocked;
        }
        if let Some(envelope) = self.envelope
            && bytes_in_flight >= envelope.max_rtp_bytes_in_flight
        {
            return PrepareResult::Blocked;
        }
        if let Some(result) = self.prepare_repair(at, bytes_in_flight, transport, admission) {
            return result;
        }

        let Some(sender_index) = self.scheduler.select(&self.eligible) else {
            return if allow_padding {
                self.prepare_padding(at, bytes_in_flight, transport, admission)
            } else {
                PrepareResult::Blocked
            };
        };
        let Some(sender) = self.senders.get_mut(&sender_index) else {
            return PrepareResult::Fatal;
        };
        let Some(queued) = sender.queue.front() else {
            return PrepareResult::Fatal;
        };
        if !queued.layout.matches_path(transport)
            || queued
                .scope
                .and_then(crate::MediaScope::expires)
                .is_some_and(|expires| at >= expires)
        {
            self.abandon_unit(sender_index, false);
            self.refresh_pacer_queue(at);
            return PrepareResult::Blocked;
        }
        let media = &queued.media;
        let sequence = wire_u16(media.sequence);
        let twcc = sender
            .facts
            .twcc_extension_id
            .map(|_| wire_u16(self.next_twcc));
        let extensions = write_media_extensions(sender, media);
        let mut packet = std::mem::take(&mut self.original_workspace);
        if !encode_rtp(
            sender,
            media.marker,
            sequence,
            media.timestamp,
            twcc,
            &media.payload,
            sender.facts.payload_type,
            sender.ssrc,
            false,
            &extensions,
            queued.layout.emit_mid,
            &mut packet,
        ) {
            self.recycle_original(packet);
            return PrepareResult::Fatal;
        }
        let timestamp = media.timestamp;
        let index = media.sequence;
        let classification = crate::TransmitKind::Original { ssrc: sender.ssrc };
        let twcc_extension_id = sender.facts.twcc_extension_id;
        if !self.fits_send_window(bytes_in_flight, packet.len()) {
            self.recycle_original(packet);
            return PrepareResult::Blocked;
        }
        match transport.send_rtp_with_info(
            &packet,
            index,
            classification,
            twcc_extension_id,
            admission,
        ) {
            Ok(()) => {
                // A refused handoff still consumes the protected index, but
                // cannot advance sender reports or authorize retransmission.
                let Some(sender) = self.senders.get_mut(&sender_index) else {
                    return PrepareResult::Fatal;
                };
                // A queued cold PLI cannot refer to this or any later primary.
                if matches!(sender.refresh_window, RefreshWindow::Initial(_)) {
                    sender.refresh_window = RefreshWindow::LiveAfter(at);
                }
                sender.highest_issued = sender.highest_issued.max(Some(index));
                self.pending = Some(PendingTransmit::Original {
                    sender: sender_index,
                    sequence,
                    timestamp,
                    twcc,
                    packet,
                });
                PrepareResult::Prepared
            }
            Err(TransportError::QueueFull | TransportError::Protocol) => {
                self.recycle_original(packet);
                PrepareResult::Blocked
            }
            Err(_) => {
                self.recycle_original(packet);
                PrepareResult::Fatal
            }
        }
    }

    pub(crate) fn pending_scope(&self) -> Option<crate::MediaScope> {
        match self.pending.as_ref()? {
            PendingTransmit::Original { sender, .. } => {
                self.senders.get(sender)?.queue.front()?.scope
            }
            PendingTransmit::Repair {
                sender,
                original_index,
                ..
            } => {
                self.retained_packet(RetainedKey {
                    sender: *sender,
                    index: *original_index,
                })?
                .scope
            }
            PendingTransmit::Control { sender, .. } | PendingTransmit::Padding { sender, .. } => {
                self.senders
                    .get(sender)?
                    .media_scope
                    .map(crate::MediaScope::installation)
            }
        }
    }

    pub(crate) fn preflight_commit(&self, prepared: &PreparedTransmit) -> bool {
        if prepared.kind == DatagramKind::Rtp
            && self.controller.ready(
                self.last_send_attempt
                    .unwrap_or(self.controller_origin)
                    .saturating_duration_since(self.controller_origin),
                self.rtp_bytes_in_flight,
                prepared.wire_len,
            ) != Readiness::Ready
        {
            return false;
        }
        let sender = match &self.pending {
            Some(
                PendingTransmit::Original { sender, .. }
                | PendingTransmit::Repair { sender, .. }
                | PendingTransmit::Padding { sender, .. },
            ) => sender,
            Some(PendingTransmit::Control { .. }) => {
                return prepared.kind == DatagramKind::Rtcp && prepared.rtp.is_none();
            }
            None => return prepared.rtp.is_none(),
        };
        let Some(state) = self.senders.get(sender) else {
            return false;
        };
        let expected = match &self.pending {
            Some(PendingTransmit::Original { sequence, twcc, .. }) => PreparedRtpIdentity {
                ssrc: state.ssrc,
                sequence: *sequence,
                index: state
                    .queue
                    .front()
                    .map_or(0, |queued| queued.media.sequence),
                twcc_sequence: *twcc,
                service: RtpService::Original,
            },
            Some(PendingTransmit::Repair { sequence, twcc, .. }) => PreparedRtpIdentity {
                ssrc: state.rtx_ssrc,
                sequence: *sequence,
                index: state.next_rtx_sequence,
                twcc_sequence: *twcc,
                service: RtpService::Repair,
            },
            Some(PendingTransmit::Padding {
                ssrc,
                sequence,
                twcc,
                ..
            }) => PreparedRtpIdentity {
                ssrc: *ssrc,
                sequence: *sequence,
                index: state.next_rtx_sequence,
                twcc_sequence: *twcc,
                service: RtpService::Padding,
            },
            _ => return false,
        };
        prepared.rtp == Some(expected)
    }

    pub(crate) fn commit_wire(
        &mut self,
        at: Instant,
        prepared: &PreparedTransmit,
        post_send_flight: u64,
    ) {
        if let Some(rtp) = prepared.rtp {
            self.controller.commit_send(
                at.saturating_duration_since(self.controller_origin),
                prepared.wire_len,
                post_send_flight,
                rtp.service == RtpService::Padding,
            );
            self.rtp_bytes_in_flight = post_send_flight;
            if rtp.twcc_sequence.is_some() {
                self.next_twcc = self.next_twcc.saturating_add(1);
            }
        }
    }

    pub(crate) fn commit(
        &mut self,
        at: Instant,
        prepared: &PreparedTransmit,
        post_send_flight: u64,
    ) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        self.commit_wire(at, prepared, post_send_flight);
        match pending {
            PendingTransmit::Original {
                sender,
                timestamp,
                packet,
                ..
            } => {
                let Some(queued) = self.pop_head(sender) else {
                    self.recycle_original(packet);
                    return;
                };
                let Some(state) = self.senders.get_mut(&sender) else {
                    self.recycle_original(packet);
                    return;
                };
                if state.active && queued.clock.is_some() {
                    self.rtcp_senders.insert(sender);
                } else {
                    self.rtcp_senders.remove(&sender);
                }
                if state.active
                    && state.scope_retired
                    && state.facts.retransmission_payload_type.is_some()
                {
                    self.padding_senders.insert(sender);
                }
                if queued.boundary == UnitBoundary::Start(BatchStart::DecoderEntry) {
                    state.refresh_window = RefreshWindow::Entry(at);
                }
                state.scope_retired = false;
                state.media_scope = queued.scope;
                state.canonical_offset = queued.clock.map(|clock| clock.canonical_offset);
                state.latest_rtp = Some(queued.clock.map_or_else(
                    || u64::from(queued.media.timestamp),
                    |clock| clock.timestamp,
                ));
                state.highest_sequence = Some(
                    state
                        .highest_sequence
                        .map_or(queued.media.sequence, |previous| {
                            previous.max(queued.media.sequence)
                        }),
                );
                state.committed_packets = state.committed_packets.saturating_add(1);
                state.committed_payload_bytes = state
                    .committed_payload_bytes
                    .saturating_add(queued.payload_bytes as u64);
                self.finish_original(
                    sender,
                    queued.media.sequence,
                    timestamp,
                    packet,
                    at,
                    prepared.wire_len,
                    queued.layout,
                );
                self.finish_paused_primary(sender);
            }
            PendingTransmit::Repair {
                sender,
                request,
                original_index,
                ..
            } => {
                let Some(state) = self.senders.get_mut(&sender) else {
                    return;
                };
                state.next_rtx_sequence = state.next_rtx_sequence.saturating_add(1);
                if let Some(retained) = self
                    .retained
                    .get_mut(&sender)
                    .and_then(|packets| packets.get_mut(&wire_u16(original_index)))
                    .filter(|packet| packet.index == original_index)
                {
                    retained.last_repair_at = Some(at);
                }
                self.finish_repair_request(
                    request,
                    RetainedKey {
                        sender,
                        index: original_index,
                    },
                );
            }
            PendingTransmit::Control { sender, timestamp } => {
                if let Some(state) = self.senders.get_mut(&sender) {
                    state.highest_sender_report = Some(
                        state
                            .highest_sender_report
                            .map_or(timestamp, |previous| previous.max(timestamp)),
                    );
                }
                self.advance_reports(at, sender);
            }
            PendingTransmit::Padding { sender, ssrc, .. } => {
                let Some(state) = self.senders.get_mut(&sender) else {
                    return;
                };
                debug_assert_eq!(ssrc, state.rtx_ssrc);
                state.next_rtx_sequence = state.next_rtx_sequence.saturating_add(1);
            }
        }
        self.refresh_pacer_queue(at);
    }

    /// Drop a protected datagram refused by the final handoff. Protection
    /// already consumed its index; no sender, pacing or repair credit follows.
    pub(crate) fn reject_protected(&mut self, at: Instant, refused: bool) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        // No peer can acknowledge a definitively unsent TWCC position. Unlike
        // SRTP indexes, TWCC advances only on a committed transport send.
        match pending {
            PendingTransmit::Original { sender, packet, .. } => {
                self.abandon_unit(sender, refused);
                self.recycle_original(packet);
                self.finish_paused_primary(sender);
            }
            PendingTransmit::Repair {
                sender,
                request,
                original_index,
                ..
            } => {
                self.consume_repair_index(sender);
                self.finish_repair_request(
                    request,
                    RetainedKey {
                        sender,
                        index: original_index,
                    },
                );
            }
            PendingTransmit::Padding { sender, .. } => self.consume_repair_index(sender),
            PendingTransmit::Control { sender, .. } => self.advance_reports(at, sender),
        }
        self.refresh_pacer_queue(at);
    }

    fn consume_repair_index(&mut self, sender: u64) {
        if let Some(state) = self.senders.get_mut(&sender) {
            state.next_rtx_sequence = state.next_rtx_sequence.saturating_add(1);
        }
    }

    pub(crate) fn maintenance_deadline(&self, at: Instant) -> Option<Instant> {
        [
            (!self.retiring.is_empty()
                || !self.keyframe_ready.is_empty()
                || !self.report_ready.is_empty())
            .then_some(at),
            self.first_expiry().map(|(expires, _)| expires),
            self.repair_requests
                .first_key_value()
                .filter(|(request, key)| self.requested_packet(**request, **key).is_none())
                .map(|_| at),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(crate) fn next_deadline(&self, at: Instant) -> Option<Instant> {
        let queue_idle = self.queued_packets == 0 && self.repair_requests.is_empty();
        let candidate = self
            .next_packet_transport_bytes(at)
            .map(|bytes| (self.rtp_bytes_in_flight, bytes));
        let padding = queue_idle
            .then(|| self.padding_transport_bytes())
            .flatten()
            .map(|bytes| (self.rtp_bytes_in_flight, bytes));
        [
            self.maintenance_deadline(at),
            self.repair_requests
                .first_key_value()
                .map(|(request, _)| request.eligible_at)
                .filter(|due| *due > at),
            (self.scheduler.deferred()
                && !self.eligible.is_empty()
                && candidate.is_some_and(|(flight, bytes)| {
                    self.controller.ready(
                        at.saturating_duration_since(self.controller_origin),
                        flight,
                        bytes,
                    ) == Readiness::Ready
                })
                && self
                    .envelope
                    .is_some_and(|e| self.rtp_bytes_in_flight < e.max_rtp_bytes_in_flight))
            .then_some(at),
            self.controller
                .next_deadline(
                    at.saturating_duration_since(self.controller_origin),
                    candidate,
                    padding,
                )
                .and_then(|deadline| self.controller_origin.checked_add(deadline))
                .filter(|deadline| self.send_deadline_unattempted(*deadline)),
            (!self.rtcp_senders.is_empty()).then_some(self.next_rtcp),
            self.controller
                .next_deadline(
                    at.saturating_duration_since(self.controller_origin),
                    None,
                    None,
                )
                .and_then(|deadline| self.controller_origin.checked_add(deadline)),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn next_packet_transport_bytes(&self, at: Instant) -> Option<usize> {
        if let Some((&request, &key)) = self
            .repair_requests
            .first_key_value()
            .filter(|(request, _)| request.eligible_at <= at)
        {
            let retained = self.requested_packet(request, key)?;
            let sender = self.senders.get(&key.sender)?;
            let original = RtpPacket::parse(&retained.packet).ok()?;
            let forwarded = original
                .extensions()
                .into_iter()
                .flatten()
                .filter(|extension| retains_repair_extension(sender, extension.id()))
                .map(|extension| (extension.id(), extension.value().len()));
            let layout = layout::Header::sender(sender, true, retained.layout.emit_mid).layout(
                original.payload().len().checked_add(size_of::<u16>())?,
                forwarded,
            )?;
            return layout.wire_bytes().checked_add(RTP_TRANSPORT_ALLOWANCE);
        }
        let sender = self
            .senders
            .get(&self.scheduler.candidate(&self.eligible)?)?;
        let queued = sender.queue.front()?;
        layout::original(sender, &queued.media, queued.layout.emit_mid)?
            .wire_bytes()
            .checked_add(RTP_TRANSPORT_ALLOWANCE)
    }

    fn padding_transport_bytes(&self) -> Option<usize> {
        let sender = self.senders.get(&self.padding_candidate()?)?;
        let (header, count) = padding_layout(sender, self.controller.padding_request_bytes())?;
        header
            .checked_add(usize::from(count))?
            .checked_add(RTP_TRANSPORT_ALLOWANCE)
    }

    fn send_deadline_unattempted(&self, deadline: Instant) -> bool {
        // Once attempted, sending needs new input or a future pacing deadline, not a spin.
        self.last_send_attempt
            .is_none_or(|attempt| deadline > attempt)
    }

    #[cfg(all(test, feature = "interop"))]
    pub(crate) fn observed_offer(&self) -> (u64, bool) {
        (
            self.offered_rate,
            self.envelope
                .is_some_and(|envelope| envelope.application_limited),
        )
    }

    #[cfg(all(test, feature = "interop"))]
    pub(crate) fn test_has_repair_senders(&self) -> bool {
        self.senders
            .values()
            .any(|sender| sender.facts.retransmission_payload_type.is_some())
    }

    #[cfg(all(test, feature = "interop"))]
    pub(crate) fn test_envelope(&self) -> Option<SafeRtpEnvelope> {
        self.envelope
    }

    #[cfg(all(test, feature = "interop"))]
    pub(crate) fn test_pacing_profile(&self) -> (u64, u64) {
        (
            self.envelope
                .map_or(0, |envelope| envelope.pacing_transport_rate),
            self.active_path.unwrap_or(0),
        )
    }

    #[cfg(all(test, feature = "interop"))]
    pub(crate) fn test_startup_probe_rate(&self) -> Option<u64> {
        self.envelope
            .filter(|envelope| envelope.padding_transport_rate > 0)
            .map(|envelope| envelope.pacing_transport_rate)
    }

    #[cfg(test)]
    pub(crate) fn test_initial_probe_started_at(&self) -> Option<Instant> {
        self.controller
            .diagnostics()
            .initial_probe_started
            .and_then(|started| self.controller_origin.checked_add(started))
    }

    fn abandon_unit(&mut self, sender: u64, refused: bool) {
        if let Some(head) = self.pop_head(sender)
            && let Some(scope) = head.scope
        {
            let continuation = (refused && head.boundary == UnitBoundary::Continuation)
                .then_some(head.media.sequence);
            self.primary_loss = Some((sender, scope, continuation));
        }
        while self
            .senders
            .get(&sender)
            .and_then(|state| state.queue.front())
            .is_some_and(|q| q.boundary == UnitBoundary::Continuation)
        {
            self.pop_head(sender);
        }
    }

    fn pop_head(&mut self, sender: u64) -> Option<QueuedMedia> {
        let state = self.senders.get_mut(&sender)?;
        let queued = state.queue.pop_front()?;
        if let Some(next) = state.queue.front() {
            self.eligible.insert(sender, next.transport_estimate);
        } else {
            self.eligible.remove(&sender);
        }
        state.queued_payload_bytes = state
            .queued_payload_bytes
            .saturating_sub(queued.payload_bytes);
        Self::debit_queue(
            &queued,
            &mut self.runtime_bytes,
            &mut self.queue_enqueued_time_sum,
            &mut self.queued_packets,
            &mut self.queued_payload_bytes,
            &mut self.queued_transport_bytes,
        );
        Some(queued)
    }

    fn debit_queue(
        queued: &QueuedMedia,
        runtime_bytes: &mut usize,
        queue_enqueued_time_sum: &mut u128,
        queued_packets: &mut usize,
        queued_payload_bytes: &mut usize,
        queued_transport_bytes: &mut usize,
    ) {
        *runtime_bytes = runtime_bytes.saturating_sub(runtime::extension_bytes(&queued.media));
        *queue_enqueued_time_sum =
            queue_enqueued_time_sum.saturating_sub(queued.enqueued_at.as_nanos());
        *queued_packets = queued_packets.saturating_sub(1);
        *queued_payload_bytes = queued_payload_bytes.saturating_sub(queued.payload_bytes);
        *queued_transport_bytes = queued_transport_bytes.saturating_sub(queued.transport_estimate);
    }

    fn desired_bitrate(&self) -> u64 {
        self.desired_bitrate
    }

    fn queue_time_at(&self, at: Instant) -> Duration {
        self.queue_active_time.saturating_add(if self.queue_paused {
            Duration::ZERO
        } else {
            at.saturating_duration_since(self.queue_time_updated_at)
        })
    }

    fn advance_queue_time(&mut self, at: Instant) {
        self.queue_active_time = self.queue_time_at(at);
        self.queue_time_updated_at = self.queue_time_updated_at.max(at);
    }

    fn refresh_pacer_queue(&mut self, at: Instant) {
        self.advance_queue_time(at);
        let age_sum = self
            .queue_active_time
            .as_nanos()
            .saturating_mul(self.queued_packets as u128)
            .saturating_sub(self.queue_enqueued_time_sum);
        let average = age_sum
            .checked_div(self.queued_packets as u128)
            .unwrap_or_default();
        self.controller.update_queue(
            self.queued_transport_bytes as u64,
            Duration::from_nanos(u64::try_from(average).unwrap_or(u64::MAX)),
        );
        if let Some(envelope) = &mut self.envelope {
            envelope.pacing_transport_rate = self.controller.snapshot().pacing_transport_rate;
        }
    }

    fn update_estimate(&mut self, budget: u64) {
        if budget != self.bandwidth_estimate {
            self.bandwidth_estimate = budget;
            self.estimate_changed = Some(MediaPayloadBitrate::from_bps(budget));
        }
    }

    fn retained_packet(&self, key: RetainedKey) -> Option<&RetainedPacket> {
        self.retained
            .get(&key.sender)
            .and_then(|packets| packets.get(&wire_u16(key.index)))
            .filter(|packet| packet.index == key.index)
    }

    fn first_expiry(&self) -> Option<(Instant, RetainedKey)> {
        self.retained_expiry
            .first()
            .into_iter()
            .chain(self.mapping_expiry.first())
            .min()
            .copied()
    }

    fn release_payload(&mut self, key: RetainedKey) {
        let Some(packet) = self
            .retained
            .get_mut(&key.sender)
            .and_then(|packets| packets.get_mut(&wire_u16(key.index)))
            .filter(|packet| packet.index == key.index)
        else {
            return;
        };
        if packet
            .scope
            .and_then(crate::MediaScope::source_position)
            .is_none()
        {
            self.remove_retained(key);
            return;
        }
        // Preserve the exact projected marker, DD and capture extensions.
        // A later response supplies payload only, never a fresh projection.
        let Some((header, length)) = RtpPacket::parse(&packet.packet).ok().and_then(|rtp| {
            let payload = rtp.payload_range();
            if payload.end != packet.packet.len() {
                return None;
            }
            let length = std::num::NonZeroU16::new(u16::try_from(payload.len()).ok()?)?;
            Some((packet.packet.get(..payload.start)?.to_vec(), length))
        }) else {
            self.remove_retained(key);
            return;
        };
        let released = packet.packet.capacity().saturating_sub(header.capacity());
        packet.packet = header;
        packet.missing = Some(length);
        let wire = packet.transport_bytes;
        self.retained_expiry.remove(&(packet.expires, key));
        self.mapping_expiry.insert((packet.expires, key));
        self.release_retained_charge(key, released, wire);
    }

    fn remove_retained(&mut self, key: RetainedKey) {
        if self.retained_packet(key).is_none() {
            return;
        }
        let Some(packets) = self.retained.get_mut(&key.sender) else {
            return;
        };
        let Some(packet) = packets.remove(&wire_u16(key.index)) else {
            return;
        };
        let mut released = packet
            .packet
            .capacity()
            .saturating_add(runtime::RETAINED_PACKET_BYTES)
            .saturating_add(runtime::RETAINED_EXPIRY_BYTES);
        if packets.is_empty() {
            self.retained.remove(&key.sender);
            released = released.saturating_add(runtime::RETAINED_GROUP_BYTES);
        }
        if let Some(scope) = packet.scope.map(repair_scope)
            && let Some(retention) = self.repair_scopes.get_mut(&scope)
        {
            retention.packets = retention.packets.strict_sub(1);
            if retention.packets == 0 {
                self.repair_scopes.remove(&scope);
                released = released.strict_add(runtime::REPAIR_SCOPE_BYTES);
            }
        }
        let wire = if packet.missing.is_some() {
            self.mapping_expiry.remove(&(packet.expires, key));
            0
        } else {
            self.retained_expiry.remove(&(packet.expires, key));
            packet.transport_bytes
        };
        self.release_retained_charge(key, released, wire);
    }

    fn release_retained_charge(&mut self, key: RetainedKey, released: usize, wire: usize) {
        self.runtime_bytes = self.runtime_bytes.saturating_sub(released);
        self.retained_runtime_bytes = self.retained_runtime_bytes.saturating_sub(released);
        self.retained_bytes = self.retained_bytes.saturating_sub(wire);
        if let Some(request) = self.requested_repair(key) {
            self.finish_repair_request(request, key);
        }
    }

    fn requested_repair(&self, key: RetainedKey) -> Option<RepairRequest> {
        self.senders
            .get(&key.sender)?
            .requested_repairs
            .get(&key.index)
            .copied()
    }

    fn finish_repair_request(&mut self, request: RepairRequest, key: RetainedKey) {
        self.release_repair_index(request);
        if self.requested_repair(key) == Some(request)
            && let Some(state) = self.senders.get_mut(&key.sender)
            && state.requested_repairs.remove(&key.index).is_some()
        {
            self.runtime_bytes = self
                .runtime_bytes
                .saturating_sub(runtime::REPAIR_OWNER_BYTES);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_original(
        &mut self,
        sender: u64,
        index: u64,
        timestamp: u32,
        mut packet: Vec<u8>,
        at: Instant,
        wire_len: usize,
        layout: MediaLayout,
    ) {
        if !self.try_retain_original(
            sender,
            index,
            timestamp,
            &mut packet,
            at,
            wire_len,
            true,
            layout,
        ) {
            self.recycle_original(packet);
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn retain_original(
        &mut self,
        sender: u64,
        index: u64,
        timestamp: u32,
        mut packet: Vec<u8>,
        at: Instant,
        wire_len: usize,
    ) {
        self.try_retain_original(
            sender,
            index,
            timestamp,
            &mut packet,
            at,
            wire_len,
            false,
            MediaLayout::STANDARD,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn try_retain_original(
        &mut self,
        sender: u64,
        index: u64,
        timestamp: u32,
        packet: &mut Vec<u8>,
        at: Instant,
        wire_len: usize,
        working: bool,
        layout: MediaLayout,
    ) -> bool {
        let Some(state) = self
            .senders
            .get(&sender)
            .filter(|s| s.facts.retransmission_payload_type.is_some())
        else {
            return false;
        };
        if wire_len > self.max_retransmission_bytes || RtpPacket::parse(packet).is_err() {
            return false;
        }
        let Some(limit) = at.checked_add(Duration::from_secs(3)) else {
            return false;
        };
        let scope = state.media_scope;
        let expires = scope
            .and_then(crate::MediaScope::expires)
            .map_or(limit, |deadline| deadline.min(limit));
        if expires <= at {
            return false;
        }
        let Some(entry_bytes) = runtime::retained_entry_bytes(packet.capacity()) else {
            return false;
        };
        if entry_bytes
            .checked_add(runtime::RETAINED_GROUP_BYTES)
            .is_none_or(|bytes| bytes > self.max_runtime_bytes)
        {
            return false;
        }
        let credit = if working { packet.capacity() } else { 0 };
        let replacement_min = if working && self.original_workspace.capacity() == 0 {
            packet.capacity()
        } else {
            0
        };
        let sequence = wire_u16(index);
        if let Some(previous) = self
            .retained
            .get(&sender)
            .and_then(|packets| packets.get(&sequence))
        {
            if previous.index >= index {
                return false;
            }
            let previous = RetainedKey {
                sender,
                index: previous.index,
            };
            self.remove_retained(previous);
        }
        let mut replacement = None;
        let mut reservation = None;
        for evictions in 0..=REPAIR_MAINTENANCE_BUDGET {
            let mut charge = entry_bytes;
            if let Some(key) = scope.map(repair_scope) {
                match self.repair_scopes.get(&key) {
                    Some(r) if r.retired => return false,
                    Some(_) => {}
                    None => charge = charge.saturating_add(runtime::REPAIR_SCOPE_BYTES),
                }
            }
            let Some(charge) = charge.checked_add(if self.retained.contains_key(&sender) {
                0
            } else {
                runtime::RETAINED_GROUP_BYTES
            }) else {
                return false;
            };
            let replacement_bytes = replacement.as_ref().map_or(replacement_min, Vec::capacity);
            let projected = self
                .runtime_bytes
                .checked_sub(credit)
                .and_then(|bytes| bytes.checked_add(charge))
                .and_then(|bytes| bytes.checked_add(replacement_bytes));
            let funded = projected.is_some_and(|bytes| bytes <= self.max_runtime_bytes);
            if funded
                && wire_len
                    <= self
                        .max_retransmission_bytes
                        .saturating_sub(self.retained_bytes)
            {
                if replacement_min > 0 && replacement.is_none() {
                    let mut buffer = Vec::new();
                    if buffer.try_reserve_exact(replacement_min).is_err() {
                        return false;
                    }
                    replacement = Some(buffer);
                }
                let replacement_bytes = replacement.as_ref().map_or(0, Vec::capacity);
                if let Some(total) = self
                    .runtime_bytes
                    .checked_sub(credit)
                    .and_then(|bytes| bytes.checked_add(charge))
                    .and_then(|bytes| bytes.checked_add(replacement_bytes))
                    .filter(|bytes| *bytes <= self.max_runtime_bytes)
                {
                    reservation = Some((total, charge));
                    break;
                }
            }
            if evictions == REPAIR_MAINTENANCE_BUDGET {
                return false;
            }
            if !funded {
                let Some((_, oldest)) = self.first_expiry() else {
                    return false;
                };
                self.remove_retained(oldest);
            } else if let Some(&(_, oldest)) = self.retained_expiry.first() {
                self.release_payload(oldest);
            } else {
                return false;
            }
        }
        let Some((total, charge)) = reservation else {
            return false;
        };
        if let Some(buffer) = replacement {
            self.original_workspace = buffer;
        }
        let key = RetainedKey { sender, index };
        if let Some(key) = scope.map(repair_scope) {
            let retention = self.repair_scopes.entry(key).or_default();
            retention.packets = retention.packets.strict_add(1);
        }
        self.retained.entry(sender).or_default().insert(
            sequence,
            RetainedPacket {
                missing: None,
                index,
                scope,
                layout,
                timestamp,
                packet: std::mem::take(packet),
                expires,
                last_repair_at: None,
                transport_bytes: wire_len,
            },
        );
        self.retained_expiry.insert((expires, key));
        self.retained_bytes = self.retained_bytes.saturating_add(wire_len);
        self.runtime_bytes = total;
        self.retained_runtime_bytes = self.retained_runtime_bytes.saturating_add(charge);
        true
    }

    fn expire_repair(&mut self, now: Instant) {
        // The remaining due expiry is a ready deadline, not an unbounded pump walk.
        for _ in 0..REPAIR_MAINTENANCE_BUDGET {
            let Some((expires, key)) = self.first_expiry() else {
                break;
            };
            if now < expires {
                break;
            }
            self.remove_retained(key);
        }
    }

    fn requested_packet(
        &self,
        request: RepairRequest,
        key: RetainedKey,
    ) -> Option<&RetainedPacket> {
        if self.requested_repair(key) != Some(request) {
            return None;
        }
        self.retained_packet(key)
            .filter(|packet| self.repair_live(packet))
    }

    fn clean_repair_requests(&mut self) {
        for _ in 0..REPAIR_MAINTENANCE_BUDGET {
            let Some((&request, &key)) = self.repair_requests.first_key_value() else {
                break;
            };
            if self.requested_packet(request, key).is_some() {
                break;
            }
            self.finish_repair_request(request, key);
        }
    }

    fn prepare_repair(
        &mut self,
        at: Instant,
        bytes_in_flight: u64,
        transport: &mut Transport,
        admission: &mut RtpAdmission<'_>,
    ) -> Option<PrepareResult> {
        let (&request, &key) = self.repair_requests.first_key_value()?;
        if request.eligible_at > at {
            return None;
        }
        let Some(retained) = self.requested_packet(request, key) else {
            // Bounded cleanup has more work. Do not stall fresh media.
            return None;
        };
        if !retained.layout.matches_path(transport) {
            self.remove_retained(key);
            return None;
        }
        if at >= retained.expires {
            self.finish_repair_request(request, key);
            return Some(PrepareResult::Blocked);
        }
        let sender_index = key.sender;
        let Some(sender) = self.senders.get(&sender_index) else {
            self.finish_repair_request(request, key);
            return None;
        };
        if !sender.active || sender.scope_retired {
            self.finish_repair_request(request, key);
            return None;
        }
        let sequence = wire_u16(sender.next_rtx_sequence);
        let twcc = sender
            .facts
            .twcc_extension_id
            .map(|_| wire_u16(self.next_twcc));
        let packet = encode_repair(sender, retained, sequence, twcc)?;
        if !self.fits_send_window(bytes_in_flight, packet.len()) {
            return Some(PrepareResult::Blocked);
        }
        let result = match transport.send_rtp_with_info(
            &packet,
            sender.next_rtx_sequence,
            crate::TransmitKind::Repair {
                ssrc: sender.rtx_ssrc,
            },
            sender.facts.twcc_extension_id,
            admission,
        ) {
            Ok(()) => {
                self.pending = Some(PendingTransmit::Repair {
                    sender: sender_index,
                    request,
                    original_index: key.index,
                    sequence,
                    twcc,
                });
                PrepareResult::Prepared
            }
            Err(TransportError::QueueFull | TransportError::Protocol) => PrepareResult::Blocked,
            Err(_) => PrepareResult::Fatal,
        };
        Some(result)
    }

    pub(crate) fn sender_report_due(&self, at: Instant) -> bool {
        at >= self.next_rtcp && !self.rtcp_senders.is_empty()
    }

    pub(crate) fn set_sender_report_time(
        &mut self,
        at: Instant,
        time: Option<crate::SenderReportTime>,
    ) {
        self.sender_report_time = Some((at, time));
    }

    fn advance_reports(&mut self, at: Instant, sender: u64) {
        if let Some((_, last)) = self.rtcp_round
            && sender < last
        {
            self.rtcp_round = Some((sender + 1, last));
        } else {
            self.rtcp_round = None;
            self.next_rtcp = at.checked_add(Duration::from_secs(1)).unwrap_or(at);
        }
    }

    fn prepare_rtcp(&mut self, at: Instant, transport: &mut Transport) -> Option<PrepareResult> {
        // One sender per poll, one round per interval. Newly allocated sender
        // keys cannot extend a round while its writer is blocked.
        let &mut (first, last) = self
            .rtcp_round
            .get_or_insert((0, *self.rtcp_senders.last()?));
        let Some(&sender_index) = self.rtcp_senders.range(first..=last).next() else {
            self.advance_reports(at, last);
            return None;
        };
        let sender = self.senders.get(&sender_index)?;
        let projected = match self.sender_report_time {
            Some((observed, Some(time))) if observed == at => canonical_report(sender, time),
            _ => None,
        };
        let Some((timestamp, packet)) = projected else {
            self.advance_reports(at, sender_index);
            return None;
        };
        match transport.send_rtcp(&packet) {
            Ok(()) => {
                self.pending = Some(PendingTransmit::Control {
                    sender: sender_index,
                    timestamp,
                });
                Some(PrepareResult::Prepared)
            }
            Err(TransportError::QueueFull | TransportError::Protocol) => {
                Some(PrepareResult::Blocked)
            }
            Err(_) => Some(PrepareResult::Fatal),
        }
    }

    fn fits_send_window(&self, bytes_in_flight: u64, packet_len: usize) -> bool {
        self.envelope.is_some_and(|envelope| {
            u128::from(bytes_in_flight) + packet_len as u128 + RTP_TRANSPORT_ALLOWANCE as u128
                <= u128::from(envelope.max_rtp_bytes_in_flight)
        })
    }

    fn padding_candidate(&self) -> Option<u64> {
        (self.desired_bitrate > 0)
            .then(|| self.padding_senders.first().copied())
            .flatten()
    }

    fn prepare_padding(
        &mut self,
        at: Instant,
        bytes_in_flight: u64,
        transport: &mut Transport,
        admission: &mut RtpAdmission<'_>,
    ) -> PrepareResult {
        if !self.path_available || self.queued_packets != 0 || !self.repair_requests.is_empty() {
            return PrepareResult::Blocked;
        }
        let Some(sender_index) = self.padding_candidate() else {
            self.controller
                .process_idle(at.saturating_duration_since(self.controller_origin));
            return PrepareResult::Blocked;
        };
        let Some(requested) = self
            .controller
            .prepare_padding(at.saturating_duration_since(self.controller_origin))
        else {
            return PrepareResult::Blocked;
        };
        let Some(sender) = self.senders.get(&sender_index) else {
            return PrepareResult::Blocked;
        };
        let (sequence, payload_type, ssrc) = padding_source(sender);
        let twcc = sender
            .facts
            .twcc_extension_id
            .map(|_| wire_u16(self.next_twcc));
        let timestamp = sender.latest_rtp.map_or(0, wire_u32);
        let Some((_, count)) = padding_layout(sender, requested) else {
            self.controller.padding_unavailable();
            return PrepareResult::Fatal;
        };
        let mut padding = [0; u8::MAX as usize];
        let Some(bytes) = padding.get_mut(..usize::from(count)) else {
            return PrepareResult::Fatal;
        };
        if let Some(last) = bytes.last_mut() {
            *last = count;
        }
        let Some(packet) = build_rtp(
            sender,
            false,
            sequence,
            timestamp,
            twcc,
            bytes,
            payload_type,
            ssrc,
            true,
            &[],
            true,
        ) else {
            self.controller.padding_unavailable();
            return PrepareResult::Fatal;
        };
        if !self.fits_send_window(bytes_in_flight, packet.len()) {
            return PrepareResult::Blocked;
        }
        match transport.send_rtp_with_info(
            &packet,
            sender.next_rtx_sequence,
            crate::TransmitKind::Padding {
                ssrc: sender.rtx_ssrc,
            },
            sender.facts.twcc_extension_id,
            admission,
        ) {
            Ok(()) => {
                self.pending = Some(PendingTransmit::Padding {
                    sender: sender_index,
                    ssrc,
                    sequence,
                    twcc,
                });
                PrepareResult::Prepared
            }
            Err(TransportError::QueueFull | TransportError::Protocol) => PrepareResult::Blocked,
            Err(_) => PrepareResult::Fatal,
        }
    }
}

fn padding_source(sender: &Sender) -> (u16, u8, u32) {
    (
        wire_u16(sender.next_rtx_sequence),
        sender.facts.retransmission_payload_type.unwrap_or_default(),
        sender.rtx_ssrc,
    )
}

fn padding_layout(sender: &Sender, requested: usize) -> Option<(usize, u8)> {
    let header = layout::Header::sender(sender, true, true)
        .layout(0, std::iter::empty())?
        .wire_bytes();
    let count = requested
        .saturating_sub(header)
        .clamp(1, usize::from(u8::MAX));
    Some((header, u8::try_from(count).ok()?))
}

fn wire_u16(value: u64) -> u16 {
    u16::try_from(value % 65_536).unwrap_or_default()
}

fn wire_u32(value: u64) -> u32 {
    u32::try_from(value % (1_u64 << 32)).unwrap_or_default()
}

pub(crate) fn sender_rtp_identity(
    randomness: &[u8; 32],
    sender: crate::id::SenderId,
) -> (u32, u32, u16) {
    let seed = sender_seed(randomness, sender.value());
    (
        nonzero_u32([seed[0], seed[1], seed[2], seed[3]]),
        nonzero_u32([seed[10], seed[11], seed[12], seed[13]]),
        u16::from_be_bytes([seed[14], seed[15]]),
    )
}

fn sender_seed(randomness: &[u8; 32], sender: u64) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"pulsebeam rtc outbound sender v1");
    hash.update(randomness);
    hash.update(sender.to_be_bytes());
    hash.finalize().into()
}

fn nonzero_u32(bytes: [u8; 4]) -> u32 {
    let value = u32::from_be_bytes(bytes);
    if value == 0 { 1 } else { value }
}

fn media_extension_id(sender: &Sender, uri: &str) -> Option<u8> {
    sender
        .facts
        .forwarded_extensions
        .iter()
        .find(|(_, supported)| supported.as_ref() == uri)
        .map(|(id, _)| *id)
}

fn write_media_extensions(sender: &Sender, media: &RtpWrite) -> Vec<(u8, Vec<u8>)> {
    media
        .extensions
        .iter()
        .filter_map(|value| {
            media_extension_id(sender, &value.uri).map(|id| (id, value.value.to_vec()))
        })
        .collect()
}

fn encode_repair(
    sender: &Sender,
    retained: &RetainedPacket,
    sequence: u16,
    twcc: Option<u16>,
) -> Option<Vec<u8>> {
    let payload_type = sender.facts.retransmission_payload_type?;
    let original = RtpPacket::parse(&retained.packet).ok()?;
    let extensions = repair_extensions(sender, &original);
    let mut payload = wire_u16(retained.index).to_be_bytes().to_vec();
    payload.extend_from_slice(original.payload());
    build_rtp(
        sender,
        original.marker(),
        sequence,
        retained.timestamp,
        twcc,
        &payload,
        payload_type,
        sender.rtx_ssrc,
        false,
        &extensions,
        retained.layout.emit_mid,
    )
}

fn retains_repair_extension(sender: &Sender, id: u8) -> bool {
    sender
        .facts
        .forwarded_extensions
        .iter()
        .any(|(forwarded, _)| *forwarded == id)
}

fn repair_extensions(sender: &Sender, original: &RtpPacket<'_>) -> Vec<(u8, Vec<u8>)> {
    original
        .extensions()
        .into_iter()
        .flatten()
        .filter(|extension| retains_repair_extension(sender, extension.id()))
        .map(|extension| (extension.id(), extension.value().to_vec()))
        .collect()
}

fn rtp_extensions<'a>(
    sender: &'a Sender,
    ssrc: u32,
    twcc: Option<&'a [u8; 2]>,
    forwarded_extensions: &'a [(u8, Vec<u8>)],
    emit_mid: bool,
) -> impl Iterator<Item = (u8, &'a [u8])> + Clone {
    let header = layout::Header::sender(sender, ssrc == sender.rtx_ssrc, emit_mid);
    forwarded_extensions
        .iter()
        .map(|(id, value)| (*id, value.as_slice()))
        .chain(header.elements(twcc))
}

#[allow(clippy::too_many_arguments)]
fn build_rtp(
    sender: &Sender,
    marker: bool,
    sequence: u16,
    timestamp: u32,
    twcc: Option<u16>,
    payload: &[u8],
    payload_type: u8,
    ssrc: u32,
    padding: bool,
    forwarded_extensions: &[(u8, Vec<u8>)],
    emit_mid: bool,
) -> Option<Vec<u8>> {
    let twcc_bytes = twcc.map(u16::to_be_bytes);
    let extensions = rtp_extensions(
        sender,
        ssrc,
        twcc_bytes.as_ref(),
        forwarded_extensions,
        emit_mid,
    );
    let layout = layout::PacketLayout::new(
        payload.len(),
        extensions.map(|(id, value)| (id, value.len())),
        sender_extension_form(sender),
    )?;
    let mut packet = Vec::with_capacity(layout.wire_bytes());
    encode_rtp(
        sender,
        marker,
        sequence,
        timestamp,
        twcc,
        payload,
        payload_type,
        ssrc,
        padding,
        forwarded_extensions,
        emit_mid,
        &mut packet,
    )
    .then_some(packet)
}

#[allow(clippy::too_many_arguments)]
fn encode_rtp(
    sender: &Sender,
    marker: bool,
    sequence: u16,
    timestamp: u32,
    twcc: Option<u16>,
    payload: &[u8],
    payload_type: u8,
    ssrc: u32,
    padding: bool,
    forwarded_extensions: &[(u8, Vec<u8>)],
    emit_mid: bool,
    packet: &mut Vec<u8>,
) -> bool {
    let twcc_bytes = twcc.map(u16::to_be_bytes);
    let extensions = rtp_extensions(
        sender,
        ssrc,
        twcc_bytes.as_ref(),
        forwarded_extensions,
        emit_mid,
    );
    crate::RtpHeader {
        sequence,
        timestamp,
        ssrc,
        payload_type,
        marker,
    }
    .write_packet(
        sender_extension_form(sender),
        extensions,
        payload,
        padding,
        packet,
    )
}

fn sender_extension_form(sender: &Sender) -> crate::RtpExtensionForm {
    let facts = &sender.facts;
    let ids = [
        facts.mid_extension_id,
        facts.twcc_extension_id,
        sender.rid_extension_id,
        sender.repaired_rid_extension_id,
    ]
    .into_iter()
    .flatten()
    .chain(facts.forwarded_extensions.iter().map(|(id, _)| *id));
    crate::RtpExtensionForm::negotiated(
        facts.allow_mixed_extensions,
        &facts.mid,
        sender.rid.as_deref(),
        ids,
    )
}

fn canonical_report(sender: &Sender, time: crate::SenderReportTime) -> Option<(u64, Vec<u8>)> {
    let epoch_rtp = sender.latest_rtp?;
    let offset = sender.canonical_offset?;
    let canonical = match sender.facts.clock_rate {
        48_000 => time.opus_rtp,
        90_000 => time.video_rtp,
        _ => return None,
    };
    let wire = canonical.wrapping_add(offset);
    let floor = sender
        .highest_sender_report
        .unwrap_or(epoch_rtp)
        .max(epoch_rtp);
    let timestamp = pulsebeam_core::rtp_serial::extend_u32(wire, floor).ok()?;
    if sender
        .highest_sender_report
        .is_some_and(|previous| timestamp < previous)
    {
        return None;
    }
    encode_sender_report(sender, timestamp, time.ntp_seconds, time.ntp_fraction)
}

fn encode_sender_report(
    sender: &Sender,
    timestamp: u64,
    seconds: u32,
    fraction: u32,
) -> Option<(u64, Vec<u8>)> {
    let packet = pulsebeam_core::rtcp::sender_report(
        sender.ssrc,
        seconds,
        fraction,
        wire_u32(timestamp),
        sender.committed_packets,
        sender.committed_payload_bytes,
        sender.facts.rtcp.as_ref()?.cname.as_bytes(),
    )?;
    Some((timestamp, packet))
}

#[cfg(test)]
mod tests {
    use super::*;

    mod cc;
    mod rtcp_reporting;

    fn audio_egress(start: Instant) -> MediaEgress {
        let facts = EgressSenderFacts {
            id: crate::id::SenderId::new(1).unwrap(),
            profile: crate::CodecProfile::Opus,
            rtcp: Some(crate::RtcpParameters {
                cname: "test-egress".into(),
                reduced_size: false,
            }),
            mid: "audio".into(),
            payload_type: 111,
            retransmission_payload_type: None,
            nack: false,
            pli: false,
            fir: false,
            clock_rate: 48_000,
            mid_extension_id: Some(1),
            twcc_extension_id: Some(2),
            allow_mixed_extensions: false,
            forwarded_extensions: Box::new([]),
        };
        MediaEgress::new(
            Box::new([facts]),
            false,
            &[7; 32],
            1_024,
            1_024,
            crate::ConnectionLimits::DEFAULT_MAX_SEND_RUNTIME_BYTES,
            start,
        )
        .unwrap()
    }

    fn repair_egress(start: Instant, retransmission_bytes: usize) -> MediaEgress {
        let mut first = audio_egress(start).senders.remove(&1).unwrap().facts;
        first.retransmission_payload_type = Some(112);
        first.nack = true;
        let mut second = first.clone();
        second.id = crate::id::SenderId::new(2).unwrap();
        second.mid = "other".into();
        MediaEgress::new(
            Box::new([first, second]),
            false,
            &[7; 32],
            1_024,
            retransmission_bytes,
            crate::ConnectionLimits::DEFAULT_MAX_SEND_RUNTIME_BYTES,
            start,
        )
        .unwrap()
    }

    #[test]
    fn unfunded_replacement_batch_leaves_the_incumbent_queued() {
        use std::num::NonZeroU128;
        let start = Instant::now();
        let mut egress = audio_egress(start);
        let old = crate::MediaScope::new(NonZeroU128::MIN);
        let next = crate::MediaScope::new(NonZeroU128::new(2).unwrap());
        let write = |sequence, bytes, scope, replace_queued| {
            (
                RtpWrite {
                    sequence,
                    timestamp: 0,
                    marker: false,
                    payload: vec![0; bytes].into(),
                    extensions: Vec::new(),
                },
                crate::BoundedRtp {
                    max_wire_bytes: usize::MAX,
                    max_primary_wire_bytes: None,
                    clock: None,
                    scope: Some(scope),
                    replace_queued,
                },
                MediaLayout::STANDARD,
                0,
            )
        };
        let (packet, policy, layout, _) = write(1, 256, old, false);
        egress
            .admit_with_policy(start, "audio", None, packet, policy, layout)
            .unwrap();
        let before = egress.runtime_bytes;
        assert_eq!(
            egress.admit_batch(
                start,
                "audio",
                None,
                BatchStart::Regular,
                vec![write(2, 256, next, true), write(3, 768, next, false)]
            ),
            Err(WriteError::WouldBlock)
        );
        assert_eq!(egress.runtime_bytes, before);
        let queue = &egress.senders[&1].queue;
        assert_eq!(queue.len(), 1);
        assert_eq!((queue[0].media.sequence, queue[0].scope), (1, Some(old)));
        egress
            .admit_batch(
                start,
                "audio",
                None,
                BatchStart::Regular,
                vec![write(2, 256, next, true), write(3, 256, next, false)],
            )
            .unwrap();
        let queue = &egress.senders[&1].queue;
        assert_eq!(
            queue
                .iter()
                .map(|packet| (packet.media.sequence, packet.scope))
                .collect::<Vec<_>>(),
            [(2, Some(next)), (3, Some(next))]
        );
    }

    #[test]
    fn retiring_scope_stops_periodic_datagrams_for_only_that_sender() {
        let mut egress = repair_egress(Instant::now(), 1024);
        let scope = crate::MediaScope::new(std::num::NonZeroU128::MIN);
        egress.senders.get_mut(&1).unwrap().media_scope = Some(scope);
        egress.rtcp_senders.extend([1, 2]);
        egress.padding_senders.extend([1, 2]);

        egress.retire_scope(scope);
        assert_eq!(egress.rtcp_senders.iter().copied().collect::<Vec<_>>(), [2]);
        assert_eq!(
            egress.padding_senders.iter().copied().collect::<Vec<_>>(),
            [2]
        );
        egress.set_sender_active(1, true, Instant::now());
        assert!(
            !egress.padding_senders.contains(&1),
            "activation cannot revive a retired scope"
        );
    }

    fn queue_owned_bytes(queue: &VecDeque<QueuedMedia>) -> usize {
        runtime::queue_bytes(queue)
            .checked_add(
                queue
                    .iter()
                    .map(|queued| runtime::extension_bytes(&queued.media))
                    .sum::<usize>(),
            )
            .unwrap()
    }

    fn runtime_owned_bytes(owner: &MediaEgress) -> usize {
        assert_eq!(
            owner.retirement_slots,
            owner
                .retiring
                .len()
                .checked_add(
                    owner
                        .senders
                        .values()
                        .filter(|sender| sender.retirement_reserved)
                        .count()
                )
                .unwrap()
        );
        assert!(owner.retirement_slots <= owner.retiring.capacity());
        let senders = owner
            .senders
            .values()
            .map(|sender| {
                sender
                    .runtime_bytes
                    .checked_add(queue_owned_bytes(&sender.queue))
                    .unwrap()
                    .checked_add(
                        sender
                            .fir_sequences
                            .len()
                            .checked_mul(runtime::FIR_BYTES)
                            .unwrap(),
                    )
                    .unwrap()
                    .checked_add(
                        sender
                            .requested_repairs
                            .len()
                            .checked_mul(runtime::REPAIR_OWNER_BYTES)
                            .unwrap(),
                    )
                    .unwrap()
            })
            .sum::<usize>();
        let jobs = owner
            .retiring
            .iter()
            .map(|job| {
                queue_owned_bytes(&job.queue)
                    .checked_add(
                        job.repairs
                            .len()
                            .checked_mul(runtime::REPAIR_OWNER_BYTES)
                            .unwrap(),
                    )
                    .unwrap()
            })
            .sum::<usize>();
        let groups = owner
            .by_mid
            .keys()
            .map(|mid| runtime::mid_bytes(mid).unwrap())
            .sum::<usize>();
        let retained = owner
            .retained
            .len()
            .checked_mul(runtime::RETAINED_GROUP_BYTES)
            .unwrap()
            .checked_add(
                owner
                    .repair_scopes
                    .len()
                    .strict_mul(runtime::REPAIR_SCOPE_BYTES),
            )
            .unwrap()
            .checked_add(
                owner
                    .retained_expiry
                    .len()
                    .checked_add(owner.mapping_expiry.len())
                    .unwrap()
                    .checked_mul(runtime::RETAINED_EXPIRY_BYTES)
                    .unwrap(),
            )
            .unwrap()
            .checked_add(
                owner
                    .retained
                    .values()
                    .flat_map(|packets| packets.values())
                    .map(|packet| {
                        packet
                            .packet
                            .capacity()
                            .checked_add(runtime::RETAINED_PACKET_BYTES)
                            .unwrap()
                    })
                    .sum::<usize>(),
            )
            .unwrap();
        assert_eq!(owner.retained_runtime_bytes, retained);
        let guards = owner
            .issued_ssrcs
            .len()
            .checked_mul(runtime::ISSUED_SSRC_BYTES)
            .unwrap();
        let pending = match &owner.pending {
            Some(PendingTransmit::Original { packet, .. }) => packet.capacity(),
            _ => 0,
        };
        senders
            .checked_add(owner.original_workspace.capacity())
            .unwrap()
            .checked_add(pending)
            .unwrap()
            .checked_add(retained)
            .unwrap()
            .checked_add(runtime::retirement_bytes(&owner.retiring))
            .unwrap()
            .checked_add(groups)
            .unwrap()
            .checked_add(guards)
            .unwrap()
            .checked_add(jobs)
            .unwrap()
            .checked_add(
                owner
                    .repair_requests
                    .len()
                    .checked_mul(runtime::REPAIR_INDEX_BYTES)
                    .unwrap(),
            )
            .unwrap()
    }

    #[test]
    fn reduced_feedback_is_scoped_to_the_target_and_does_not_replace_compound() {
        use crate::rtcp::{PacketForm, parse};

        let now = Instant::now();
        let mut owner = repair_egress(now, 1024);
        owner
            .senders
            .get_mut(&1)
            .unwrap()
            .facts
            .rtcp
            .as_mut()
            .unwrap()
            .reduced_size = true;
        let ssrcs = [owner.senders[&1].ssrc, owner.senders[&2].ssrc];
        let nack = |ssrc: u32| {
            [
                &[0x81, 205, 0, 3, 0, 0, 0, 9][..],
                ssrc.to_be_bytes().as_slice(),
                &[0, 1, 0, 0],
            ]
            .concat()
        };
        let feedback = [nack(ssrcs[0]), nack(ssrcs[1])].concat();
        let mut reduced = parse(&feedback, now, PathEpoch::from_value(1), None).unwrap();
        assert_eq!(reduced.form, PacketForm::Reduced);
        owner.filter_rtcp(&mut reduced);
        assert_eq!(
            reduced
                .repair
                .iter()
                .map(|r| r.media_ssrc)
                .collect::<Vec<_>>(),
            [ssrcs[0]],
        );

        let full = crate::rtcp::compound(feedback, 9, b"remote").unwrap();
        let mut compound = parse(&full, now, PathEpoch::from_value(1), None).unwrap();
        assert_eq!(compound.form, PacketForm::Compound);
        owner.filter_rtcp(&mut compound);
        assert_eq!(
            compound
                .repair
                .iter()
                .map(|r| r.media_ssrc)
                .collect::<Vec<_>>(),
            ssrcs
        );

        let rtx = owner.senders[&1].rtx_ssrc;
        assert_eq!(owner.primary_key(rtx), None);
        let mut wrong = parse(&nack(rtx), now, PathEpoch::from_value(1), None).unwrap();
        owner.filter_rtcp(&mut wrong);
        assert!(wrong.repair.is_empty());
        let mut ccfb = vec![0x8b, 205, 0, 11, 0, 0, 0, 9];
        for ssrc in [ssrcs[0], ssrcs[1], rtx] {
            ccfb.extend_from_slice(&ssrc.to_be_bytes());
            ccfb.extend_from_slice(&[0, 1, 0, 1, 0x80, 1, 0, 0]);
        }
        ccfb.extend_from_slice(&1u32.to_be_bytes());
        let mut mixed = parse(
            &ccfb,
            now,
            PathEpoch::from_value(1),
            crate::PacketFeedbackKind::Rfc8888,
        )
        .unwrap();
        owner.filter_rtcp(&mut mixed);
        let crate::rtcp::FeedbackReport::Rfc8888 { reports, .. } = &mixed.feedback[0].report else {
            panic!("expected CCFB");
        };
        assert_eq!(
            reports.iter().map(|r| r.ssrc).collect::<Vec<_>>(),
            [ssrcs[0], rtx]
        );
        owner.senders.get_mut(&1).unwrap().active = false;
        owner.filter_rtcp(&mut mixed);
        assert!(mixed.feedback.is_empty());
        owner.senders.get_mut(&1).unwrap().active = true;

        let missing_cname = parse(&full[..8], now, PathEpoch::from_value(1), None).unwrap();
        assert_eq!(missing_cname.form, PacketForm::Reduced);
        let mut wrong_cname = full;
        wrong_cname[12..16].copy_from_slice(&11_u32.to_be_bytes());
        let wrong_cname = parse(&wrong_cname, now, PathEpoch::from_value(1), None).unwrap();
        assert_eq!(wrong_cname.form, PacketForm::Reduced);

        owner.senders.get_mut(&1).unwrap().facts.nack = false;
        let mut reduced = parse(&nack(ssrcs[0]), now, PathEpoch::from_value(1), None).unwrap();
        owner.filter_rtcp(&mut reduced);
        assert!(reduced.repair.is_empty());
    }

    #[test]
    fn original_wire_layout_matches_generated_extensions_and_encoder_profiles() {
        let start = Instant::now();
        let mut sender = audio_egress(start).senders.remove(&1).unwrap();
        let uri = "urn:ietf:params:rtp-hdrext:ssrc-audio-level";
        sender.facts.forwarded_extensions = Box::new([(14, uri.into())]);
        sender.rid_extension_id = Some(3);
        for (mid, rid, value, mixed, one_byte) in [
            (1, 0, 16, false, true),
            (16, 16, 1, false, true),
            (17, 17, 17, false, false),
            (64, 32, 255, false, false),
            (1, 0, 17, true, false),
            (1, 0, 1, true, true),
            (17, 0, 1, false, false),
        ] {
            sender.facts.allow_mixed_extensions = mixed;
            sender.facts.mid = "m".repeat(mid).into();
            sender.rid = (rid > 0).then(|| "r".repeat(rid));
            let media = RtpWrite {
                sequence: 0,
                timestamp: 0,
                marker: false,
                payload: vec![7; 3].into(),
                extensions: vec![crate::RtpExtension {
                    uri: uri.into(),
                    value: vec![9; value].into(),
                }],
            };
            let layout = layout::original(&sender, &media, true).unwrap();
            let forwarded = write_media_extensions(&sender, &media);
            let packet = build_rtp(
                &sender,
                false,
                0,
                0,
                Some(0x3456),
                &media.payload,
                sender.facts.payload_type,
                sender.ssrc,
                false,
                &forwarded,
                true,
            )
            .unwrap();
            assert_eq!(packet.len(), layout.wire_bytes());
            let parsed = RtpPacket::parse(&packet).unwrap();
            assert_eq!(
                parsed.extension_profile(),
                Some(if one_byte { 0xbede } else { 0x1000 })
            );
            let extensions: Vec<_> = parsed.extensions().unwrap().collect();
            assert!(
                extensions
                    .iter()
                    .any(|value| value.id() == 1 && value.value() == sender.facts.mid.as_bytes())
            );
            assert!(
                extensions
                    .iter()
                    .any(|value| value.id() == 2 && value.value() == [0x34, 0x56])
            );
            assert_eq!(
                extensions
                    .iter()
                    .find(|value| value.id() == 14)
                    .unwrap()
                    .value()
                    .len(),
                value
            );
        }
    }

    #[test]
    fn original_workspace_follows_blocked_pending_retained_and_shutdown_ownership() {
        let now = Instant::now();
        let mut owner = repair_egress(now, 4096);
        let limit = owner.max_runtime_bytes;
        let write = |sequence, bytes| RtpWrite {
            sequence,
            timestamp: 0,
            marker: false,
            payload: vec![7; bytes].into(),
            extensions: vec![],
        };
        let encode = |owner: &mut MediaEgress, id| {
            let mut packet = std::mem::take(&mut owner.original_workspace);
            let pointer = packet.as_ptr();
            let capacity = packet.capacity();
            let sender = &owner.senders[&id];
            let media = &sender.queue.front().unwrap().media;
            assert!(encode_rtp(
                sender,
                media.marker,
                wire_u16(media.sequence),
                media.timestamp,
                Some(0),
                &media.payload,
                sender.facts.payload_type,
                sender.ssrc,
                false,
                &[],
                true,
                &mut packet
            ));
            assert_eq!(packet.as_ptr(), pointer);
            assert_eq!(packet.capacity(), capacity);
            packet
        };
        owner.admit(now, "audio", write(0, 8)).unwrap();
        let capacity = owner.original_workspace.capacity();
        let packet = encode(&mut owner, 1);
        let pointer = packet.as_ptr();
        owner.recycle_original(packet);
        assert_eq!(owner.original_workspace.as_ptr(), pointer);
        assert_eq!(owner.original_workspace.len(), 0);
        assert_eq!(owner.runtime_bytes, runtime_owned_bytes(&owner));

        let packet = encode(&mut owner, 1);
        owner.pending = Some(PendingTransmit::Original {
            sender: 1,
            sequence: 0,
            timestamp: 0,
            twcc: Some(0),
            packet,
        });
        assert_eq!(owner.runtime_bytes, runtime_owned_bytes(&owner));
        let before = owner.runtime_bytes;
        owner.max_runtime_bytes = before;
        let input = write(0, 200);
        let payload = input.payload.as_ptr();
        let (error, returned) = owner.admit(now, "other", input).unwrap_err();
        assert_eq!(error, WriteError::WouldBlock);
        assert_eq!(returned.payload.as_ptr(), payload);
        assert_eq!(owner.original_workspace.capacity(), 0);
        assert_eq!(owner.runtime_bytes, before);
        assert!(owner.senders[&2].queue.is_empty());
        owner.max_runtime_bytes = limit;
        owner.admit(now, "other", returned).unwrap();
        assert!(owner.original_workspace.capacity() >= capacity);
        assert_eq!(owner.runtime_bytes, runtime_owned_bytes(&owner));
        let Some(PendingTransmit::Original { packet, .. }) = owner.pending.take() else {
            panic!()
        };
        owner.pop_head(1).unwrap();
        owner.finish_original(1, 0, 0, packet, now, 64, MediaLayout::STANDARD);
        assert_eq!(owner.retained[&1][&0].packet.as_ptr(), pointer);
        assert_eq!(owner.runtime_bytes, runtime_owned_bytes(&owner));
        owner.expire_repair(now.checked_add(Duration::from_secs(3)).unwrap());

        let packet = encode(&mut owner, 2);
        let pointer = packet.as_ptr();
        owner.pop_head(2).unwrap();
        owner.max_runtime_bytes = owner.runtime_bytes;
        owner.finish_original(2, 0, 0, packet, now, 256, MediaLayout::STANDARD);
        assert!(owner.retained.is_empty());
        assert_eq!(owner.original_workspace.as_ptr(), pointer);
        assert_eq!(owner.runtime_bytes, runtime_owned_bytes(&owner));
        owner.admit(now, "other", write(1, 200)).unwrap();
        let packet = encode(&mut owner, 2);
        let pointer = packet.as_ptr();
        let capacity = packet.capacity();
        owner.pop_head(2).unwrap();
        owner.max_runtime_bytes = limit;
        owner.finish_original(2, 1, 0, packet, now, 256, MediaLayout::STANDARD);
        assert_eq!(owner.retained[&2][&1].packet.as_ptr(), pointer);
        assert!(owner.original_workspace.capacity() >= capacity);
        assert_eq!(owner.runtime_bytes, runtime_owned_bytes(&owner));

        owner.admit(now, "other", write(2, 200)).unwrap();
        let packet = encode(&mut owner, 2);
        owner.pending = Some(PendingTransmit::Original {
            sender: 2,
            sequence: 2,
            timestamp: 0,
            twcc: Some(0),
            packet,
        });
        owner.admit(now, "audio", write(1, 8)).unwrap();
        assert_eq!(owner.runtime_bytes, runtime_owned_bytes(&owner));
        owner.begin_shutdown();
        assert_eq!(owner.original_workspace.capacity(), 0);
        assert!(owner.pending.is_none());
        assert_eq!(owner.runtime_bytes, runtime_owned_bytes(&owner));
    }

    #[test]
    fn rejected_protected_primary_leaves_a_hole_without_repair_credit() {
        let now = Instant::now();
        let mut owner = repair_egress(now, 4096);
        for sequence in [100, 102] {
            owner
                .admit(
                    now,
                    "audio",
                    RtpWrite {
                        sequence,
                        timestamp: 9000,
                        marker: true,
                        payload: vec![7, 8].into(),
                        extensions: vec![],
                    },
                )
                .unwrap();
        }
        let before_twcc = owner.next_twcc;
        let packet = std::mem::take(&mut owner.original_workspace);
        let capacity = packet.capacity();
        owner.pending = Some(PendingTransmit::Original {
            sender: 1,
            sequence: 100,
            timestamp: 9000,
            twcc: Some(wire_u16(before_twcc)),
            packet,
        });
        owner.reject_protected(now, true);
        assert!(owner.pending.is_none());
        assert_eq!(owner.next_twcc, before_twcc);
        assert_eq!(owner.runtime_bytes, runtime_owned_bytes(&owner));
        assert_eq!(owner.original_workspace.capacity(), capacity);
        let sender = &owner.senders[&1];
        assert_eq!(sender.queue.front().unwrap().media.sequence, 102);
        assert_eq!(sender.highest_sequence, None);
        assert_eq!(sender.latest_rtp, None);
        assert_eq!(sender.committed_packets, 0);
        let ssrc = sender.ssrc;
        owner.request_repair(owner.controller_origin, ssrc, 100);
        assert!(owner.repair_requests.is_empty());
        assert!(owner.retained.is_empty());
    }

    #[test]
    fn queue_and_extension_backing_admission_is_atomic_and_follows_actual_capacity() {
        let start = Instant::now();
        let mut egress = audio_egress(start);
        let unnamed = egress
            .runtime_bytes
            .checked_sub(
                egress.senders[&1]
                    .facts
                    .rtcp
                    .as_ref()
                    .unwrap()
                    .cname
                    .capacity(),
            )
            .unwrap();
        let mut facts = egress.senders.remove(&1).unwrap().facts;
        let mut cname = String::with_capacity(4096);
        cname.push('a');
        let capacity = cname.capacity();
        facts.rtcp = Some(crate::RtcpParameters {
            cname,
            reduced_size: false,
        });
        egress = MediaEgress::new(
            Box::new([facts]),
            false,
            &[7; 32],
            1024,
            1024,
            crate::ConnectionLimits::DEFAULT_MAX_SEND_RUNTIME_BYTES,
            start,
        )
        .unwrap();
        assert_eq!(egress.runtime_bytes, unnamed.checked_add(capacity).unwrap());
        let initial = egress.runtime_bytes;
        let write = |sequence, extensions| RtpWrite {
            sequence,
            timestamp: 0,
            marker: false,
            payload: vec![7].into(),
            extensions: Vec::with_capacity(extensions),
        };
        let input = write(0, 3);
        let extension_bytes = runtime::extension_bytes(&input);
        let pointer = input.extensions.as_ptr();
        let capacity = input.extensions.capacity();
        let queue_bytes = runtime::queue_bytes(&VecDeque::with_capacity(1));
        let workspace = Vec::<u8>::with_capacity(
            layout::original(&egress.senders[&1], &input, true)
                .unwrap()
                .wire_bytes(),
        )
        .capacity();
        let exact = initial
            .checked_add(workspace)
            .unwrap()
            .checked_add(queue_bytes)
            .unwrap()
            .checked_add(extension_bytes)
            .unwrap();
        egress.max_runtime_bytes = exact.checked_sub(1).unwrap();
        let (error, returned) = egress.admit(start, "audio", input).unwrap_err();
        assert_eq!(error, WriteError::WouldBlock);
        assert_eq!(returned.extensions.capacity(), capacity);
        assert_eq!(returned.extensions.as_ptr(), pointer);
        assert_eq!(egress.senders[&1].queue.capacity(), 0);
        assert_eq!(egress.runtime_bytes, initial);
        egress.max_runtime_bytes = exact;
        egress.admit(start, "audio", returned).unwrap();
        assert_eq!(egress.runtime_bytes, exact);
        let old_capacity = egress.senders[&1].queue.capacity();
        for sequence in 1..u64::try_from(old_capacity).unwrap() {
            egress.admit(start, "audio", write(sequence, 0)).unwrap();
        }
        let next = u64::try_from(old_capacity).unwrap();
        let (error, returned) = egress.admit(start, "audio", write(next, 0)).unwrap_err();
        assert_eq!(error, WriteError::WouldBlock);
        assert_eq!(egress.senders[&1].queue.capacity(), old_capacity);
        assert_eq!(
            egress.senders[&1]
                .queue
                .front()
                .unwrap()
                .media
                .extensions
                .as_ptr(),
            pointer
        );
        assert_eq!(egress.runtime_bytes, exact);
        let expanded_bytes = runtime::queue_bytes(&VecDeque::with_capacity(
            old_capacity.checked_mul(2).unwrap(),
        ));
        egress.max_runtime_bytes = initial
            .checked_add(workspace)
            .unwrap()
            .checked_add(extension_bytes)
            .unwrap()
            .checked_add(expanded_bytes)
            .unwrap();
        egress.admit(start, "audio", returned).unwrap();
        assert_eq!(egress.runtime_bytes, egress.max_runtime_bytes);
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
        let queued = egress.pop_head(1).unwrap();
        assert_eq!(queued.media.extensions.as_ptr(), pointer);
        drop(queued);
        assert_eq!(
            egress.runtime_bytes,
            initial
                .checked_add(workspace)
                .unwrap()
                .checked_add(expanded_bytes)
                .unwrap()
        );
        egress.discard_pending("audio").unwrap();
        assert_eq!(
            egress.runtime_bytes,
            initial
                .checked_add(workspace)
                .unwrap()
                .checked_add(expanded_bytes)
                .unwrap()
        );
        egress.cancel_sender_work(1);
        assert_eq!(
            egress.runtime_bytes,
            initial.checked_add(workspace).unwrap()
        );
        assert!(egress.retiring.is_empty());
        egress
            .admit(start, "audio", write(next.checked_add(1).unwrap(), 0))
            .unwrap();
        egress.discard_pending("audio").unwrap();
        let ssrc = egress.senders[&1].ssrc;
        let before = egress.runtime_bytes;
        let update = egress
            .stage_configuration(&[], &[7; 32], &[ssrc], false)
            .unwrap();
        assert_eq!(egress.runtime_bytes, before);
        egress.commit_configuration(update, start);
        assert_eq!(egress.runtime_bytes, runtime::ISSUED_SSRC_BYTES);
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
    }

    #[test]
    fn fir_and_shared_mid_reservations_survive_pause_and_retirement() {
        let start = Instant::now();
        let mut facts = audio_egress(start).senders.remove(&1).unwrap().facts;
        facts.profile = crate::CodecProfile::Vp8;
        facts.pli = true;
        facts.fir = true;
        facts.mid = "video".into();
        facts.payload_type = 96;
        facts.clock_rate = 90_000;
        let mut sibling = facts.clone();
        sibling.id = crate::id::SenderId::new(2).unwrap();
        let mut egress = MediaEgress::new(
            Box::new([facts, sibling]),
            false,
            &[7; 32],
            1024,
            1024,
            crate::ConnectionLimits::DEFAULT_MAX_SEND_RUNTIME_BYTES,
            start,
        )
        .unwrap();
        let sibling_ssrc = egress.senders[&2].ssrc;
        egress
            .admit_encoding(
                start,
                "video",
                Some(sibling_ssrc),
                RtpWrite {
                    sequence: 0,
                    timestamp: 0,
                    marker: false,
                    payload: vec![7].into(),
                    extensions: Vec::new(),
                },
            )
            .unwrap();
        drop(egress.pop_head(2).unwrap());
        let initial = egress.runtime_bytes;
        egress.max_runtime_bytes = initial
            .checked_add(257usize.checked_mul(runtime::FIR_BYTES).unwrap())
            .unwrap();
        let ssrc = egress.senders[&1].ssrc;
        let request = |requester, sequence| crate::rtcp::KeyframeRequest {
            received_at: start,
            media_ssrc: ssrc,
            fir: Some((requester, sequence)),
        };
        let pli = crate::rtcp::KeyframeRequest {
            received_at: start,
            media_ssrc: ssrc,
            fir: None,
        };
        egress.senders.get_mut(&1).unwrap().facts.fir = false;
        egress.request_keyframe(request(0, 250));
        assert!(egress.poll_event(start).is_none());
        assert!(egress.senders[&1].fir_sequences.is_empty());
        egress.request_keyframe(pli);
        assert!(matches!(
            egress.poll_event(start),
            Some(Event::KeyframeRequested { .. })
        ));
        egress.senders.get_mut(&1).unwrap().facts.fir = true;
        egress.senders.get_mut(&1).unwrap().facts.pli = false;
        egress.request_keyframe(pli);
        assert!(egress.poll_event(start).is_none());
        egress.senders.get_mut(&1).unwrap().facts.pli = true;
        egress.senders.get_mut(&1).unwrap().refresh_window = RefreshWindow::Entry(start);
        egress.request_keyframe(crate::rtcp::KeyframeRequest {
            received_at: start.checked_sub(Duration::from_millis(1)).unwrap(),
            ..request(1, 249)
        });
        assert!(egress.poll_event(start).is_none(), "obsolete command");
        egress.request_keyframe(request(1, 249));
        assert!(
            egress.poll_event(start).is_none(),
            "retry of obsolete command"
        );
        for requester in 0..257 {
            egress.request_keyframe(request(requester, 250));
            assert!(
                matches!(egress.poll_event(start), Some(Event::KeyframeRequested { ssrc: known, kind: PictureRequest::Fir }) if known == ssrc)
            );
        }
        let scope = crate::MediaScope::new(std::num::NonZeroU128::MIN);
        egress.senders.get_mut(&1).unwrap().media_scope = Some(scope);
        egress.senders.get_mut(&1).unwrap().highest_sequence = Some(65535);
        for _ in 0..3 {
            egress.request_keyframe(request(1, 251));
            egress.request_keyframe(pli);
        }
        assert_eq!(egress.keyframe_ready.len(), 1);
        egress.senders.get_mut(&1).unwrap().media_scope = None;
        egress.senders.get_mut(&1).unwrap().highest_sequence = Some(65536);
        for expected in [PictureRequest::Pli, PictureRequest::Fir] {
            assert!(matches!(egress.poll_event(start),
                Some(Event::ScopedKeyframeRequested { scope: queued, last_primary: 65535, kind })
                    if queued == scope && kind == expected));
        }
        assert!(egress.poll_event(start).is_none());
        assert_eq!(egress.senders[&1].fir_sequences.len(), 257);
        assert_eq!(egress.runtime_bytes, egress.max_runtime_bytes);
        egress.request_keyframe(request(257, 0));
        assert!(egress.poll_event(start).is_none());
        egress
            .admit_encoding(
                start,
                "video",
                Some(sibling_ssrc),
                RtpWrite {
                    sequence: 0,
                    timestamp: 0,
                    marker: false,
                    payload: vec![7].into(),
                    extensions: Vec::new(),
                },
            )
            .unwrap();
        assert_eq!(egress.scheduler.select(&egress.eligible), Some(2));
        assert_eq!(egress.runtime_bytes, egress.max_runtime_bytes);
        for sequence in [250, 249, 122] {
            egress.request_keyframe(request(0, sequence));
            assert!(egress.poll_event(start).is_none());
        }
        egress.request_keyframe(request(0, 1));
        assert!(matches!(
            egress.poll_event(start),
            Some(Event::KeyframeRequested { .. })
        ));
        egress.senders.get_mut(&1).unwrap().active = false;
        egress.cancel_sender_work(1);
        egress.request_keyframe(request(0, 2));
        assert!(egress.poll_event(start).is_none());
        egress.senders.get_mut(&1).unwrap().active = true;
        egress.request_keyframe(request(0, 1));
        assert!(egress.poll_event(start).is_none());
        egress.request_keyframe(request(0, 2));
        assert!(matches!(
            egress.poll_event(start),
            Some(Event::KeyframeRequested { .. })
        ));
        egress.request_keyframe(crate::rtcp::KeyframeRequest {
            received_at: start,
            media_ssrc: ssrc,
            fir: None,
        });
        assert!(matches!(
            egress.poll_event(start),
            Some(Event::KeyframeRequested { .. })
        ));
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
        egress.senders.get_mut(&1).unwrap().media_scope = Some(scope);
        egress.request_keyframe(pli);
        assert_eq!(egress.keyframe_ready.len(), 1);
        egress.retire_scope(scope);
        assert!(egress.keyframe_ready.is_empty());
        assert!(egress.senders[&1].refresh.pli.is_none());
        assert!(egress.senders[&1].refresh.fir.is_none());
        egress.request_keyframe(pli);
        assert!(egress.poll_event(start).is_none());
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));

        let first = egress.senders[&1].runtime_bytes;
        let update = egress
            .stage_configuration(&[], &[7; 32], &[ssrc], false)
            .unwrap();
        egress.commit_configuration(update, start);
        assert_eq!(egress.by_mid.len(), 1);
        assert_eq!(egress.by_mid["video"], BTreeSet::from([2]));
        assert_eq!(egress.runtime_bytes, initial.checked_sub(first).unwrap());
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
        assert!(egress.has_issued_ssrc(ssrc));
        let update = egress
            .stage_configuration(&[], &[7; 32], &[], true)
            .unwrap();
        egress.commit_configuration(update, start);
        egress.clean_retired(start);
        assert!(egress.by_mid.is_empty());
        assert_eq!(egress.primary_key(ssrc), None);
        assert_eq!(egress.primary_key(sibling_ssrc), None);
        assert_eq!(
            egress.runtime_bytes,
            runtime::ISSUED_SSRC_BYTES.checked_mul(2).unwrap()
        );
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
        assert!(egress.has_issued_ssrc(ssrc));
        assert!(egress.has_issued_ssrc(sibling_ssrc));
    }

    #[test]
    fn retirement_reservations_survive_repeated_pause_and_terminal_cache_cleanup() {
        let start = Instant::now();
        let mut egress = repair_egress(start, 128);
        let initial = egress.runtime_bytes;
        let initial_retirement = runtime::retirement_bytes(&egress.retiring);
        assert!(matches!(
            MediaEgress::new(
                egress
                    .senders
                    .values()
                    .map(|sender| sender.facts.clone())
                    .collect(),
                false,
                &[7; 32],
                1024,
                128,
                initial.checked_sub(1).unwrap(),
                start,
            ),
            Err(crate::AcceptError::SessionLimitExceeded)
        ));
        let first_base = egress.senders[&1]
            .runtime_bytes
            .checked_add(runtime::mid_bytes("audio").unwrap())
            .unwrap();
        let queue_bytes = runtime::queue_bytes(&VecDeque::with_capacity(1));
        let expected = runtime_owned_bytes;
        let write = |sequence| RtpWrite {
            sequence,
            timestamp: 0,
            marker: false,
            payload: vec![7].into(),
            extensions: Vec::with_capacity(2),
        };
        let extension_bytes = runtime::extension_bytes(&write(0));
        let workspace = Vec::<u8>::with_capacity(
            layout::original(&egress.senders[&1], &write(0), true)
                .unwrap()
                .wire_bytes(),
        )
        .capacity();
        egress.max_runtime_bytes = initial
            .checked_add(workspace)
            .unwrap()
            .checked_add(initial_retirement)
            .unwrap()
            .checked_add(
                queue_bytes
                    .checked_add(extension_bytes)
                    .unwrap()
                    .checked_mul(2)
                    .unwrap(),
            )
            .unwrap();
        let ssrc = egress.senders[&1].ssrc;
        let mut original = vec![0x80, 111, 0, 7, 0, 0, 0, 0];
        original.extend_from_slice(&ssrc.to_be_bytes());
        original.push(7);
        let pointer = original.as_ptr();
        let cache = runtime::retained_entry_bytes(original.capacity())
            .unwrap()
            .checked_add(runtime::RETAINED_GROUP_BYTES)
            .unwrap();
        egress.max_runtime_bytes = egress.max_runtime_bytes.checked_add(cache).unwrap();
        egress.retain_original(1, 7, 0, original, start, 64);
        assert_eq!(egress.retained[&1][&7].packet.as_ptr(), pointer);
        for sequence in [8, 9] {
            egress.admit(start, "audio", write(sequence)).unwrap();
            egress.senders.get_mut(&1).unwrap().active = false;
            egress.cancel_sender_work(1);
            egress.senders.get_mut(&1).unwrap().active = true;
            assert!(!egress.senders[&1].retirement_reserved);
            assert_eq!(egress.runtime_bytes, expected(&egress));
            if sequence == 8 {
                let requests = egress.next_repair_request;
                let limit = egress.max_runtime_bytes;
                let used = egress.runtime_bytes;
                egress.max_runtime_bytes = used.checked_add(initial_retirement).unwrap();
                egress.request_repair(start, ssrc, 7);
                assert_eq!(egress.next_repair_request, requests);
                assert_eq!(egress.runtime_bytes, used);
                assert!(!egress.senders[&1].retirement_reserved);
                let input = write(9);
                let pointer = input.extensions.as_ptr();
                let ring_capacity = egress.retiring.capacity();
                let slots = egress.retirement_slots;
                egress.max_runtime_bytes = used
                    .checked_add(queue_bytes)
                    .unwrap()
                    .checked_add(extension_bytes)
                    .unwrap();
                let (error, returned) = egress.admit(start, "audio", input).unwrap_err();
                assert_eq!(error, WriteError::WouldBlock);
                assert_eq!(returned.extensions.as_ptr(), pointer);
                assert_eq!(returned.sequence, 9);
                assert_eq!(egress.senders[&1].queue.capacity(), 0);
                assert!(!egress.senders[&1].retirement_reserved);
                assert_eq!(egress.retiring.capacity(), ring_capacity);
                assert_eq!(egress.retirement_slots, slots);
                assert_eq!(egress.runtime_bytes, expected(&egress));
                assert_eq!(egress.runtime_bytes, used);
                egress.max_runtime_bytes = limit;
            }
        }
        assert_eq!(egress.retiring.len(), 2);
        assert_eq!(egress.runtime_bytes, egress.max_runtime_bytes);
        let requests = egress.next_repair_request;
        egress.request_repair(start, ssrc, 7);
        assert_eq!(egress.next_repair_request, requests);
        assert!(egress.repair_requests.is_empty());
        let (error, returned) = egress.admit(start, "audio", write(10)).unwrap_err();
        assert_eq!(error, WriteError::WouldBlock);
        assert_eq!(returned.sequence, 10);
        assert_eq!(egress.runtime_bytes, expected(&egress));
        let queued = egress.queued_payload_bytes;
        egress.retire_sender(1);
        assert_eq!(
            egress.retiring.len(),
            2,
            "existing jobs own terminal cache cleanup"
        );
        assert_eq!(
            egress.runtime_bytes,
            egress.max_runtime_bytes.saturating_sub(first_base)
        );
        assert_eq!(egress.queued_payload_bytes, queued);
        assert_eq!(egress.retained_bytes, 64);
        assert!(egress.has_issued_ssrc(ssrc));
        egress.clean_retired(start);
        assert!(egress.retiring.is_empty());
        assert_eq!(egress.retained_bytes, 0);
        assert_eq!(egress.queued_payload_bytes, 0);
        assert_eq!(egress.runtime_bytes, expected(&egress));
        assert_eq!(
            egress.runtime_bytes,
            initial
                .saturating_add(workspace)
                .saturating_sub(first_base)
                .saturating_sub(initial_retirement)
                .saturating_add(runtime::retirement_bytes(&egress.retiring))
        );
        egress.admit(start, "other", write(1)).unwrap();
        egress.cancel_sender_work(2);
        let used = egress.runtime_bytes;
        egress.clean_retired(start);
        assert!(egress.senders[&2].retirement_reserved);
        assert_eq!(
            egress.runtime_bytes,
            used.checked_sub(queue_bytes)
                .unwrap()
                .checked_sub(extension_bytes)
                .unwrap()
        );
        egress.admit(start, "other", write(2)).unwrap();
        egress.cancel_sender_work(2);
        let mut live = write(3);
        live.extensions = Vec::with_capacity(3);
        egress.admit(start, "other", live).unwrap();
        egress.begin_shutdown();
        assert!(egress.senders[&2].queue.capacity() > 0);
        assert!(egress.senders[&2].queue.is_empty());
        assert!(egress.retiring.is_empty());
        assert!(egress.senders[&2].retirement_reserved);
        assert_eq!(egress.runtime_bytes, expected(&egress));
    }

    #[test]
    fn retained_backing_moves_without_copy_and_pressure_eviction_is_bounded() {
        let start = Instant::now();
        let mut egress = repair_egress(start, 128);
        let initial = egress.runtime_bytes;
        let ssrc = egress.senders[&1].ssrc;
        let sibling = egress.senders[&2].ssrc;
        let packet = |ssrc: u32, index, capacity| {
            let mut bytes = Vec::with_capacity(capacity);
            bytes.extend_from_slice(&[0x80, 111]);
            bytes.extend_from_slice(&wire_u16(index).to_be_bytes());
            bytes.extend_from_slice(&0u32.to_be_bytes());
            bytes.extend_from_slice(&ssrc.to_be_bytes());
            bytes.push(7);
            bytes
        };
        let entry = runtime::retained_entry_bytes(64).unwrap();
        let exact = initial
            .checked_add(entry)
            .unwrap()
            .checked_add(runtime::RETAINED_GROUP_BYTES)
            .unwrap();
        egress.max_runtime_bytes = exact.checked_sub(1).unwrap();
        egress.retain_original(1, 7, 0, packet(ssrc, 7, 64), start, 64);
        assert!(egress.retained.is_empty());
        assert_eq!(egress.runtime_bytes, initial);
        let original = packet(ssrc, 7, 64);
        let pointer = original.as_ptr();
        egress.max_runtime_bytes = exact.strict_add(runtime::REPAIR_SCOPE_BYTES);
        let original_scope = crate::MediaScope::new(std::num::NonZeroU128::MIN).with_source(
            0x1_0001,
            Some((
                std::num::NonZeroU64::MIN,
                start + Duration::from_millis(100),
            )),
        );
        egress.senders.get_mut(&1).unwrap().media_scope = Some(original_scope);
        egress.retain_original(1, 7, 0, original, start, 64);
        egress.senders.get_mut(&1).unwrap().media_scope = None;
        egress.pending = Some(PendingTransmit::Repair {
            sender: 1,
            request: RepairRequest {
                eligible_at: start,
                id: 0,
            },
            original_index: 7,
            sequence: 0,
            twcc: None,
        });
        assert_eq!(egress.pending_scope(), Some(original_scope));
        egress.pending = None;
        assert_eq!(egress.retained[&1][&7].packet.as_ptr(), pointer);
        assert_eq!(egress.runtime_bytes, egress.max_runtime_bytes);
        assert_eq!(egress.retained_bytes, 64);
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
        egress.retain_original(2, 8, 0, packet(sibling, 8, 64), start, 64);
        assert!(!egress.retained.contains_key(&1));
        assert_eq!(egress.runtime_bytes, exact);
        egress.senders.get_mut(&1).unwrap().media_scope = Some(original_scope);
        egress.max_retransmission_bytes = 64;
        egress.max_runtime_bytes = crate::ConnectionLimits::DEFAULT_MAX_SEND_RUNTIME_BYTES;
        let mut projected = packet(ssrc, 9, 64);
        projected[0] |= 0x10;
        projected[1] |= 0x80;
        projected.splice(12..12, [0xbe, 0xde, 0, 1, 0xe2, 0xc0, 0, 7]);
        egress.retain_original(1, 9, 0, projected.clone(), start, 64);
        egress.senders.get_mut(&1).unwrap().media_scope = None;
        egress.request_repair(start, ssrc, 9);
        assert_eq!(egress.repair_requests.len(), 1);
        egress.retain_original(2, 10, 0, packet(sibling, 10, 64), start, 64);
        let mapping = &egress.retained[&1][&9];
        assert_eq!(mapping.scope, Some(original_scope));
        assert_eq!(mapping.packet, projected[..20]);
        assert_eq!(mapping.packet.capacity(), mapping.packet.len());
        assert_eq!(egress.retained_bytes, 64);
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
        assert!(egress.repair_requests.is_empty());
        let deadline = original_scope.expires().unwrap();
        assert_eq!(egress.maintenance_deadline(start), Some(deadline));
        let miss = egress.request_repair(start, ssrc, 9).unwrap();
        assert_eq!(miss.scope(), original_scope);
        assert_eq!(miss.expires(), deadline);
        assert!(egress.restore_repair(start, miss, &[7, 8]).is_none());
        assert!(egress.restore_repair(deadline, miss, &[7]).is_none());
        assert_eq!(egress.retained_bytes, 64);
        egress.max_retransmission_bytes = 128;
        egress.restore_repair(start, miss, &[7]).unwrap();
        assert!(egress.restore_repair(start, miss, &[7]).is_none());
        assert_eq!(egress.retained_bytes, 128);
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
        let restored = &egress.retained[&1][&9];
        assert_eq!(restored.packet, projected);
        let rtx = encode_repair(&egress.senders[&1], restored, 31, None).unwrap();
        let rtx = RtpPacket::parse(&rtx).unwrap();
        assert!(rtx.marker());
        assert_eq!(rtx.payload(), &[0, 9, 7]);
        egress.expire_repair(deadline);
        assert!(egress.repair_requests.is_empty());
        assert!(!egress.retained.contains_key(&1));
        assert_eq!(egress.retained[&2].len(), 1);
        assert_eq!(egress.runtime_bytes, exact);
        let expired = start + Duration::from_secs(3);
        egress.expire_repair(expired);
        assert_eq!(egress.runtime_bytes, initial);
        egress.max_runtime_bytes = crate::ConnectionLimits::DEFAULT_MAX_SEND_RUNTIME_BYTES;
        egress.max_retransmission_bytes = (REPAIR_MAINTENANCE_BUDGET + 1).checked_mul(64).unwrap();
        for offset in 0..=REPAIR_MAINTENANCE_BUDGET {
            let index = 1000u64.checked_add(u64::try_from(offset).unwrap()).unwrap();
            egress.retain_original(1, index, 0, packet(ssrc, index, 64), expired, 64);
        }
        assert_eq!(egress.retained[&1].len(), REPAIR_MAINTENANCE_BUDGET + 1);
        egress.max_runtime_bytes = egress.runtime_bytes;
        let large = packet(
            ssrc,
            2000,
            entry.checked_mul(REPAIR_MAINTENANCE_BUDGET).unwrap(),
        );
        egress.retain_original(1, 2000, 0, large, expired, 64);
        assert_eq!(egress.retained[&1].len(), 1);
        assert!(!egress.retained[&1].contains_key(&2000));
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
        egress.begin_shutdown();
        assert_eq!(egress.retained_runtime_bytes, 0);
        assert_eq!(egress.runtime_bytes, initial);
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
    }

    fn retained_test_packet(ssrc: u32, index: u64, value: u8) -> Vec<u8> {
        let mut packet = vec![0x80, 111];
        packet.extend_from_slice(&wire_u16(index).to_be_bytes());
        packet.extend_from_slice(&0_u32.to_be_bytes());
        packet.extend_from_slice(&ssrc.to_be_bytes());
        packet.push(value);
        packet
    }

    #[test]
    fn a_replacement_primary_cannot_revive_retired_repairs_or_pending_misses() {
        use std::num::{NonZeroU64, NonZeroU128};

        let at = Instant::now();
        let mut egress = repair_egress(at, 1024);
        let initial = egress.runtime_bytes;
        let ssrc = egress.senders[&1].ssrc;
        let owner = crate::MediaScope::new(NonZeroU128::MIN);
        let expires = at + Duration::from_secs(1);
        let old = owner.with_source(1, Some((NonZeroU64::MIN, expires)));
        let other = owner.with_source(2, Some((NonZeroU64::MAX, expires)));
        let next = crate::MediaScope::new(NonZeroU128::MAX);
        let commit = |egress: &mut MediaEgress, scope, index| {
            let sender = egress.senders.get_mut(&1).unwrap();
            sender.media_scope = Some(scope);
            sender.scope_retired = false;
            egress.retain_original(1, index, 0, retained_test_packet(ssrc, index, 7), at, 64);
        };
        commit(&mut egress, old, 65533);
        egress.release_payload(RetainedKey {
            sender: 1,
            index: 65533,
        });
        let miss = egress.request_repair(at, ssrc, 65533).unwrap();
        commit(&mut egress, old.repacketized(), 65534);
        egress.request_repair(at, ssrc, 65534);
        commit(&mut egress, other, 65535);
        egress.request_repair(at, ssrc, 65535);
        assert_eq!(egress.repair_requests.len(), 2);
        egress.retire_scope(old);
        assert_eq!(egress.maintenance_deadline(at), Some(at));
        egress.clean_repair_requests();
        assert_eq!(egress.repair_requests.len(), 1);
        assert!(egress.restore_repair(at, miss, &[7]).is_none());
        assert!(egress.request_repair(at, ssrc, 65533).is_none());
        assert_eq!(egress.test_retained_repair_pending(ssrc, 65535), Some(true));

        egress.retire_scope(owner);
        commit(&mut egress, next, 65536);
        egress.clean_repair_requests();
        for sequence in [65533, 65534, 65535] {
            assert!(egress.request_repair(at, ssrc, sequence).is_none());
        }
        assert!(egress.repair_requests.is_empty());
        assert!(egress.restore_repair(at, miss, &[7]).is_none());
        egress.request_repair(at, ssrc, 0);
        assert_eq!(egress.test_retained_repair_pending(ssrc, 0), Some(true));
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
        egress.expire_repair(at + Duration::from_secs(3));
        assert_eq!(egress.runtime_bytes, initial);
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
    }

    #[test]
    fn early_repeat_nack_waits_for_its_rtt_without_blocking_ready_repairs() {
        let start = Instant::now();
        let mut egress = repair_egress(start, 128);
        let first_ssrc = egress.senders[&1].ssrc;
        let second_ssrc = egress.senders[&2].ssrc;
        egress.retain_original(1, 7, 0, retained_test_packet(first_ssrc, 7, 1), start, 64);
        egress.retain_original(2, 8, 0, retained_test_packet(second_ssrc, 8, 1), start, 64);
        egress
            .retained
            .get_mut(&1)
            .unwrap()
            .get_mut(&7)
            .unwrap()
            .last_repair_at = Some(start);
        let early = start + Duration::from_millis(10);
        let due = start + Duration::from_millis(50);
        let repeated = RetainedKey {
            sender: 1,
            index: 7,
        };
        let immediate = RetainedKey {
            sender: 2,
            index: 8,
        };
        egress.request_repair(early, first_ssrc, 7);
        egress.request_repair(early, first_ssrc, 7);
        assert_eq!(egress.repair_requests.len(), 1);
        assert_eq!(egress.requested_repair(repeated).unwrap().eligible_at, due);
        assert_eq!(egress.next_deadline(early), Some(due));
        assert!(egress.next_packet_transport_bytes(early).is_none());
        egress.request_repair(early, second_ssrc, 8);
        assert_eq!(
            egress.repair_requests.first_key_value().unwrap().1,
            &immediate
        );
        assert!(egress.next_packet_transport_bytes(early).is_some());
        egress.finish_repair_request(egress.requested_repair(immediate).unwrap(), immediate);
        assert!(egress.next_packet_transport_bytes(due).is_some());
    }

    #[test]
    fn retained_repairs_fence_rollover_and_share_byte_and_cleanup_budgets() {
        let start = Instant::now();
        let mut egress = repair_egress(start, 128);
        let packet = retained_test_packet;
        let first_ssrc = egress.senders[&1].ssrc;
        let second_ssrc = egress.senders[&2].ssrc;
        let old = RetainedKey {
            sender: 1,
            index: 7,
        };
        let current = RetainedKey {
            sender: 1,
            index: 65_543,
        };
        let initial = egress.runtime_bytes;
        let request_bytes = runtime::REPAIR_OWNER_BYTES
            .checked_add(runtime::REPAIR_INDEX_BYTES)
            .unwrap();
        egress.retain_original(1, 7, 0, packet(first_ssrc, 7, 1), start, 64);
        let cached = egress.runtime_bytes;
        egress.max_runtime_bytes = cached
            .checked_add(request_bytes)
            .unwrap()
            .checked_sub(1)
            .unwrap();
        let next = egress.next_repair_request;
        egress.request_repair(start, first_ssrc, 7);
        assert_eq!(egress.next_repair_request, next);
        assert_eq!(egress.runtime_bytes, cached);
        egress.max_runtime_bytes = cached.checked_add(request_bytes).unwrap();
        egress.request_repair(start, first_ssrc, 7);
        assert_eq!(egress.runtime_bytes, egress.max_runtime_bytes);
        let admitted = egress.requested_repair(old).unwrap();
        egress.finish_repair_request(admitted, old);
        assert_eq!(egress.runtime_bytes, cached);
        egress.max_runtime_bytes = crate::ConnectionLimits::DEFAULT_MAX_SEND_RUNTIME_BYTES;
        for (sender, ssrc) in [(1, first_ssrc), (2, second_ssrc)] {
            egress.retain_original(sender, 7, 0, packet(ssrc, 7, 1), start, 64);
            egress.request_repair(start, ssrc, 7);
        }
        let replaced_at = start + Duration::from_secs(1);
        egress.retain_original(
            1,
            current.index,
            0,
            packet(first_ssrc, current.index, 2),
            replaced_at,
            64,
        );
        egress.remove_retained(old);
        egress.request_repair(replaced_at, first_ssrc, 7);
        assert!(egress.retained_packet(old).is_none());
        assert!(egress.requested_repair(old).is_none());
        let sender = &egress.senders[&1];
        let retained = egress.retained_packet(current).unwrap();
        let repair = encode_repair(sender, retained, 452, None).unwrap();
        let decoded = RtpPacket::parse(&repair).unwrap();
        assert_eq!(decoded.payload(), &[0, 7, 2]);
        assert_eq!(&repair[2..4], &452_u16.to_be_bytes());
        assert_eq!(&repair[8..12], &sender.rtx_ssrc.to_be_bytes());
        assert_eq!(egress.retained_bytes, 128);
        assert_eq!(egress.retained_expiry.len(), 2);
        let expired_at = start + Duration::from_secs(3);
        egress.expire_repair(expired_at);
        egress.clean_repair_requests();
        assert_eq!(egress.retained_bytes, 64);
        assert_eq!(
            egress.repair_requests.first_key_value().map(|(_, key)| key),
            Some(&current)
        );
        assert_eq!(egress.senders[&1].requested_repairs.len(), 1);
        egress.retain_original(2, 8, 0, packet(second_ssrc, 8, 3), expired_at, 128);
        assert!(egress.retained_packet(current).is_none());
        assert!(
            egress
                .senders
                .values()
                .all(|sender| sender.requested_repairs.is_empty())
        );
        assert_eq!(egress.retained_bytes, 128);
        egress.expire_repair(expired_at + Duration::from_secs(3));
        egress.clean_repair_requests();
        assert!(egress.retained.is_empty());
        assert!(egress.retained_expiry.is_empty());
        assert!(egress.repair_requests.is_empty());
        assert_eq!(egress.retained_bytes, 0);

        egress.max_retransmission_bytes = (REPAIR_MAINTENANCE_BUDGET + 1) * 64;
        let refill_at = expired_at + Duration::from_secs(3);
        let cleanup_at = refill_at + Duration::from_secs(3);
        for offset in 0..=u64::try_from(REPAIR_MAINTENANCE_BUDGET).unwrap() {
            let index = 65_544 + offset;
            egress.retain_original(1, index, 0, packet(first_ssrc, index, 4), refill_at, 64);
            egress.request_repair(refill_at, first_ssrc, wire_u16(index));
        }
        egress.expire_repair(cleanup_at);
        egress.clean_repair_requests();
        assert_eq!(egress.retained_bytes, 64);
        assert!(
            egress
                .next_deadline(cleanup_at)
                .is_some_and(|at| at <= cleanup_at)
        );
        egress.expire_repair(cleanup_at);
        egress.clean_repair_requests();
        assert_eq!(egress.retained_bytes, 0);
        assert!(egress.retained.is_empty());
        assert!(egress.retained_expiry.is_empty());
        assert!(
            egress
                .senders
                .values()
                .all(|sender| sender.requested_repairs.is_empty())
        );
        assert!(egress.repair_requests.is_empty());
        assert_eq!(egress.runtime_bytes, initial);
        for (sender, ssrc) in [(1, first_ssrc), (2, second_ssrc)] {
            egress.retain_original(sender, 131_079, 0, packet(ssrc, 131_079, 5), cleanup_at, 64);
            egress.request_repair(cleanup_at, ssrc, 7);
        }
        egress.cancel_sender_work(1);
        let charged = egress.runtime_bytes;
        egress.clean_repair_requests();
        assert_eq!(
            egress.runtime_bytes,
            charged.saturating_sub(runtime::REPAIR_INDEX_BYTES)
        );
        assert_eq!(egress.retiring[0].repairs.len(), 1);
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
        egress.begin_shutdown();
        assert!(
            egress
                .senders
                .values()
                .all(|sender| sender.requested_repairs.is_empty())
        );
        assert_eq!(egress.runtime_bytes, initial);
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
    }

    #[test]
    fn terminal_sender_reclaims_charged_work_without_resetting_continuing_state() {
        let start = Instant::now();
        let mut egress = repair_egress(start, (REPAIR_MAINTENANCE_BUDGET + 2) * 64);
        let backlog = 8_193;
        egress.max_payload_bytes = backlog;
        let retired_ssrc = egress.senders[&1].ssrc;
        let continuing_ssrc = egress.senders[&2].ssrc;
        for index in 0..=u64::try_from(REPAIR_MAINTENANCE_BUDGET).unwrap() {
            let mut packet = vec![0x80, 111];
            packet.extend_from_slice(&wire_u16(index).to_be_bytes());
            packet.extend_from_slice(&0_u32.to_be_bytes());
            packet.extend_from_slice(&retired_ssrc.to_be_bytes());
            packet.push(7);
            egress.retain_original(1, index, 0, packet, start, 64);
        }
        let write = |sequence, payload| RtpWrite {
            sequence,
            timestamp: 0,
            marker: false,
            payload: vec![payload].into(),
            extensions: Vec::new(),
        };
        for sequence in 0..u64::try_from(backlog).unwrap() {
            egress
                .admit(start, "audio", write(sequence.saturating_add(257), 7))
                .unwrap();
        }
        assert_eq!(egress.queued_packets, backlog);
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
        let before = (
            egress.runtime_bytes,
            egress.queued_packets,
            egress.queued_payload_bytes,
            egress.queued_transport_bytes,
        );
        let input = write(0, 8);
        let pointer = input.payload.as_ptr();
        let (error, returned) = egress.admit(start, "other", input).unwrap_err();
        assert_eq!(error, WriteError::WouldBlock);
        assert_eq!(returned.payload.as_ptr(), pointer);
        assert_eq!(
            (
                egress.runtime_bytes,
                egress.queued_packets,
                egress.queued_payload_bytes,
                egress.queued_transport_bytes
            ),
            before
        );
        assert_eq!(egress.senders[&2].queue.capacity(), 0);
        let mut continuing_packet = vec![0x80, 111, 0, 9, 0, 0, 0, 0];
        continuing_packet.extend_from_slice(&continuing_ssrc.to_be_bytes());
        continuing_packet.push(8);
        egress.retain_original(2, 9, 0, continuing_packet, start, 64);
        egress.request_repair(start, retired_ssrc, 7);
        egress.request_repair(start, continuing_ssrc, 9);
        egress.observe_receipt(
            start,
            crate::rtcp::ReportReceipt {
                ssrc: retired_ssrc,
                highest_sequence: 256,
            },
        );
        let continuing = egress.senders.get_mut(&2).unwrap();
        continuing.next_rtx_sequence = 77;
        continuing.highest_sequence = Some(100);
        continuing.committed_packets = 8;
        let twcc = egress.next_twcc;
        let queued_bytes = egress.queued_payload_bytes;
        egress.retire_sender(1);
        assert_eq!(egress.stats().1.len(), 1);
        assert_eq!(egress.stats().1[0].ssrc, continuing_ssrc);
        assert!(egress.has_issued_ssrc(retired_ssrc));
        assert!(egress.has_issued_ssrc(continuing_ssrc));
        assert!(egress.poll_event(start).is_none());
        assert_eq!(
            egress
                .admit(
                    start,
                    "audio",
                    RtpWrite {
                        sequence: 900,
                        timestamp: 0,
                        marker: false,
                        payload: vec![7].into(),
                        extensions: Vec::new(),
                    }
                )
                .unwrap_err()
                .0,
            WriteError::UnknownStream
        );
        egress.request_repair(start, retired_ssrc, 8);
        assert_eq!(egress.repair_requests.len(), 2);
        assert_eq!(
            egress.queued_payload_bytes, queued_bytes,
            "unfinished buffers stay charged"
        );
        egress.clean_retired(start);
        assert_eq!(
            egress.queued_packets,
            backlog.checked_sub(REPAIR_MAINTENANCE_BUDGET).unwrap(),
            "retirement yields after one work quantum"
        );
        assert!(egress.next_deadline(start).is_some_and(|at| at <= start));
        let cleanup_work = backlog
            .checked_add(REPAIR_MAINTENANCE_BUDGET)
            .unwrap()
            .checked_add(3)
            .unwrap();
        for _ in 1..cleanup_work.div_ceil(REPAIR_MAINTENANCE_BUDGET) {
            egress.clean_retired(start);
        }
        egress.clean_repair_requests();
        assert!(egress.retiring.is_empty());
        assert_eq!(egress.queued_payload_bytes, 0);
        assert_eq!(egress.queued_transport_bytes, 0);
        assert_eq!(egress.queued_packets, 0);
        assert_eq!(egress.retained_bytes, 64);
        assert_eq!(egress.retained_expiry.len(), 1);
        assert_eq!(
            egress.repair_requests.first_key_value().map(|(_, key)| key),
            Some(&RetainedKey {
                sender: 2,
                index: 9
            })
        );
        assert_eq!(egress.senders[&2].requested_repairs.len(), 1);
        let continuing = &egress.senders[&2];
        assert_eq!(continuing.next_rtx_sequence, 77);
        assert_eq!(continuing.highest_sequence, Some(100));
        assert_eq!(continuing.committed_packets, 8);
        assert_eq!(egress.next_twcc, twcc);

        for sequence in 101..=357 {
            egress
                .admit(
                    start,
                    "other",
                    RtpWrite {
                        sequence,
                        timestamp: 0,
                        marker: false,
                        payload: vec![8].into(),
                        extensions: Vec::new(),
                    },
                )
                .unwrap();
        }
        let charged = egress.queued_transport_bytes;
        egress.senders.get_mut(&2).unwrap().active = false;
        egress.cancel_sender_work(2);
        assert!(egress.senders[&2].queue.is_empty());
        assert_eq!(egress.queued_transport_bytes, charged);
        let original = RetainedKey {
            sender: 2,
            index: 9,
        };
        assert!(egress.requested_repair(original).is_none());
        egress.request_repair(start, continuing_ssrc, 9);
        assert!(egress.requested_repair(original).is_none());
        egress.senders.get_mut(&2).unwrap().active = true;
        egress
            .admit(
                start,
                "other",
                RtpWrite {
                    sequence: 358,
                    timestamp: 0,
                    marker: false,
                    payload: vec![9].into(),
                    extensions: Vec::new(),
                },
            )
            .unwrap();
        egress.request_repair(start, continuing_ssrc, 9);
        let requested = egress.requested_repair(original).unwrap();
        assert!(
            egress
                .repair_requests
                .first_key_value()
                .is_some_and(|(&id, _)| id < requested)
        );
        egress.clean_repair_requests();
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));
        assert_eq!(egress.requested_repair(original), Some(requested));
        assert_eq!(
            egress.repair_requests.first_key_value(),
            Some((&requested, &original))
        );
        egress.clean_retired(start);
        assert_eq!(egress.queued_packets, 2);
        assert_eq!(egress.senders[&2].queue.len(), 1);
        assert!(!egress.retiring.is_empty());
        for _ in 0..3 {
            egress.clean_retired(start);
        }
        assert!(egress.retiring.is_empty());
        assert_eq!(egress.queued_packets, 1);
        assert_eq!(egress.queued_payload_bytes, 1);
        assert_eq!(
            egress.senders[&2]
                .queue
                .front()
                .unwrap()
                .media
                .payload
                .as_ref(),
            &[9]
        );
        assert_eq!(egress.retained_bytes, 64);
        assert_eq!(egress.requested_repair(original), Some(requested));
        assert_eq!(egress.next_twcc, twcc);
        assert_eq!(egress.senders[&2].next_rtx_sequence, 77);
        assert_eq!(egress.runtime_bytes, runtime_owned_bytes(&egress));

        egress.finish_repair_request(requested, original);
        egress.next_repair_request = Some(u64::MAX);
        egress.request_repair(start, continuing_ssrc, 9);
        let last = egress.requested_repair(original).unwrap();
        assert_eq!(last.id, u64::MAX);
        egress.finish_repair_request(last, original);
        egress.request_repair(start, continuing_ssrc, 9);
        assert!(egress.repair_requests.is_empty());
    }

    #[test]
    fn idle_tick_cannot_hide_a_newly_eligible_queued_primary() {
        let start = Instant::now();
        let mut egress = audio_egress(start);
        egress.set_desired_bitrate(Some(MediaPayloadBitrate::from_bps(2_000_000)));
        egress
            .update_controller(start, Some((1, true)), &[], Duration::ZERO, false, 0)
            .unwrap();
        egress
            .admit(
                start,
                "audio",
                RtpWrite {
                    sequence: 0,
                    timestamp: 0,
                    marker: false,
                    payload: vec![0; 128].into(),
                    extensions: Vec::new(),
                },
            )
            .unwrap();
        // Match the initial burst in the committed transport feedback trace.
        let mut flight = 0;
        for _ in 0..4 {
            assert_eq!(
                egress.controller.ready(Duration::ZERO, flight, 540),
                Readiness::Ready
            );
            flight += 540;
            egress
                .controller
                .commit_send(Duration::ZERO, 540, flight, false);
        }
        assert!(!egress.begin_send(start + Duration::from_millis(10), flight));
        let tick = Duration::from_millis(20);
        let bytes = egress.next_packet_transport_bytes(start + tick).unwrap();
        assert!(matches!(
            egress.controller.ready(tick, flight, bytes),
            Readiness::Pacing { .. }
        ));
        assert!(egress.begin_send(start + tick, flight));
        assert_eq!(
            egress.controller.ready(tick, flight, bytes),
            Readiness::Ready
        );
        assert_eq!(
            egress.controller.diagnostics().charged_bytes,
            u128::from(flight)
        );
    }

    #[test]
    fn admitted_queue_age_drains_native_media_without_changing_estimate() {
        let start = Instant::now();
        let mut egress = audio_egress(start);
        egress
            .update_controller(start, Some((1, true)), &[], Duration::ZERO, false, 0)
            .unwrap();
        let configured_rate = egress.controller.snapshot().pacing_transport_rate;
        let nominal = egress.bandwidth_estimate;
        for sequence in 0..4 {
            egress
                .admit(
                    start,
                    "audio",
                    RtpWrite {
                        sequence,
                        timestamp: 0,
                        marker: false,
                        payload: vec![0; 128].into(),
                        extensions: Vec::new(),
                    },
                )
                .unwrap();
        }
        egress
            .update_controller(
                start + Duration::from_millis(1_995),
                None,
                &[],
                Duration::ZERO,
                false,
                0,
            )
            .unwrap();
        let required = u64::try_from(egress.queued_transport_bytes).unwrap() * 1_600;
        assert_eq!(egress.controller.snapshot().pacing_transport_rate, required);
        assert_eq!(egress.envelope.unwrap().pacing_transport_rate, required);
        assert_eq!(egress.bandwidth_estimate, nominal);
        assert_eq!(egress.controller.diagnostics().charged_bytes, 0);
        egress.discard_pending("audio").unwrap();
        assert_eq!(
            egress.controller.snapshot().pacing_transport_rate,
            configured_rate
        );
        assert_eq!(egress.queue_enqueued_time_sum, 0);
    }

    #[test]
    fn queue_age_excludes_congestion_pause_and_averages_admission_times() {
        let start = Instant::now();
        let mut egress = audio_egress(start);
        egress
            .update_controller(start, Some((1, true)), &[], Duration::ZERO, false, 0)
            .unwrap();
        let configured_rate = egress.controller.snapshot().pacing_transport_rate;
        let write = |sequence| RtpWrite {
            sequence,
            timestamp: 0,
            marker: false,
            payload: vec![0; 128].into(),
            extensions: Vec::new(),
        };
        egress.admit(start, "audio", write(0)).unwrap();
        let window = egress.envelope.unwrap().max_rtp_bytes_in_flight;
        egress
            .update_controller(
                start + Duration::from_millis(10),
                None,
                &[],
                Duration::ZERO,
                false,
                window,
            )
            .unwrap();
        let resumed = start + Duration::from_secs(10);
        egress
            .update_controller(resumed, None, &[], Duration::ZERO, false, 0)
            .unwrap();
        assert_eq!(
            egress.controller.snapshot().pacing_transport_rate,
            configured_rate
        );
        egress.admit(resumed, "audio", write(1)).unwrap();
        egress
            .update_controller(
                resumed + Duration::from_millis(1_989),
                None,
                &[],
                Duration::ZERO,
                false,
                0,
            )
            .unwrap();
        let required =
            u64::try_from(u128::try_from(egress.queued_transport_bytes).unwrap() * 8_000 / 6)
                .unwrap();
        assert_eq!(egress.controller.snapshot().pacing_transport_rate, required);
    }

    #[test]
    fn same_route_hint_and_queue_changes_preserve_spent_pacer_service() {
        let start = Instant::now();
        let mut egress = audio_egress(start);
        egress.set_desired_bitrate(Some(MediaPayloadBitrate::from_bps(2_000_000)));
        egress
            .update_controller(start, Some((1, true)), &[], Duration::ZERO, false, 0)
            .unwrap();
        assert_eq!(egress.controller.prepare_padding(Duration::ZERO), Some(187));
        egress
            .controller
            .commit_send(Duration::ZERO, 200, 200, true);
        egress.set_desired_bitrate(None);
        egress
            .update_controller(
                start + Duration::from_millis(1),
                Some((1, false)),
                &[],
                Duration::ZERO,
                false,
                0,
            )
            .unwrap();
        egress.discard_pending("audio").unwrap();
        egress.set_desired_bitrate(Some(MediaPayloadBitrate::from_bps(3_000_000)));
        let resumed = start + Duration::from_millis(2);
        egress
            .update_controller(resumed, Some((1, true)), &[], Duration::ZERO, false, 0)
            .unwrap();
        assert_eq!(egress.controller.diagnostics().charged_bytes, 200);
        assert!(
            egress
                .controller
                .next_deadline(resumed.duration_since(start), None, Some((0, 200)))
                .unwrap()
                > resumed.duration_since(start)
        );
        assert_eq!(egress.test_initial_probe_started_at(), Some(start));
    }

    #[test]
    fn receiver_progress_is_sender_associated_bounded_and_wrap_safe() {
        let start = Instant::now();
        let mut egress = audio_egress(start);
        let ssrc = egress.senders[&1].ssrc;
        // Local writes and commits are not receiver confirmation.
        egress.senders.get_mut(&1).unwrap().committed_packets = 100;
        assert!(egress.poll_event(start).is_none());
        egress.observe_receipt(
            start,
            crate::rtcp::ReportReceipt {
                ssrc: ssrc ^ 1,
                highest_sequence: 99,
            },
        );
        assert!(egress.poll_event(start).is_none());
        for (millis, sequence) in (0..).zip([u32::MAX - 1, u32::MAX, 0, 2, 1, 2]) {
            egress.observe_receipt(
                start + Duration::from_millis(millis),
                crate::rtcp::ReportReceipt {
                    ssrc,
                    highest_sequence: sequence,
                },
            );
        }
        for rate in [64_000, 128_000, 96_000] {
            egress.update_estimate(rate);
        }
        assert!(
            matches!(egress.poll_event(start), Some(Event::BandwidthEstimate(rate))
            if rate.as_bps() == 96_000)
        );
        assert!(
            matches!(egress.poll_event(start), Some(Event::ReceiverReport(report))
            if report.mid.as_ref() == "audio" && report.ssrc == ssrc
                && report.arrival == start + Duration::from_millis(3)
                && report.extended_highest_sequence == 2)
        );
        assert!(
            egress.poll_event(start).is_none(),
            "reports coalesce into one fact per sender"
        );
        egress.observe_receipt(
            start,
            crate::rtcp::ReportReceipt {
                ssrc,
                highest_sequence: u32::MAX,
            },
        );
        assert!(
            egress.poll_event(start).is_none(),
            "a delayed old report cannot reverse progress"
        );
        let receipt = crate::rtcp::ReportReceipt {
            ssrc,
            highest_sequence: 3,
        };
        egress.observe_receipt(start, receipt);
        assert_eq!(egress.report_ready.len(), 1);
        egress.retire_sender(1);
        assert!(egress.report_ready.is_empty());
        egress.observe_receipt(start, receipt);
        assert!(egress.poll_event(start).is_none());
    }

    #[test]
    fn canonical_sender_report_projects_the_committed_offset_across_wrap() {
        let start = Instant::now();
        let mut egress = audio_egress(start);
        let sender = egress.senders.values_mut().next().unwrap();
        sender.latest_rtp = Some(u64::from(u32::MAX) - 5);
        sender.canonical_offset = Some(u32::MAX - 8);
        // Media kept advancing while the report clock was unavailable.
        // The previous report alone would put the next one a cycle behind.
        sender.highest_sender_report = Some(3);
        let time = crate::SenderReportTime {
            opus_rtp: 12,
            video_rtp: 22,
            ntp_seconds: 0,
            ntp_fraction: 0x8000_0000,
        };
        let (extended, wire) = canonical_report(sender, time).unwrap();
        assert_eq!(extended, (1u64 << 32) + 3);
        assert_eq!(&wire[8..20], &[0, 0, 0, 0, 128, 0, 0, 0, 0, 0, 0, 3]);
        sender.highest_sender_report = Some(extended + 1);
        assert!(canonical_report(sender, time).is_none());
    }
}
