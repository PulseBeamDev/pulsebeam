use crate::control::native::handoff::{EndpointHandoff, Fact};
#[cfg(test)]
mod fabric_tests;
mod native_data;
mod native_receiver;
mod native_rtp;
#[cfg(test)]
mod topic_tests;
use crate::media::{Direction, MediaKind, Mid, Ssrc};
use ahash::{HashMap, HashMapExt};
use pulsebeam_rtc::{DataChannelEvent, Event};
#[cfg(test)]
use pulsebeam_runtime::net;
use pulsebeam_runtime::time::Instant;
use std::time::Duration;

#[cfg(test)]
use crate::SocketId;
use crate::control::{NegotiatedResources, controller::SignalingProtocol};
use crate::entity::{self, PublicationKey, TrackKind};
use crate::keys::PublicationLifetime;
use crate::log::{LogCtx, plog_info};
use crate::participant::downstream::{PictureSelection, SlotConfig, VideoOutput};
use crate::participant::effect::ParticipantEffect;
use crate::socket::events::PipelineSinkRef;

use crate::participant::{
    batcher::UdpWork,
    downstream::Downstream,
    transport::{RtcDriver, SdpSender, TransportPollOutput},
    upstream::{MAX_UPSTREAM_SLOT_PER_TYPE, Upstream, UpstreamSlotKey},
};
use crate::rtp::fabric_egress::{AdmissionError, CandidatePacket, SenderLeg, SourceMetadata};
use crate::rtp::fabric_ingress::RtpIngress;
use crate::track::{self, Track};

const SLOW_POLL_INTERVAL: Duration = Duration::from_millis(100);
const POLL_WORK_BUDGET: usize = 256;
const PACKETS_PER_TURN: usize = 4;
const PACKET_WORK: usize = POLL_WORK_BUDGET.div_ceil(PACKETS_PER_TURN);
const NATIVE_PREPARATION_BUDGET: usize = 32;

#[derive(thiserror::Error, Debug)]
pub enum DisconnectReason {
    #[error("RTC connection closed: {0:?}")]
    RtcClosed(pulsebeam_rtc::CloseReason),
    #[error("Native signaling input error")]
    SignalingInput,
    #[error("Native signaling output error")]
    SignalingOutput,
    #[error("Native signaling channel closed")]
    SignalingClosed,
    #[error("Exceeded upstream SDP track limit ({MAX_UPSTREAM_SLOT_PER_TYPE} per media kind)")]
    TooManyUpstreamTracks,
}

pub struct EndpointRtc {
    pub(crate) connection: pulsebeam_rtc::RtcConnection,
    pub(crate) sdp: Option<pulsebeam_rtc::SessionInfo>,
    pub(super) native_control: Option<pulsebeam_rtc::UdpRtpControlStream>,
}

impl From<pulsebeam_rtc::AcceptedConnection> for EndpointRtc {
    fn from(accepted: pulsebeam_rtc::AcceptedConnection) -> Self {
        Self {
            connection: accepted.connection,
            sdp: Some(accepted.session),
            native_control: None,
        }
    }
}

impl
    From<(
        pulsebeam_rtc::RtcConnection,
        pulsebeam_rtc::UdpRtpControlStream,
    )> for EndpointRtc
{
    fn from(
        (connection, control): (
            pulsebeam_rtc::RtcConnection,
            pulsebeam_rtc::UdpRtpControlStream,
        ),
    ) -> Self {
        Self {
            connection,
            sdp: None,
            native_control: Some(control),
        }
    }
}

pub struct ConnectionConfig {
    pub scope: entity::ConnectionScope,
    pub participant_id: entity::ParticipantId,
    pub connection_id: entity::ConnectionId,
    pub profile: SignalingProtocol,
    pub authorization_expiry: pulsebeam_core::auth::AuthorizationExpiry,
    pub rtc: EndpointRtc,
    pub resources: NegotiatedResources,
}

impl std::fmt::Debug for ConnectionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionConfig")
            .field("connection_id", &self.connection_id)
            .field("profile", &self.profile)
            .finish_non_exhaustive()
    }
}

struct FabricRtpOutput {
    leg: SenderLeg,
    source: SourceMetadata,
}

type InstalledSources = arrayvec::ArrayVec<
    (crate::fabric::RtpSourceEncoding, crate::fabric::Source),
    { crate::track::MAX_SIMULCAST_LAYERS },
>;

struct BoundFabricIngress {
    publisher: crate::fabric::Publisher,
    lifetime: PublicationLifetime,
    ingress: RtpIngress,
    waiters: crate::fabric::RepairWaiters<{ crate::fabric::MAX_BRANCHES }>,
    clock: Option<crate::rtp::publisher_clock::PublisherClock>,
    datagram_clock: Option<crate::rtp::publisher_clock::DatagramClock>,
    refresh: Option<crate::fabric::FabricRefresh>,
    geometry_refresh_at: Option<Instant>,
    direct_refresh: Option<crate::fabric::RefreshInbox>,
    loss_measurement: FabricLossMeasurement,
}

#[derive(Default)]
enum FabricLossMeasurement {
    #[default]
    Continuous,
    AwaitingPrimary,
    ResumedAt(u16),
}

impl FabricLossMeasurement {
    fn observe_primary(&mut self, sequence: u16) {
        if matches!(self, Self::AwaitingPrimary) {
            *self = Self::ResumedAt(sequence);
        }
    }

    fn admits(&mut self, sequence: u16) -> bool {
        match *self {
            Self::Continuous => true,
            Self::ResumedAt(first) if sequence.wrapping_sub(first) < (1 << 15) => {
                *self = Self::Continuous;
                true
            }
            Self::AwaitingPrimary | Self::ResumedAt(_) => false,
        }
    }
}

impl BoundFabricIngress {
    fn publication(&self) -> PublicationKey {
        self.publisher.origin().publication()
    }

    fn active(&self, native: &native_rtp::NativeRtp, whip: bool) -> bool {
        self.publisher.origin().is_live()
            && (whip
                || native.admits_ingress(
                    self.ingress.primary_ssrc(),
                    self.publication(),
                    self.lifetime,
                ))
    }

    fn request_refresh(&mut self, now: Instant, transport: &mut RtcDriver) -> bool {
        let sent = self.refresh.as_mut().is_some_and(|refresh| {
            refresh.request(now, |primary| transport.request_fabric_refresh(primary))
        });
        #[cfg(feature = "sim")]
        if sent && self.ingress.emission().profile() == pulsebeam_core::fabric::Profile::H264 {
            crate::sim_metrics::record_routing_counter("fabric_publisher_h264_refresh");
        }
        sent
    }

    fn geometry_refresh_due(&mut self, arrival: Instant) -> bool {
        let Some(due) = self.geometry_refresh_at else {
            self.geometry_refresh_at = arrival.checked_add(Duration::from_millis(500));
            return false;
        };
        if arrival < due {
            return false;
        }
        self.geometry_refresh_at = arrival.checked_add(Duration::from_secs(5));
        true
    }

    fn input(
        &mut self,
        now: Instant,
        rtp: pulsebeam_rtc::AuthenticatedRtp<'_>,
        clock: Option<&mut crate::clock::reference::MediaClock>,
    ) {
        let primary = (!rtp.is_repair).then(|| rtp.wire_header().sequence);
        let Ok(Some(input)) = self.ingress.prepare(rtp) else {
            return;
        };
        if let Some(sequence) = primary {
            self.loss_measurement.observe_primary(sequence);
        }
        let _ = self.admit(now, &input, clock);
    }

    fn admit(
        &mut self,
        now: Instant,
        input: &crate::rtp::fabric_ingress::MediaIngress<'_>,
        clock: Option<&mut crate::clock::reference::MediaClock>,
    ) -> Result<(), pulsebeam_core::fabric::media_source::Rejected> {
        use pulsebeam_core::fabric::{
            WireError,
            media_source::{Admission, Rejected},
        };
        let reference = clock.and_then(|clock| clock.now(now));
        let admission = self.ingress.admit(input, now, |arrival, timestamp| {
            if let Some(clock) = &self.datagram_clock {
                return clock.timestamp(now);
            }
            let Some(clock) = &mut self.clock else {
                return timestamp;
            };
            clock.sync_host_reference(now, reference.as_ref());
            let sample = clock.assign_sample(0, timestamp, arrival, now);
            sample.timestamp
        });
        let packet = match admission {
            Ok(Admission::Padding {
                sequence,
                arrival,
                first: true,
            }) => {
                self.publisher.padding(sequence, Instant::from_std(arrival));
                return Ok(());
            }
            Ok(Admission::Media {
                first: true,
                packet,
                ..
            }) => packet,
            Ok(Admission::Media {
                first: false,
                packet,
                ..
            }) if input.is_repair() => {
                self.waiters.complete(now, &packet);
                return Ok(());
            }
            Ok(_) => return Ok(()),
            Err(reason) if self.ingress.is_fenced() => {
                self.publisher.fence();
                return Err(reason);
            }
            Err(reason @ Rejected::Wire(WireError::Oversize)) => {
                #[cfg(feature = "sim")]
                crate::sim_metrics::record_routing_counter("fabric_rtp_ingress_oversize");
                metrics::counter!("participant_fabric_ingress_reject", "reason" => "oversize")
                    .increment(1);
                return Err(reason);
            }
            Err(reason) => return Err(reason),
        };
        self.publisher
            .publish_rtp(packet, self.ingress.primary_ssrc());
        Ok(())
    }
}

/// Exclusive media execution for one participant connection incarnation.
pub struct Connection {
    // Hot: touched on every packet
    transport: RtcDriver,
    pub(crate) wake: std::task::Waker,
    pub(crate) media_clock: Option<crate::clock::reference::MediaClock>,
    pub(crate) fabric: Option<crate::fabric::Control>,
    downstream: Downstream,
    // Warm: touched per poll cycle
    upstream: Upstream,
    sdp_senders: HashMap<Mid, (SdpSender, pulsebeam_app::owner::Activation)>,
    negotiated: NegotiatedResources,
    signaling_profile: SignalingProtocol,
    media_ingress: HashMap<u32, Box<BoundFabricIngress>>,
    media_egress: std::collections::BTreeMap<Mid, FabricRtpOutput>,
    direct_rtp: Option<super::direct_rtp::Inbox>,
    pub(crate) participant_id: entity::ParticipantId,
    pub(crate) connection_id: entity::ConnectionId,

    native_data: native_data::NativeData,
    native_execution: native_data::NativeExecution,
    native_preparation_budget: usize,
    native_receivers: native_receiver::NativeReceivers,
    native_rtp: native_rtp::NativeRtp,

    // Cold: touched rarely
    disconnect_reason: Option<DisconnectReason>,
    native_handoff: Option<EndpointHandoff>,
    native_terminal: bool,
    web_resource_channel: Option<pulsebeam_rtc::DataChannelInstallation>,
    web_resource_sequence: u16,
    authorization_expiry: pulsebeam_core::auth::AuthorizationExpiry,
    authorization_revision: u64,
    last_slow_poll: Instant,
    pub(crate) scope: entity::ConnectionScope,
}

#[must_use]
pub(crate) struct EndpointTurn {
    pub(crate) udp: UdpWork,
    pub(crate) deadline: Option<Instant>,
}

pub(crate) enum DirectInput {
    Member(
        Option<crate::fabric::RtpSourceEncoding>,
        Box<crate::fabric::subscriber::Attempt>,
    ),
    Import(crate::fabric::Match),
    Local(Option<crate::fabric::RtpSourceEncoding>),
    Link,
}

impl Connection {
    pub(crate) fn new(
        mut cfg: ConnectionConfig,
        wake: std::task::Waker,
    ) -> (Self, super::transport::Ingress) {
        let rtc = cfg.rtc;
        let ctx = LogCtx {
            connection_id: cfg.connection_id,
        };
        let native_handoff = cfg.resources.native_handoff.take();
        if let Some(handoff) = &native_handoff {
            handoff.bind_wake(&wake);
        }
        let now = Instant::now();
        #[cfg(feature = "sim")]
        let sim_span = tracing::info_span!("peer", connection_id = %cfg.connection_id);
        let (transport, ingress) = RtcDriver::new(
            wake.clone(),
            rtc,
            now,
            #[cfg(feature = "sim")]
            sim_span,
        );
        let mut participant = Self {
            transport,
            wake,
            media_clock: None,
            fabric: None,
            participant_id: cfg.participant_id,
            connection_id: cfg.connection_id,
            upstream: Upstream::new(ctx),
            sdp_senders: HashMap::new(),
            negotiated: cfg.resources,
            signaling_profile: cfg.profile,
            media_ingress: HashMap::new(),
            media_egress: Default::default(),
            direct_rtp: None,
            downstream: Downstream::new(ctx),
            disconnect_reason: None,
            native_handoff,
            native_terminal: false,
            web_resource_channel: None,
            web_resource_sequence: 0,
            authorization_expiry: cfg.authorization_expiry,
            authorization_revision: 1,
            last_slow_poll: now,
            native_data: native_data::NativeData::default(),
            native_execution: native_data::NativeExecution::default(),
            native_preparation_budget: NATIVE_PREPARATION_BUDGET,
            native_receivers: native_receiver::NativeReceivers::default(),
            native_rtp: native_rtp::NativeRtp::default(),
            scope: cfg.scope,
        };
        #[cfg(feature = "sim")]
        participant
            .downstream
            .video
            .set_simulator_subscriber(cfg.participant_id);
        if participant.negotiated.web_resource_channel.is_some()
            && participant.native_handoff.is_none()
        {
            participant.disconnect(DisconnectReason::SignalingOutput);
        }
        participant.install_sdp_media();
        (participant, ingress)
    }

    fn log_ctx(&self) -> LogCtx {
        LogCtx {
            connection_id: self.connection_id,
        }
    }

    pub(crate) fn apply(
        &mut self,
        events: &mut PipelineSinkRef<'_>,
        effect: ParticipantEffect,
        key: PublicationLifetime,
    ) {
        match effect {
            ParticipantEffect::NativeSourceRemoved {
                publication_id,
                reference,
            } => {
                self.native_source_removed(reference, publication_id, key);
            }
            ParticipantEffect::LocalDemand {
                publication_id,
                active,
            } => {
                if self.native_rtp.source_lifetime(publication_id) == Some(key) {
                    self.reconcile_rtp_demand(publication_id, active);
                }
            }
            ParticipantEffect::TrackPublished { publication_id } => {
                self.retain_media_ingress(|binding| {
                    binding.publication() != publication_id || binding.lifetime == key
                });
                self.native_rtp.bind_source(publication_id, key);
                if let Some((meta, sources)) = self.install_rtp_publication(publication_id, key) {
                    for (encoding, source) in sources {
                        events.source_ready(meta.clone(), encoding, source);
                    }
                }
            }
            ParticipantEffect::TrackUnpublished { publication_id } => {
                self.native_rtp.retire_pictures(publication_id, key);
                self.retain_media_ingress(|binding| {
                    binding.publication() != publication_id || binding.lifetime != key
                });
            }
        }
    }

    pub(crate) fn writes(&mut self) -> &mut super::transport::Writes {
        &mut self.transport.writes
    }

    #[cfg(test)]
    pub(crate) fn bind_tcp_flow(&mut self, flow: crate::ice_tcp::TcpFlow) -> bool {
        self.transport.bind_tcp_flow(flow)
    }

    #[cfg(test)]
    pub(crate) fn staged_handoff(&self) -> Option<super::batcher::Handoff> {
        self.transport.staged_handoff()
    }

    pub(crate) fn authorizes(&self, handoff: super::batcher::Handoff) -> bool {
        handoff
            .scope
            .expires()
            .is_none_or(|at| Instant::now().into_std() < at)
            && self.direct_rtp_authorizes(handoff.scope)
            && self.transport.handoff_pending(handoff.id)
    }

    pub(crate) fn dispatch_staged_media(&mut self) {
        let Some(handoff) = self.transport.staged_handoff() else {
            return;
        };
        let permit = self
            .direct_rtp
            .as_ref()
            .filter(|_| self.authorizes(handoff))
            .and_then(|inbox| inbox.permit(handoff.scope));
        if let Some(submission) = self.transport.dispatch_handoff(handoff, permit)
            && !self.transport.writes.track_flow_frame(
                submission.flow,
                super::batcher::TcpFrame {
                    handoff,
                    grant: submission.grant,
                },
                submission.completion,
            )
        {
            self.transport.resolve_handoff(handoff.id, false);
        }
    }

    fn poll_tcp_receipt(&mut self) {
        let Some(frame) = self.transport.writes.ticket() else {
            return;
        };
        let live = self.authorizes(frame.handoff);
        let mut settled = None;
        self.transport.writes.poll(
            &mut std::task::Context::from_waker(&self.wake),
            |_| live,
            |frame, accepted| settled = Some((frame.handoff.id, accepted)),
        );
        if let Some((id, accepted)) = settled {
            self.transport.resolve_handoff(id, accepted);
        }
    }

    fn tcp_deadline(&self, now: Instant) -> Option<Instant> {
        self.transport
            .writes
            .ticket()?
            .handoff
            .scope
            .expires()
            .map(Instant::from_std)
            .filter(|at| *at > now)
    }

    fn endpoint_owner(&self) -> crate::fabric::EndpointOwner {
        crate::fabric::EndpointOwner {
            wake: self.wake.clone(),
            grant: match &self.native_handoff {
                Some(handoff) => crate::fabric::EndpointGrant::Renewable(handoff.execution_guard()),
                None => crate::fabric::EndpointGrant::Fixed(self.authorization_expiry),
            },
        }
    }

    fn publication_owner(
        &self,
        publication: pulsebeam_core::fabric::cutoff::Guard,
    ) -> Option<crate::fabric::EndpointOwner> {
        if !publication.current(crate::clock::unix_now()) {
            return None;
        }
        let connection = self.native_handoff.as_ref()?.execution_guard();
        Some(crate::fabric::EndpointOwner {
            wake: self.wake.clone(),
            grant: crate::fabric::EndpointGrant::Publication {
                connection,
                publication,
            },
        })
    }

    pub(crate) fn poll_udp_receipt(&mut self) -> bool {
        self.transport.poll_udp_receipt(&self.wake)
    }

    pub(crate) fn take_udp_work(&mut self) -> UdpWork {
        std::mem::take(&mut self.transport.udp_packets)
    }

    #[cfg(test)]
    pub(crate) fn handoff_pending(&self, id: u64) -> bool {
        self.transport.handoff_pending(id)
    }

    fn update_downstream_allocations(&mut self, now: Instant) {
        let receivers = &self.native_receivers;
        self.downstream
            .update_allocations(now, |output, publication| {
                receivers.video_source(output, publication)
            });
        if let Some(inbox) = &self.direct_rtp {
            inbox.publish_viewers(self, native_data::unix_now());
        }
    }

    fn refresh_video(&mut self, now: Instant, request: Option<crate::media::KeyframeRequest>) {
        let Some(inbox) = &self.direct_rtp else {
            return;
        };
        if !self.fabric_io_authorized() {
            return;
        }
        let unix_now = native_data::unix_now();
        self.downstream
            .video
            .refresh_video(now, request, |output, stream| {
                let Some(authority) = inbox.refresh_match(output, stream, unix_now) else {
                    return false;
                };
                if let Some(reference) = authority.grant().target().receiver
                    && (self.native_execution.is_fenced(reference)
                        || !self.native_receivers.active_match(reference, authority))
                {
                    return false;
                }
                match request {
                    Some(req) => authority.request_picture(req.kind, None),
                    None => authority.request_acquisition(),
                }
            });
    }

    fn slow_deadline(&self) -> Option<Instant> {
        if self.upstream.has_monitors()
            || self.native_rtp.has_monitors()
            || self.native_data.stats_pending
            || self.downstream.video.has_slots()
            || self.transport.has_tcp_flows()
        {
            self.last_slow_poll.checked_add(SLOW_POLL_INTERVAL)
        } else {
            None
        }
    }

    fn poll_slow(&mut self, now: Instant) {
        self.transport.reap_closed_tcp();
        // Measure before allocating: the monitors produce this tick's numbers,
        // and running the allocator first would decide against last tick's.
        self.upstream.poll_slow(now);
        self.native_rtp.poll_stats(&mut self.upstream, now);
        self.native_data.poll_stats(now);
        self.update_downstream_allocations(now);
        self.refresh_video(now, None);
        self.transport
            .set_desired_bitrate(self.downstream.desired_bitrate());
    }

    pub(crate) fn turn(&mut self, now: Instant, events: &mut PipelineSinkRef<'_>) -> EndpointTurn {
        self.observe_native_authority();
        drop(self.settle_direct_installs());
        let mut turn = EndpointTurn {
            udp: UdpWork::default(),
            deadline: None,
        };
        self.poll_tcp_receipt();
        if self.transport.writes.frame_pending() {
            turn.deadline = self.tcp_deadline(now);
            return turn;
        }
        if !self.poll_udp_receipt() {
            return turn;
        }

        let refresh = self.poll_direct_refreshes(now);
        let direct = self.drain_direct_rtp(now);
        turn.deadline = self
            .poll(now, events)
            .into_iter()
            .chain(direct)
            .chain(refresh)
            .min();
        if self.transport.staged_handoff().is_some() {
            self.dispatch_staged_media();
            // Register the receipt wake before yielding the protected work. An
            // immediate refusal or completion instead needs a continuation.
            self.poll_tcp_receipt();
            turn.deadline = self.tcp_deadline(now);
            if !self.transport.writes.frame_pending() && self.poll_udp_receipt() {
                self.wake.wake_by_ref();
            }
        }
        turn.udp = self.take_udp_work();
        turn
    }

    fn poll(&mut self, now: Instant, events: &mut PipelineSinkRef<'_>) -> Option<Instant> {
        // A disconnect can be observed while work for this participant is still
        // queued, so poll can be re-entered after it has already exited.
        if self.transport.is_exited() {
            return None;
        }

        // Attribute interleaved RTC traces once per turn without borrowing self.
        #[cfg(feature = "sim")]
        let sim_span = self.transport.sim_span.clone();
        #[cfg(feature = "sim")]
        let _sim_guard = sim_span.enter();

        if let Some(clock) = &mut self.media_clock {
            clock.refresh();
        }
        self.transport.advance_clock(now);
        self.begin_native_control_turn(now, events);
        // A due egress deadline or a new media handoff can end each drain
        // before quiescence. Admit one datagram before giving egress its turn.
        self.transport.service_ingress_before_drain();
        let mut work_budget = POLL_WORK_BUDGET;
        'turn: loop {
            if work_budget == 0 {
                metrics::counter!("participant_poll_budget_hit").increment(1);
                self.wake.wake_by_ref();
                return None;
            }
            work_budget = work_budget.saturating_sub(1);
            self.observe_native_authority();
            self.poll_resource_datagram();
            while self.transport.ready() {
                if work_budget == 0 {
                    continue 'turn;
                }
                work_budget = work_budget.saturating_sub(1);
                // RTC commits control and SCTP on poll. Wait before taking another
                // output rather than overflowing the selected TCP writer.
                if !self.transport.poll_tcp_capacity(&self.wake) {
                    break;
                }
                let (output, observed_rtp) = self.poll_transport();
                // The wire observer runs before RTC deduplication and queue limits.
                // Charge even padding or a refused attempt, once per poll.
                if observed_rtp
                    || matches!(&output, TransportPollOutput::Event(event)
                    if matches!(**event, Event::Rtp { .. } | Event::DataChannel(DataChannelEvent::Message { .. })))
                {
                    work_budget = work_budget.saturating_sub(PACKET_WORK - 1);
                }
                match output {
                    TransportPollOutput::Pending => {
                        if self.transport.staged_handoff().is_none() {
                            self.wake.wake_by_ref();
                        }
                        return None;
                    }
                    TransportPollOutput::Idle | TransportPollOutput::Transmit => {}
                    TransportPollOutput::Event(event) => {
                        self.handle_event(self.transport.clock(), *event, events);
                    }
                    TransportPollOutput::Closed(reason) => {
                        self.disconnect(DisconnectReason::RtcClosed(reason));
                        events.exit();
                        return None;
                    }
                }
            }

            let now = self.transport.clock();
            let slow = self.slow_deadline();
            if let Some(at) = slow.filter(|at| *at <= now) {
                self.poll_slow(now);
                // Skip idle intervals without shifting the sampling phase on resume.
                self.last_slow_poll = now
                    .saturating_duration_since(at)
                    .as_nanos()
                    .checked_rem(SLOW_POLL_INTERVAL.as_nanos())
                    .and_then(|ns| u64::try_from(ns).ok())
                    .and_then(|ns| now.checked_sub(Duration::from_nanos(ns)))
                    .unwrap_or(now);
                continue;
            }

            // A ready RTC left the drain on TCP pressure. Preserve maintenance
            // deadlines without feeding more ingress into the blocked writer.
            if !self.transport.ready() && self.transport.has_pending_ingress() {
                self.transport.receive_pending();
                continue;
            }

            if self.downstream.dirty_allocation {
                self.update_downstream_allocations(now);
                self.transport
                    .set_desired_bitrate(self.downstream.desired_bitrate());
                self.refresh_video(now, None);
                continue;
            }

            let pictures = if self.native_rtp.has_monitors() && self.fabric_io_authorized() {
                self.poll_pictures(now)
            } else {
                None
            };
            let deadline = self
                .transport
                .deadline()
                .into_iter()
                .chain(pictures)
                .chain(slow)
                .chain(self.native_data.deadline())
                .chain(self.native_receivers.deadline())
                .min();

            if self
                .native_handoff
                .as_mut()
                .is_some_and(EndpointHandoff::commands_pending)
            {
                self.wake.wake_by_ref();
            }
            return deadline;
        }
    }

    fn begin_native_control_turn(&mut self, now: Instant, events: &mut PipelineSinkRef<'_>) {
        self.native_preparation_budget = NATIVE_PREPARATION_BUDGET;
        if self
            .native_handoff
            .as_ref()
            .is_some_and(EndpointHandoff::failed)
        {
            self.disconnect(DisconnectReason::SignalingOutput);
            return;
        }
        self.evaluate_native_preparations(events);
        self.expire_native_data(now, events);
    }

    pub(crate) fn retire_fabric_rtp_scope(
        &mut self,
        scope: pulsebeam_rtc::MediaScope,
        active_mid: Option<Mid>,
    ) {
        if let Some(mid) = active_mid {
            self.downstream.video.retire_fabric_selection(mid);
        }
        self.transport.retire_fabric_rtp_scope(scope);
    }

    pub(crate) fn discard_pending_fabric_rtp(&mut self, scope: pulsebeam_rtc::MediaScope) -> bool {
        self.transport.discard_pending_fabric_rtp(scope)
    }

    pub(crate) fn attach_fabric_rtp_output(
        &mut self,
        mut leg: SenderLeg,
        source: SourceMetadata,
    ) -> bool {
        let output = leg.output();
        if !self.fabric_io_authorized()
            || self.media_egress.len() >= crate::fabric::MAX_BRANCHES
            || self.media_egress.contains_key(&output.mid)
            || self.transport.bind_fabric_sender(&mut leg).is_none()
        {
            return false;
        }
        self.media_egress
            .insert(output.mid, FabricRtpOutput { leg, source });
        true
    }

    pub(crate) fn whep_rtp_output(
        &self,
        publication: PublicationKey,
        profile: pulsebeam_core::fabric::Profile,
    ) -> Option<(Mid, u32, pulsebeam_rtc::CodecProfile)> {
        if self.signaling_profile != SignalingProtocol::Whep {
            return None;
        }
        let kind = match publication.kind() {
            TrackKind::Audio => MediaKind::Audio,
            TrackKind::Video => MediaKind::Video,
            TrackKind::Data => return None,
        };
        let media = self.negotiated.media_sections().iter().find(|media| {
            media.receive_publication == Some(publication)
                && media.kind == kind
                && media.direction == Direction::SendOnly
        })?;
        if profile == pulsebeam_core::fabric::Profile::Opaque {
            return None;
        }
        let primary = self.transport.stream_tx_ssrc(media.mid)?;
        self.transport
            .direct_rtp_output(media.mid, primary.into(), profile)
    }

    fn initial_output_frame(&self) -> u16 {
        let [a, b, ..] = *self.connection_id.as_bytes();
        u16::from_be_bytes([a, b])
    }

    fn output_timeline(
        &self,
        clock_rate: u32,
    ) -> Option<pulsebeam_endpoint::client::timeline::Timeline<pulsebeam_rtc::MediaScope>> {
        let [.., a, b, c, d, e, f] = *self.connection_id.as_bytes();
        pulsebeam_endpoint::client::timeline::Timeline::new(
            u16::from_be_bytes([a, b]),
            u32::from_be_bytes([c, d, e, f]),
            clock_rate,
            64,
        )
    }

    fn bind_rtp_output(
        &mut self,
        mid: Mid,
        primary: u32,
        emission: crate::fabric::Emission,
        requires_dd: bool,
    ) -> bool {
        use crate::rtp::fabric_egress::{EndpointHints, Mapping, OutputLeg, Vad};
        use crate::rtp::fabric_ingress::AUDIO_LEVEL_URI;
        use pulsebeam_core::fabric::ExtensionKind;
        // A direct packet sender cannot validate a splice or re-packetize
        // an independent picture, even when the client codec is identical.
        if emission.independent_pictures() {
            return false;
        }
        let profile = emission.profile();
        if let Some(output) = self.media_egress.get_mut(&mid) {
            return output.leg.output().primary == Some(primary)
                && self.transport.bind_fabric_sender(&mut output.leg).is_some();
        }
        let Some(form) = self.transport.local_rtp_output_form(mid, primary) else {
            return false;
        };
        let mut mappings = arrayvec::ArrayVec::<_, 2>::new();
        if emission.includes(ExtensionKind::AudioLevel)
            && let Some(id) = self
                .transport
                .fabric_rtp_extension_id(mid, primary, AUDIO_LEVEL_URI)
        {
            mappings.push(Mapping {
                id,
                uri: AUDIO_LEVEL_URI,
                attributes: None,
            });
        }
        if emission.includes(ExtensionKind::DependencyDescriptor)
            && let Some(mapping) = pulsebeam_core::dd::URIS.into_iter().find_map(|uri| {
                Some(Mapping {
                    id: self.transport.fabric_rtp_extension_id(mid, primary, uri)?,
                    uri,
                    attributes: None,
                })
            })
        {
            mappings.push(mapping);
        } else if requires_dd {
            return false;
        }
        let uri = pulsebeam_core::rtp_wire::ABS_CAPTURE_TIME_URI;
        if emission.includes(ExtensionKind::AbsoluteCaptureTime)
            && let Some(id) = self.transport.fabric_rtp_extension_id(mid, primary, uri)
        {
            if mappings
                .try_push(Mapping {
                    id,
                    uri,
                    attributes: None,
                })
                .is_err()
            {
                return false;
            }
        } else if emission.require_capture_time {
            return false;
        }
        let Ok(hints) = EndpointHints::new(profile, form, &mappings) else {
            return false;
        };
        let Some(timeline) = self.output_timeline(emission.clock_rate) else {
            return false;
        };
        let mut leg = SenderLeg::new(
            OutputLeg {
                mid,
                primary: Some(primary),
                max_wire_bytes: usize::from(pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES),
            },
            hints,
            timeline,
        );
        if requires_dd {
            leg = leg.with_required_dd_evidence(self.initial_output_frame());
        }
        if self.signaling_profile == SignalingProtocol::Whep {
            // Only an answer-declared FID permits omitting MID at the wire ceiling.
            if let Some(pair) = self.transport.fabric_rtp_answer_fid(mid, primary) {
                leg = leg.with_answer_fid(pair);
            }
        } else if let Some(pair) = self.ready_fabric_receiver_fid(mid, primary) {
            // The installed receiver already knows both SSRCs. RTC verifies
            // this pair again before omitting MID on a size-limited write.
            leg = leg.with_answer_fid(pair);
        } else if (requires_dd && profile == pulsebeam_core::fabric::Profile::H264)
            || (!requires_dd && profile == pulsebeam_core::fabric::Profile::Av1)
        {
            return false;
        }
        if !requires_dd {
            leg = leg.with_dependency_descriptors(self.initial_output_frame());
        }
        self.attach_fabric_rtp_output(
            leg,
            SourceMetadata {
                vad: Vad::On,
                same_topology: false,
            },
        )
    }

    fn ensure_direct_inbox(&mut self) -> bool {
        let Some(control) = &self.fabric else {
            return false;
        };
        if self.direct_rtp.is_none() {
            let wake = self.wake.clone();
            let Some((sink, subscriber)) =
                control.subscriber(self.connection_id, Some(self.endpoint_owner()))
            else {
                return false;
            };
            self.direct_rtp = Some(super::direct_rtp::Inbox::new(sink, subscriber, wake));
        }

        true
    }

    pub(crate) fn prepare_import(
        &mut self,
        remote: crate::fabric::subscriber::Remote,
        endpoint: crate::socket::endpoint::Control,
    ) {
        let grant = remote.grant();
        if !self.fabric_io_authorized()
            || !grant.is_live()
            || grant.connection() != self.connection_id
        {
            return;
        }
        let emission = remote.format.emission;
        let ready = if let Some((mid, primary, _)) =
            self.direct_native_rtp_output(grant, emission.profile())
        {
            self.bind_rtp_output(mid, primary, emission, self.projects_import(mid, emission))
        } else {
            emission.profile() == pulsebeam_core::fabric::Profile::Opaque
                && self
                    .ready_channel(grant, |expected| expected == remote.format.data_source)
                    .is_some()
        };
        if !ready || !self.ensure_direct_inbox() {
            return;
        }
        if let (Some(control), Some(inbox)) = (&self.fabric, &self.direct_rtp) {
            remote.submit(control.clone(), inbox.sink.clone(), move |authority| {
                endpoint.offer_import(authority)
            });
        }
    }

    fn projects_import(&self, mid: Mid, emission: crate::fabric::Emission) -> bool {
        emission.selects_dd_encoding()
            && (emission.profile() != pulsebeam_core::fabric::Profile::H264
                || self.requests_decode_target(mid))
    }

    pub(crate) fn install_direct_rtp(
        &mut self,
        source: &crate::fabric::Source,
        input: DirectInput,
        grant: crate::fabric::subscriber::Subscriber,
    ) -> bool {
        if grant.connection() != self.connection_id
            || !grant.is_live()
            || !self.fabric_io_authorized()
            || self
                .direct_rtp
                .as_ref()
                .is_some_and(|inbox| inbox.incompatible(&grant))
        {
            return false;
        }
        let emission = source.emission();
        let (selected_encoding, projected_link) = match &input {
            DirectInput::Local(encoding) | DirectInput::Member(encoding, _) => (*encoding, false),
            DirectInput::Link | DirectInput::Import(_) => (None, emission.selects_dd_encoding()),
        };
        let publication = grant.publication();
        let receiver = grant.target().receiver;
        use super::direct_rtp::{Output, Selector};
        let mut picture_primary = None;
        let (mut output, dependency_descriptors, selected) = if let Some(writer) =
            self.direct_native_data_output(&grant, source)
        {
            let Some(timeline) = self.output_timeline(emission.clock_rate) else {
                return false;
            };
            let mut projection = Box::new(crate::rtp::fabric_egress::Projection::new(timeline));
            let described = emission.selects_dd_encoding();
            let descriptors =
                emission.includes(pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor);
            if described {
                projection.require_descriptors(self.initial_output_frame());
            } else if descriptors {
                projection.enable_message_descriptors();
            }
            (Output::Sctp { writer, projection }, descriptors, described)
        } else {
            let endpoint = if receiver.is_some() {
                self.direct_native_rtp_output(&grant, emission.profile())
            } else {
                self.whep_rtp_output(publication, emission.profile())
            };
            let Some((mid, primary, codec)) = endpoint else {
                return false;
            };
            if emission.independent_pictures() {
                if selected_encoding.is_some()
                    || self.media_egress.contains_key(&mid)
                    || codec
                        .independent_video(u16::MAX, u16::MAX)
                        .is_none_or(|video| video.profile() != emission.profile())
                {
                    return false;
                }
                let Some(sender) = self.transport.picture_sender(mid, primary) else {
                    return false;
                };
                picture_primary = Some(primary);
                (Output::Media { mid, sender, codec }, false, false)
            } else {
                let selected = selected_encoding.is_some()
                    || projected_link && self.projects_import(mid, emission);
                if !self.bind_rtp_output(mid, primary, emission, selected) {
                    return false;
                }
                let Some(installed) = self.media_egress.get(&mid) else {
                    return false;
                };
                let Some(sender) = installed.leg.sender() else {
                    return false;
                };
                (
                    Output::Media { mid, sender, codec },
                    // A Link can carry only the protected base. Whole H.264
                    // cannot advertise a dependency graph for absent layers.
                    emission.includes(pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor)
                        && installed.leg.has_dependency_descriptors()
                        && !projected_link,
                    selected,
                )
            }
        };
        if let Some(binding) = self
            .direct_rtp
            .as_ref()
            .and_then(|inbox| inbox.binding(publication, receiver, selected_encoding))
        {
            use crate::fabric::InstallState;
            let authority = binding.authority.clone();
            if binding.output.same_installation(&output)
                && authority.covers(source, &grant)
                && matches!(
                    authority.install_state(),
                    InstallState::Installed | InstallState::Pending
                )
            {
                return true;
            }
            let continuing = authority
                .grant()
                .import_owner()
                .is_some_and(|owner| grant.belongs_to(owner) && owner.is_live());
            self.revoke_direct_rtp(&authority);
            if matches!(output, Output::Sctp { .. }) && !continuing {
                return false;
            }
        }
        if let Output::Sctp { writer, projection } = &mut output
            && !self.resume_channel(&grant, *writer, projection)
        {
            return false;
        }
        if !self.ensure_direct_inbox() {
            return false;
        }
        let (Some(control), Some(inbox)) = (&self.fabric, &mut self.direct_rtp) else {
            return false;
        };
        let authority = match input {
            DirectInput::Member(_, attempt) if attempt.grant().same_grant(&grant) => {
                control.try_install_member(source, &inbox.sink, attempt)
            }
            DirectInput::Import(authority)
                if authority.covers(source, &grant) && grant.imported() =>
            {
                Some(authority)
            }
            DirectInput::Import(_) | DirectInput::Member(..) => None,
            DirectInput::Link | DirectInput::Local(_) => {
                control.try_install(source, &inbox.sink, grant)
            }
        };
        let Some(authority) = authority else {
            return false;
        };
        inbox.install(
            super::direct_rtp::Binding {
                authority,
                output,
                dependency_descriptors,
                selected: selected.then(|| Selector::new(selected_encoding)),
                whole_entry: Default::default(),
                whole_av1: (!selected
                    && emission.profile() == pulsebeam_core::fabric::Profile::Av1)
                    .then(Box::default),
                base: (projected_link
                    && !selected
                    && emission.profile() == pulsebeam_core::fabric::Profile::H264)
                    .then(Default::default),
                units: (!selected
                    && !emission.profile().is_video()
                    && emission
                        .includes(pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor))
                .then(Box::default),
                reported: false,
            },
            &mut self.transport,
            picture_primary,
        )
    }

    #[cfg(test)]
    pub(crate) fn has_direct_whep_rtp(&self, publication: PublicationKey) -> bool {
        self.direct_rtp
            .as_ref()
            .and_then(|inbox| inbox.binding(publication, None, None))
            .is_some()
    }

    pub(crate) fn retire_closed_direct_rtp(
        &mut self,
        grant: &crate::fabric::subscriber::Subscriber,
    ) {
        if let Some(inbox) = self.direct_rtp.as_mut() {
            inbox.retire_context(grant);
        }
        while let Some(authority) = self
            .direct_rtp
            .as_ref()
            .and_then(|inbox| inbox.grant_match(grant))
        {
            self.revoke_direct_rtp(&authority);
        }
        self.retire_paused_channel(grant);
    }

    fn revoke_direct_rtp(&mut self, authority: &crate::fabric::Match) {
        if let Some((scope, output)) = self
            .direct_rtp
            .as_mut()
            .and_then(|inbox| inbox.revoke(authority.id()))
        {
            match output {
                super::direct_rtp::Output::Media { mid, .. } => {
                    let active = self.direct_selected_active(mid, scope).then_some(mid);
                    self.retire_fabric_rtp_scope(scope, active);
                }
                super::direct_rtp::Output::Sctp { writer, projection } => {
                    self.release_channel_supply(authority.grant(), writer, projection);
                }
            }
            self.update_direct_native_receiver(authority, false);
        }
    }

    pub(super) fn submit_channel_entry<'a>(
        &mut self,
        authority: &crate::fabric::Match,
        batch: pulsebeam_rtc::RtpDataBatch,
        mut parents: impl Iterator<Item = &'a crate::fabric::Packet>,
        now: Instant,
    ) -> Result<(), (usize, pulsebeam_rtc::WriteError)> {
        self.transport.advance_clock(now);
        if !self.fabric_io_authorized() || !self.direct_native_rtp_active(authority) {
            return Err((0, pulsebeam_rtc::WriteError::InvalidState));
        }
        self.transport.write_channel_entry(batch, || {
            let unix_now = native_data::unix_now();
            authority.is_live_at(unix_now)
                && !self
                    .native_handoff
                    .as_ref()
                    .is_some_and(EndpointHandoff::execution_stopped)
                && !self.authorization_expiry.is_expired_at(unix_now)
                && parents.next().is_some_and(|packet| packet.usable(now))
        })
    }

    pub(super) fn submit_direct_channel(
        &mut self,
        writer: pulsebeam_rtc::RtpDataChannel,
        packet: pulsebeam_rtc::ChannelPacket<'_>,
        now: Instant,
    ) -> Result<(), pulsebeam_rtc::WriteError> {
        self.transport.advance_clock(now);
        if !self.fabric_io_authorized() {
            return Err(pulsebeam_rtc::WriteError::InvalidState);
        }
        self.transport.write_rtp_data(writer, packet)
    }

    pub(crate) fn direct_rtp_authorizes(&self, scope: pulsebeam_rtc::MediaScope) -> bool {
        self.fabric_io_authorized()
            && self
                .direct_rtp
                .as_ref()
                .and_then(|inbox| inbox.authority(scope))
                .is_some_and(|authority| {
                    authority.is_live_at(native_data::unix_now())
                        && self.direct_native_rtp_active(authority)
                })
    }

    pub(crate) fn settle_direct_installs(&mut self) -> std::vec::IntoIter<crate::fabric::Match> {
        let settled = self
            .direct_rtp
            .as_mut()
            .map(super::direct_rtp::Inbox::settled)
            .unwrap_or_default();
        for authority in &settled {
            if authority.is_live() {
                self.update_direct_native_receiver(authority, true);
            } else {
                self.revoke_direct_rtp(authority);
            }
        }
        settled.into_iter()
    }

    pub(crate) fn drain_direct_rtp(&mut self, now: Instant) -> Option<Instant> {
        let mut inbox = self.direct_rtp.take()?;
        let deadline = if self.fabric_io_authorized() {
            inbox.drain(now, native_data::unix_now(), self)
        } else {
            None
        };
        self.direct_rtp = Some(inbox);
        deadline
    }

    pub(super) fn select_pictures(
        &mut self,
        binding: &super::direct_rtp::Binding,
        pictures: &mut super::transport::PictureOutput,
        now: Instant,
    ) -> bool {
        let grant = binding.authority.grant();
        let selection = self
            .direct_native_rtp_active(&binding.authority)
            .then(|| {
                self.downstream
                    .video
                    .picture_selection(binding.output.key(), grant.publication())
            })
            .flatten();
        let Ok(unavailable) = pictures.select(&mut self.transport, now, selection) else {
            return false;
        };
        if let Some(rank) = unavailable {
            self.downstream.video.picture_unavailable(
                binding.output.key(),
                grant.publication(),
                rank,
                now,
            );
            self.downstream.dirty_allocation = true;
        }
        true
    }

    pub(super) fn admit_picture(
        &mut self,
        binding: &super::direct_rtp::Binding,
        pictures: &mut super::transport::PictureOutput,
        scope: pulsebeam_rtc::MediaScope,
    ) -> bool {
        let offset = binding.authority.source().picture_clock_offset();
        let Ok(entry) = pictures.admit(&mut self.transport, scope, offset) else {
            return false;
        };
        let output = binding.output.key();
        let publication = binding.authority.grant().publication();
        if let Some(slot) = entry
            && self
                .downstream
                .video
                .picture_selection(output, publication)
                .and_then(PictureSelection::rank)
                == Some(slot)
            && let Some(target) = self.direct_selected_target(output, publication, None)
        {
            self.downstream
                .video
                .note_source_admission(output, publication, None, target);
        }
        true
    }

    pub(super) fn viewer_projection(
        &self,
        binding: &super::direct_rtp::Binding,
        unix_now: u64,
    ) -> Option<crate::fabric::target_demand::Viewer> {
        if !self.fabric_io_authorized()
            || !binding.authority.is_live_at(unix_now)
            || !self.direct_native_rtp_active(&binding.authority)
        {
            return None;
        }
        let Some(selector) = &binding.selected else {
            return Some(crate::fabric::target_demand::Viewer::WHOLE);
        };
        let publication = binding.authority.grant().publication();
        let output = binding.output.key();
        let target =
            self.direct_selected_target(binding.output.key(), publication, selector.encoding)?;
        // Only sample the full ladder for a viewer that can select every
        // advertised height. Endpoint forwarding still uses the allocation.
        if binding.authority.grant().imported()
            && binding.authority.profile() == pulsebeam_core::fabric::Profile::Av1
            && let Some(ceiling) = self
                .downstream
                .video
                .spatial_sample_ceiling(binding.output.key())
            && self
                .native_receivers
                .video_source(binding.output.key(), publication)
                .and_then(Track::stats)
                .is_some_and(|stats| stats.needs_spatial_sample(ceiling))
        {
            return Some(crate::fabric::target_demand::Viewer::WHOLE);
        }
        Some(selector.demand(
            pulsebeam_core::dd::evidence::DecodeTarget::new(target)?,
            self.wan_allowed_targets(output, publication),
            |previous| self.direct_selected_allows(output, publication, None, previous, true),
        ))
    }

    fn wan_allowed_targets(&self, output: VideoOutput, publication: PublicationKey) -> Option<u32> {
        let source = if self.signaling_profile == SignalingProtocol::Whep {
            self.downstream.video.track(&publication)?
        } else {
            self.native_receivers.video_source(output, publication)?
        };
        source.stats()?.wan_allowed_targets()
    }

    pub(super) fn direct_selected_target(
        &self,
        output: VideoOutput,
        publication: PublicationKey,
        encoding: Option<crate::fabric::RtpSourceEncoding>,
    ) -> Option<u8> {
        let (_, target) = self.downstream.video.selected_source(output, publication)?;
        self.direct_selected_allows(output, publication, encoding, target, false)
            .then_some(target)
    }

    pub(super) fn direct_sender(
        &self,
        mid: Mid,
        sender: pulsebeam_rtc::SenderId,
    ) -> Option<crate::rtp::fabric_egress::OutputLeg> {
        let leg = &self.media_egress.get(&mid)?.leg;
        (leg.sender() == Some(sender)).then(|| leg.output())
    }

    pub(super) fn direct_selected_active(
        &self,
        mid: Mid,
        scope: pulsebeam_rtc::MediaScope,
    ) -> bool {
        self.media_egress
            .get(&mid)
            .is_some_and(|output| output.leg.projected_epoch() == Some(scope))
    }

    pub(super) fn direct_selected_allows(
        &self,
        output: VideoOutput,
        publication: PublicationKey,
        encoding: Option<crate::fabric::RtpSourceEncoding>,
        target: u8,
        active: bool,
    ) -> bool {
        self.downstream.video.allows_source_encoding(
            output,
            (publication, encoding, target),
            active,
        )
    }

    pub(super) fn queue_direct_video_batch<'p>(
        &mut self,
        mid: Mid,
        scope: pulsebeam_rtc::MediaScope,
        packets: impl ExactSizeIterator<Item = CandidatePacket<'p>>,
        now: Instant,
    ) -> Result<(), AdmissionError> {
        self.transport.advance_clock(now);
        let output = self.media_egress.get_mut(&mid).ok_or(AdmissionError::Rtc(
            pulsebeam_rtc::WriteError::UnknownStream,
        ))?;
        self.transport
            .queue_fabric_rtp_batch(&mut output.leg, scope, output.source, packets)
    }

    pub(super) fn note_direct_video_entry(
        &mut self,
        output: VideoOutput,
        authority: &crate::fabric::Match,
        encoding: Option<crate::fabric::RtpSourceEncoding>,
        target: u8,
    ) {
        if self.downstream.video.note_source_admission(
            output,
            authority.grant().publication(),
            encoding,
            target,
        ) {
            authority.settle_acquisition();
        }
    }

    pub(super) fn restore_repair(
        &mut self,
        now: Instant,
        miss: pulsebeam_rtc::RepairMiss,
        payload: &[u8],
    ) {
        self.transport.advance_clock(now);
        self.transport.restore_repair(miss, payload);
    }

    pub(crate) fn queue_bound_fabric_rtp(
        &mut self,
        mid: Mid,
        scope: pulsebeam_rtc::MediaScope,
        packet: CandidatePacket<'_>,
        now: Instant,
    ) -> Result<(), AdmissionError> {
        self.transport.advance_clock(now);
        let output = self.media_egress.get_mut(&mid).ok_or(AdmissionError::Rtc(
            pulsebeam_rtc::WriteError::UnknownStream,
        ))?;
        self.transport
            .queue_fabric_rtp(&mut output.leg, scope, output.source, packet)
    }

    fn prepare_whip_rtp_ingress(
        &mut self,
        publication: PublicationKey,
    ) -> Option<(crate::track::TrackMeta, RtpIngress)> {
        if self.signaling_profile != SignalingProtocol::Whip || !self.fabric_io_authorized() {
            return None;
        }
        let mid = self.upstream.mid_for_track_id(publication)?;
        let (sender, activation) = self.sdp_senders.get(&mid)?;
        if activation.publication() != publication || !activation.current(crate::clock::unix_now())
        {
            return None;
        }
        let (current, binding) = self.transport.sdp_receive_binding(mid, sender.primary)?;
        if current != *sender || self.media_ingress.contains_key(&binding.primary_ssrc) {
            return None;
        }
        let ingress = RtpIngress::bind_local_endpoint(sender.fabric_profile()?, binding)?;
        let (track, announced) = self.upstream.announce_state_mut(mid)?;
        (*announced && track.id() == publication).then(|| (track.meta().clone(), ingress))
    }

    fn install_rtp_publication(
        &mut self,
        publication: PublicationKey,
        track: PublicationLifetime,
    ) -> Option<(crate::track::TrackMeta, InstalledSources)> {
        if let Some((meta, group)) = self.install_picture_ingress(publication, track) {
            return Some((meta, group));
        }
        if let Some((meta, group)) = self.prepare_dd_fabric_ingress(publication, track) {
            return Some((meta, self.install_encodings(publication, track, group)?));
        }
        let (meta, ingress) = self
            .prepare_local_rtp_ingress(publication, track)
            .or_else(|| self.prepare_whip_rtp_ingress(publication))?;
        Some((meta, self.install_encodings(publication, track, [ingress])?))
    }

    pub(crate) fn install_encodings(
        &mut self,
        publication: PublicationKey,
        lifetime: PublicationLifetime,
        inputs: impl IntoIterator<Item = RtpIngress> + AsRef<[RtpIngress]>,
    ) -> Option<InstalledSources> {
        if self.signaling_profile != SignalingProtocol::Whip
            && self.native_rtp.source_lifetime(publication) != Some(lifetime)
        {
            return None;
        }
        let group = inputs.as_ref();
        if !self.fabric_io_authorized()
            || group.is_empty()
            || group.len() > crate::track::MAX_SIMULCAST_LAYERS
            || self
                .media_ingress
                .values()
                .any(|binding| binding.publication() == publication)
        {
            return None;
        }
        for (index, ingress) in group.iter().enumerate() {
            ingress.source_encoding()?;
            let emission = ingress.emission();
            if self.signaling_profile == SignalingProtocol::Whip
                && self.upstream.publication_for_mid(ingress.mid()?)? != publication
            {
                return None;
            }
            if !emission.fits(publication.kind())
                || self
                    .media_ingress
                    .values()
                    .any(|bound| ingress.shares_ssrc(&bound.ingress))
                || group.len() > 1
                    && (!emission.selects_dd_encoding()
                        || emission.profile() != pulsebeam_core::fabric::Profile::H264)
                || group
                    .iter()
                    .take(index)
                    .any(|other| !ingress.compatible_sibling(other))
            {
                return None;
            }
        }

        let port = if self.signaling_profile == SignalingProtocol::Whip {
            let mid = self.upstream.mid_for_track_id(publication)?;
            let (_, activation) = self.sdp_senders.get(&mid)?;
            if activation.publication() != publication
                || !activation.current(crate::clock::unix_now())
            {
                return None;
            }
            let (connection, publication) = activation.guards();
            crate::fabric::EndpointOwner {
                wake: self.wake.clone(),
                grant: crate::fabric::EndpointGrant::Publication {
                    connection,
                    publication,
                },
            }
        } else {
            self.publication_owner(self.native_rtp.authority(publication)?)?
        };
        let actor = self
            .fabric
            .as_ref()?
            .publication_actor(publication, Some(port))?;
        let mut staged = arrayvec::ArrayVec::<_, { crate::track::MAX_SIMULCAST_LAYERS }>::new();
        for ingress in inputs {
            let emission = ingress.emission();
            let encoding = ingress.source_encoding()?;
            let rate = emission.capture_rate()?;
            let mid = ingress.mid()?;
            let refresh = if ingress.refreshable() {
                Some(crate::fabric::FabricRefresh::new(
                    std::num::NonZeroU32::new(ingress.primary_ssrc())?,
                ))
            } else {
                None
            };
            let feedback = if ingress.permits_fir() {
                Some(pulsebeam_rtc::PictureRequest::Fir)
            } else {
                ingress
                    .refreshable()
                    .then_some(pulsebeam_rtc::PictureRequest::Pli)
            };
            let (signal, inbox) =
                (feedback.is_some() || emission.selects_dd_encoding() || ingress.repairable())
                    .then(|| {
                        crate::fabric::RefreshInbox::channel(
                            self.wake.clone(),
                            feedback,
                            emission.selects_dd_encoding(),
                            ingress.repairable(),
                        )
                    })
                    .unzip();
            let publisher = actor.publisher(emission, signal)?;
            staged
                .try_push((
                    encoding,
                    mid,
                    rate,
                    Box::new(BoundFabricIngress {
                        clock: None,
                        datagram_clock: ingress.datagram.then(|| {
                            crate::rtp::publisher_clock::DatagramClock::new(publisher.origin())
                        }),
                        waiters: Default::default(),
                        refresh,
                        publisher,
                        lifetime,
                        ingress,
                        geometry_refresh_at: None,
                        direct_refresh: inbox,
                        loss_measurement: FabricLossMeasurement::default(),
                    }),
                ))
                .ok()?;
        }
        let mut installed = InstalledSources::new();
        for (encoding, mid, rate, mut binding) in staged {
            let publisher = &binding.publisher;
            let primary_ssrc = *encoding.primary;
            let deferred = self.transport.claim_fabric_sender_report(primary_ssrc, mid);
            binding.clock = self.media_clock.as_mut().and_then(|clock| {
                if binding.datagram_clock.is_some() {
                    return None;
                }
                let now = Instant::now();
                clock.refresh();
                let reference = clock.now(now)?;
                crate::rtp::publisher_clock::PublisherClock::admit(
                    pulsebeam_clock::time::Binding {
                        domain: pulsebeam_clock::time::DomainId(
                            publisher.origin().incarnation().get(),
                        ),
                        generation: pulsebeam_clock::time::Generation(0),
                    },
                    primary_ssrc,
                    rate,
                    now,
                    &reference,
                    deferred,
                )
                .ok()
            });
            installed.push((encoding, publisher.source()));
            self.media_ingress.insert(primary_ssrc, binding);
        }
        Some(installed)
    }

    pub(crate) fn poll_direct_refreshes(&mut self, now: Instant) -> Option<Instant> {
        let mut deadline = self.poll_channel_feedback(now);
        if !self.fabric_io_authorized() {
            return deadline;
        }
        let unix_now = native_data::unix_now();
        for binding in self.media_ingress.values_mut() {
            let active = binding.active(
                &self.native_rtp,
                self.signaling_profile == SignalingProtocol::Whip,
            );
            if !active {
                continue;
            }
            let Some(inbox) = binding.direct_refresh.as_mut() else {
                continue;
            };
            if let Some(measurement) = inbox.measurement()
                && let Some(encoding) = binding.ingress.source_encoding()
                && let Some(slot) = self.native_rtp.fabric_measurement_slot(*encoding.primary)
                && let Some(track) = self.upstream.track_mut(slot)
            {
                track.monitor.measure_fabric_dd(
                    encoding.primary,
                    encoding.rid,
                    now,
                    measurement.structure,
                    measurement.sample,
                );
            }
            for request in inbox.repairs() {
                let position = request.position;
                binding.waiters.request(
                    now,
                    request,
                    |p| binding.ingress.can_replay(p, now.into_std()),
                    || {
                        self.transport
                            .request_fabric_repair(binding.ingress.primary_ssrc(), position)
                    },
                );
            }
            if inbox.take_at(0, pulsebeam_rtc::PictureRequest::Fir, unix_now, || false)
                && binding.ingress.permits_fir()
            {
                self.transport
                    .request_full_intra(now, binding.ingress.primary_ssrc());
            }
            if inbox.take(unix_now, || {
                let Some(until) = binding
                    .refresh
                    .as_ref()
                    .and_then(|refresh| refresh.blocked_until(now))
                else {
                    return false;
                };
                deadline = Some(deadline.map_or(until, |at| at.min(until)));
                true
            }) {
                binding.request_refresh(now, &mut self.transport);
            }
        }
        deadline
    }

    fn fabric_io_authorized(&self) -> bool {
        !self.native_terminal
            && !self
                .native_handoff
                .as_ref()
                .is_some_and(EndpointHandoff::execution_stopped)
            && self.media_ingress_authorized()
    }

    fn retain_media_ingress(&mut self, retain: impl Fn(&BoundFabricIngress) -> bool) {
        self.media_ingress.retain(|_, binding| retain(binding));
    }

    fn media_ingress_authorized(&self) -> bool {
        self.disconnect_reason.is_none()
            && !self
                .authorization_expiry
                .is_expired_at(native_data::unix_now())
    }

    fn poll_transport(&mut self) -> (TransportPollOutput, bool) {
        self.poll_transport_with(|_| {})
    }

    fn poll_transport_with(
        &mut self,
        mut inspect: impl FnMut(&pulsebeam_rtc::AuthenticatedRtp<'_>),
    ) -> (TransportPollOutput, bool) {
        // A socket can enqueue after the turn starts. Use the same clock as
        // RTC so the processed packet is not a future arrival at admission.
        let now = self.transport.clock();
        if let Some(clock) = &mut self.media_clock {
            self.transport.set_sender_report_time(clock);
        }
        if (self.media_ingress.is_empty() && !self.native_rtp.has_monitors())
            || !self.fabric_io_authorized()
        {
            return (self.transport.poll_output(None), false);
        }
        let whip = self.signaling_profile == SignalingProtocol::Whip;
        let native_rtp = &mut self.native_rtp;
        let ingress = &mut self.media_ingress;
        let mut observed = false;
        let mut observer = |rtp: pulsebeam_rtc::AuthenticatedRtp<'_>| {
            observed = true;
            inspect(&rtp);
            let Some(binding) = ingress.get_mut(&rtp.primary_ssrc) else {
                native_rtp.receive_picture(now, &rtp, self.media_clock.as_mut());
                return;
            };
            if binding.active(native_rtp, whip) {
                binding.input(now, rtp, self.media_clock.as_mut());
            }
        };
        (self.transport.poll_output(Some(&mut observer)), observed)
    }

    fn handle_event(&mut self, now: Instant, e: Event, events: &mut PipelineSinkRef<'_>) {
        if let Some(payload) = self.transport.native_control_payload(&e) {
            if let Some(handoff) = &self.native_handoff
                && !handoff.input_datagram(payload)
            {
                self.disconnect(DisconnectReason::SignalingInput);
            }
            return;
        }
        match e {
            Event::AuthenticatedPath(path) => {
                if let Some(source_socket) = self.transport.authenticated_source(path)
                    && path.protocol == pulsebeam_rtc::NetworkProtocol::Udp
                {
                    // TCP is already bound to its owner at stream adoption, not UDP steering.
                    events.connected(path.remote, path.local, source_socket);
                }
            }
            Event::Rtp { mid, rid, packet } => {
                let Ok(mid) = Mid::new(&mid) else {
                    return;
                };
                let Ok(rid) = rid.as_deref().map(crate::media::Rid::new).transpose() else {
                    return;
                };
                self.measure_incoming_rtp(packet, mid, rid, now);
            }
            Event::SenderReport(report) => self.handle_sender_report(now, report),
            Event::EncodingDiscovered(info) => {
                if self.native_terminal
                    || self
                        .native_handoff
                        .as_ref()
                        .is_some_and(EndpointHandoff::execution_stopped)
                {
                    return;
                }
                let Ok(mid) = Mid::new(&info.mid) else {
                    return;
                };
                if self.native_rtp.owns_encoding(info.ssrc) {
                    self.transport.register_owned_encoding(info);
                } else if let Some((sender, _)) = self.transport.sdp_receive_binding(mid, info.ssrc)
                    && self.activate_sdp_sender(mid, sender)
                {
                    self.transport.register_encoding(info);
                    self.announce_sdp_sender(mid, events);
                }
            }
            Event::EncodingRetired { ssrc, .. } => {
                if let Some(binding) = self.media_ingress.get(&ssrc) {
                    binding.publisher.fence();
                }
                if let Some(mid) = self
                    .sdp_senders
                    .iter()
                    .find_map(|(mid, (sender, _))| (sender.primary == ssrc).then_some(*mid))
                {
                    self.sdp_senders.remove(&mid);
                    if let Some(meta) = self.upstream.retire_sdp(mid) {
                        events.unpublish_track(meta);
                    }
                }
                self.native_rtp_ended(ssrc);
                self.transport.retire_encoding(ssrc);
            }
            Event::RepairMiss(miss) => {
                if self.fabric_io_authorized()
                    && let Some(inbox) = &self.direct_rtp
                    && let Some(authority) = inbox.authority(miss.scope())
                    && authority.is_live_at(native_data::unix_now())
                    && self.direct_native_rtp_active(authority)
                {
                    inbox.request_repair(miss);
                }
            }
            Event::ScopedKeyframeRequested { scope, .. }
            | Event::ScopedPrimaryLost { scope, .. } => {
                if self.fabric_io_authorized()
                    && let Some(authority) = self
                        .direct_rtp
                        .as_ref()
                        .and_then(|inbox| inbox.authority(scope))
                    && authority.is_live_at(native_data::unix_now())
                    && self.direct_native_rtp_active(authority)
                    && let Some(scope) = self
                        .direct_rtp
                        .as_mut()
                        .and_then(|inbox| inbox.reset_dependencies(&e, now))
                {
                    self.discard_pending_fabric_rtp(scope);
                }
            }
            Event::KeyframeRequested { ssrc, kind } => {
                if let Some(req) = self.transport.keyframe_request(ssrc, kind) {
                    self.refresh_video(now, Some(req));
                }
            }
            Event::BandwidthEstimate(available) => self
                .downstream
                .update_bitrate(now, crate::bitrate::Bitrate::from(available.as_bps())),
            Event::DataChannel(DataChannelEvent::Opened {
                installation,
                config,
            }) => {
                if self.negotiated.web_resource_channel == Some(installation) {
                    if matches!(
                        self.transport.data_channel_installation(installation),
                        Some(pulsebeam_rtc::DataChannelInstallationState::Open { .. })
                    ) && super::signaling::web_resource_config() == Some(config)
                    {
                        self.web_resource_channel = self.negotiated.web_resource_channel.take();
                    } else {
                        self.disconnect(DisconnectReason::SignalingInput);
                    }
                } else if self.web_resource_channel != Some(installation) {
                    self.native_data_opened(installation, config, events);
                }
            }
            Event::DataChannel(DataChannelEvent::ResetComplete { installation, .. }) => {
                if let Some(installation) = installation {
                    self.native_receiver_reset(installation, true);
                }
                self.evaluate_native_preparations(events);
            }
            Event::DataChannel(DataChannelEvent::ResetFailed { installation, .. }) => {
                if let Some(installation) = installation {
                    self.native_receiver_reset(installation, false);
                }
                self.evaluate_native_preparations(events);
            }
            Event::DataChannel(DataChannelEvent::InstallationFailed { installation }) => {
                if self.negotiated.web_resource_channel == Some(installation) {
                    self.disconnect(DisconnectReason::SignalingClosed);
                    return;
                }
                self.native_data_installation_failed(installation);
                self.evaluate_native_preparations(events);
            }
            Event::DataChannel(DataChannelEvent::Closed { installation }) => {
                if self
                    .web_resource_channel
                    .or(self.negotiated.web_resource_channel)
                    == Some(installation)
                {
                    self.disconnect(DisconnectReason::SignalingClosed);
                } else if self.data_owner(installation).is_some() {
                    self.native_data_closed(installation.channel(), events);
                }
            }
            Event::DataChannel(DataChannelEvent::Message {
                installation,
                message,
            }) => {
                if Some(installation) == self.web_resource_channel {
                    use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
                    if let Some(payload) = SctpResourceRtp::new(
                        ResourceSender::Client,
                        pulsebeam_proto::state::datagram::MAX_CONTROL_BYTES,
                    )
                    .and_then(|profile| profile.payload(&message))
                        && let Some(handoff) = &self.native_handoff
                        && !handoff.input_datagram(payload)
                    {
                        self.disconnect(DisconnectReason::SignalingInput);
                    }
                    return;
                }
                self.receive_direct_data(installation, &message);
            }
            _ => {
                // tracing::warn!("unhandled event: {e:?}");
            }
        }
    }

    fn evaluate_native_preparations(&mut self, events: &mut PipelineSinkRef<'_>) {
        self.observe_native_authority();
        if self.native_terminal {
            return;
        }
        if self.native_handoff.is_some() {
            while self.native_preparation_budget > 0 {
                let Some(command) = self
                    .native_handoff
                    .as_mut()
                    .and_then(EndpointHandoff::command)
                else {
                    break;
                };
                self.native_preparation_budget = self.native_preparation_budget.saturating_sub(1);
                self.execute_native_command(command, events);
                if self.disconnect_reason.is_some() {
                    break;
                }
            }
        }
    }

    fn announce_sdp_sender(&mut self, mid: Mid, events: &mut PipelineSinkRef<'_>) {
        if let Some((descriptor, announced)) = self.upstream.announce_state_mut(mid)
            && !*announced
        {
            *announced = true;
            events.publish_track(descriptor.clone());
        }
    }

    fn install_sdp_media(&mut self) {
        if self.native_handoff.is_some() {
            return;
        }
        let mut video = self.negotiated.whep_video.take();
        for media in self.negotiated.media_sections() {
            if media.direction == Direction::SendOnly
                && media.kind == MediaKind::Video
                && self.transport.stream_tx_ssrc(media.mid).is_some()
            {
                self.downstream.video.add_slot(SlotConfig {
                    media_index: media.media_index,
                    mid: media.mid,
                    rid: None,
                });
                if let Some(track) = video.take() {
                    let publication = track.id();
                    self.downstream.video.add_track(*track);
                    self.downstream.video.bind_sdp_slot(media.mid, publication);
                }
                self.downstream.dirty_allocation = true;
            }
        }
    }

    fn activate_sdp_sender(&mut self, mid: Mid, selected: SdpSender) -> bool {
        let Some(room) = self.scope.joined_room() else {
            return false;
        };
        if let Some((current, activation)) = self.sdp_senders.get(&mid) {
            return *current == selected && activation.current(crate::clock::unix_now());
        }
        let Some(sender) = self
            .negotiated
            .media(mid)
            .filter(|media| media.direction == Direction::RecvOnly)
        else {
            return false;
        };
        let kind = match sender.kind {
            MediaKind::Audio => TrackKind::Audio,
            MediaKind::Video => TrackKind::Video,
            MediaKind::Data | MediaKind::Control => return false,
        };
        let layers = if kind == TrackKind::Video {
            let Some(layers) = self.transport.incoming_layers(mid) else {
                return false;
            };
            Some(layers)
        } else {
            None
        };
        let (Some(slot), Some(track)) = (self.negotiated.publisher(mid), sender.publish_name)
        else {
            return false;
        };
        let address = pulsebeam_app::Address {
            room: room.room,
            participant: self.participant_id,
            kind,
            track,
        };
        let Ok(activation) = slot.activate(self.connection_id, address, crate::clock::unix_now())
        else {
            return false;
        };
        if !self.upstream.add_published_track(mid, kind, || {
            let meta = track::TrackMeta {
                room,
                id: activation.publication(),
                origin: self.participant_id,
                connection_id: self.connection_id,
                track_id: sender.publish_name,
            };
            let format = sender
                .publish_audio
                .as_deref()
                .cloned()
                .or_else(|| pulsebeam_endpoint::client::webrtc::codec_format(selected.codec));
            if let Some(layers) = layers {
                let mut track = track::new_layered_encodings(meta, None, layers);
                if let Track::Video(video) = &mut track.1 {
                    video.format = format;
                }
                track
            } else {
                let mut track = track::new_audio(meta);
                if let Track::Audio(audio) = &mut track.1 {
                    audio.format = format;
                }
                track
            }
        }) {
            self.disconnect(DisconnectReason::TooManyUpstreamTracks);
            return false;
        }
        self.sdp_senders.insert(mid, (selected, activation));
        true
    }

    fn measure_incoming_rtp(
        &mut self,
        rtp: pulsebeam_rtc::RtpPacket,
        mid: Mid,
        rid: Option<crate::media::Rid>,
        now: Instant,
    ) {
        let ssrc = rtp.header.ssrc;
        if !self.fabric_io_authorized() {
            return;
        }
        let Some(binding) = self.media_ingress.get_mut(&ssrc) else {
            return;
        };
        if binding.publisher.origin().is_live()
            && let Some(slot) =
                self.native_rtp
                    .ingress_slot(ssrc, binding.publication(), binding.lifetime)
            && self.transport.accepts_primary(&rtp.header, mid, rid)
            && binding.loss_measurement.admits(rtp.header.sequence)
            && let Some(track) = self.upstream.track_mut(slot)
            && track.monitor.measure_fabric(
                rid,
                &rtp,
                binding.ingress.declared_height(&rtp.payload),
            )
            && self.native_rtp.requires_dd_fabric(ssrc)
            && binding.geometry_refresh_due(rtp.arrival.into())
        {
            binding.request_refresh(now, &mut self.transport);
        }
    }

    fn handle_sender_report(&mut self, now: Instant, report: pulsebeam_rtc::SenderReport) {
        if !self.fabric_io_authorized() {
            return;
        }
        let Some(binding) = self.media_ingress.get_mut(&report.ssrc) else {
            if !self.native_rtp.picture_report(now, report) {
                self.transport.defer_fabric_sender_report(report);
            }
            return;
        };
        if binding.publisher.origin().is_live()
            && let Some(clock) = &mut binding.clock
        {
            let _ = clock.report(report, now);
        }
    }

    fn poll_resource_datagram(&mut self) {
        use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
        if self.web_resource_channel.is_none() && !self.transport.uses_native_control() {
            return;
        }
        let Some(payload) = self
            .native_handoff
            .as_mut()
            .and_then(EndpointHandoff::output_datagram)
        else {
            return;
        };
        let Some(channel) = self.web_resource_channel else {
            self.transport.write_native_control(payload);
            return;
        };
        let sequence = self.web_resource_sequence;
        self.web_resource_sequence = sequence.wrapping_add(1);
        if let Some(packet) = SctpResourceRtp::new(
            ResourceSender::Edge,
            pulsebeam_proto::state::datagram::MAX_CONTROL_BYTES,
        )
        .and_then(|profile| profile.packet(sequence, 0, &payload))
        {
            self.transport.write_web_control(channel, packet);
        }
    }

    fn disconnect(&mut self, reason: DisconnectReason) {
        if self.disconnect_reason.is_some() {
            return;
        }
        plog_info!(self.log_ctx(), %reason, "Connection disconnecting");
        self.disconnect_reason = Some(reason);
        self.media_ingress.clear();
        self.transport.disconnect();
    }
}

#[cfg(test)]
mod rtc_clock_tests {
    use super::*;

    fn execution_handoff(
        resources: &mut NegotiatedResources,
    ) -> (
        entity::ConnectionId,
        crate::control::native::handoff::ControllerHandoff,
        pulsebeam_queue::Receiver<entity::ConnectionId>,
    ) {
        let connection = entity::ConnectionId::new();
        let (controller, receiver) =
            crate::control::native::fixture::execution_handoff(resources, connection);
        (connection, controller, receiver)
    }

    #[test]
    fn sdp_resources_bootstrap_with_or_without_optional_control() {
        for profile in [SignalingProtocol::Whip, SignalingProtocol::State] {
            for control in [false, true] {
                let mut peer = str0m::RtcConfig::new().build(std::time::Instant::now());
                let mut changes = peer.sdp_api();
                changes.add_media(
                    str0m::media::MediaKind::Audio,
                    str0m::media::Direction::SendOnly,
                    None,
                    None,
                    None,
                );
                if profile == SignalingProtocol::State {
                    changes.add_media(
                        str0m::media::MediaKind::Audio,
                        str0m::media::Direction::RecvOnly,
                        None,
                        None,
                        None,
                    );
                }
                changes.add_channel("test".into());
                let offer = changes.apply().unwrap().0.to_sdp_string();
                let (mut rtc, _, mut resources) =
                    crate::control::Negotiator::new(vec![pulsebeam_rtc::LocalCandidate::Udp(
                        "127.0.0.1:6000".parse().unwrap(),
                    )])
                    .create_answer(
                        offer,
                        crate::control::ufrag::test_credentials(),
                        Instant::now(),
                        control.then(|| {
                            pulsebeam_endpoint::client::rtp::transport_capabilities(
                                &pulsebeam_endpoint::client::rtp::capabilities(),
                            )
                            .unwrap()
                        }),
                    )
                    .unwrap();
                if profile == SignalingProtocol::Whip {
                    resources
                        .name_whip_tracks(&rtc.session, &Default::default())
                        .unwrap();
                }
                let codec = rtc.session.inbound_media[0].codecs[0];
                let media = resources.media_sections().to_vec();
                let (connection_id, _control) = if control {
                    rtc.connection
                        .update_rtp(pulsebeam_rtc::RtpConfigurationPatch::default())
                        .unwrap();
                    let (id, controller, ready) = execution_handoff(&mut resources);
                    (id, Some((controller, ready)))
                } else {
                    (entity::ConnectionId::new(), None)
                };
                let offered = rtc.session.offered_media.clone();
                let room_id = entity::RoomId::new("sdp-bootstrap").unwrap();
                let participant_id = crate::entity::fixture_participant_id();
                let owner = crate::control::controller::AuthorizationLease::fixture(
                    entity::ProjectRoomKey::fixture(room_id).into(),
                    participant_id,
                )
                .bind_owner(connection_id)
                .unwrap();
                resources
                    .prepare_media(profile, &owner, crate::clock::unix_now())
                    .unwrap();
                let config = crate::control::core::ControllerCore::prepare_participant(
                    rtc.into(),
                    resources,
                    &crate::control::controller::ParticipantState {
                        connection_id,
                        authorization: crate::control::controller::AuthorizationLease::fixture(
                            entity::ProjectRoomKey::fixture(room_id).into(),
                            participant_id,
                        ),
                    },
                    profile,
                );
                assert_eq!(config.rtc.sdp.as_ref().unwrap().offered_media, offered);
                assert_eq!(
                    config.resources.media_sections().len(),
                    if profile == SignalingProtocol::State {
                        0
                    } else {
                        media.len()
                    }
                );
                let mut connection = Connection::new(config, std::task::Waker::noop().clone()).0;
                assert!(connection.disconnect_reason.is_none());
                for section in media {
                    if profile == SignalingProtocol::State {
                        assert!(
                            connection
                                .upstream
                                .publication_for_mid(section.mid)
                                .is_none()
                        );
                        assert!(!connection.downstream.video.has_slot(section.mid));
                        continue;
                    }
                    match section.direction {
                        Direction::RecvOnly => {
                            let selected = SdpSender { primary: 11, codec };
                            assert!(
                                connection
                                    .upstream
                                    .publication_for_mid(section.mid)
                                    .is_none()
                            );
                            assert!(connection.activate_sdp_sender(section.mid, selected));
                            let admitted = connection
                                .upstream
                                .publication_for_mid(section.mid)
                                .unwrap();
                            assert_eq!(admitted.kind(), TrackKind::Audio);
                            let (publication, _) =
                                connection.upstream.announce_state_mut(section.mid).unwrap();
                            assert_eq!(
                                publication.meta().track_id.unwrap().as_str(),
                                section.mid.as_str()
                            );
                            assert!(connection.activate_sdp_sender(section.mid, selected));
                            assert!(!connection.activate_sdp_sender(
                                section.mid,
                                SdpSender { primary: 12, codec }
                            ));
                            assert_eq!(
                                connection.upstream.publication_for_mid(section.mid),
                                Some(admitted)
                            );
                            use crate::socket::events::EndpointEvent;
                            let mut reports = std::collections::VecDeque::new();
                            let mut sink = PipelineSinkRef::new(&mut reports, &connection);
                            connection.announce_sdp_sender(section.mid, &mut sink);
                            let retire = || Event::EncodingRetired {
                                ssrc: selected.primary,
                                reason: pulsebeam_rtc::EncodingRetireReason::RemoteBye,
                            };
                            connection.handle_event(Instant::now(), retire(), &mut sink);
                            assert!(
                                connection
                                    .upstream
                                    .publication_for_mid(section.mid)
                                    .is_none()
                            );
                            assert!(connection.activate_sdp_sender(
                                section.mid,
                                SdpSender { primary: 12, codec }
                            ));
                            connection.announce_sdp_sender(section.mid, &mut sink);
                            connection.handle_event(Instant::now(), retire(), &mut sink);
                            let successor = connection
                                .upstream
                                .publication_for_mid(section.mid)
                                .unwrap();
                            assert_ne!(admitted, successor);
                            assert!(matches!(reports.make_contiguous(), [
                                EndpointEvent::TrackPublished(old),
                                EndpointEvent::TrackUnpublished(retired),
                                EndpointEvent::TrackPublished(new),
                            ] if old.id() == admitted && retired.id == admitted && new.id() == successor));
                        }
                        Direction::SendOnly => {
                            assert!(connection.transport.stream_tx_ssrc(section.mid).is_some());
                            if section.kind == MediaKind::Video {
                                assert_eq!(
                                    connection.downstream.video.receiver_index(section.mid),
                                    Some(section.media_index)
                                );
                            }
                        }
                        _ => panic!("unidirectional SDP resource"),
                    }
                }
            }
        }
    }

    #[test]
    fn authenticated_route_uses_processed_input_across_budget_continuations() {
        pulsebeam_runtime::testing::run_local(
            pulsebeam_runtime::testing::test_host_ip("192.168.251.10"),
            async {
                let now = Instant::now();
                let remote = "127.0.0.1:5000".parse().unwrap();
                let local = "127.0.0.1:6000".parse().unwrap();
                let (rtc, mut resources, valid) =
                    crate::control::application_only_test_connection_and_binding();
                let (connection_id, _controller, _ready) = execution_handoff(&mut resources);
                let received_at = net::ReceiveTime {
                    monotonic: now,
                    wall: std::time::SystemTime::UNIX_EPOCH,
                };
                assert_eq!(valid.get(4..8), Some([0x21, 0x12, 0xa4, 0x42].as_slice()));
                let mut invalid = valid.clone();
                let (mut ready, wake) = pulsebeam_runtime::rt::EndpointWake::pair();
                invalid.get_mut(20..).unwrap().fill(0);
                let (mut participant, ingress) = Connection::new(
                    ConnectionConfig {
                        scope: crate::entity::ProjectRoomKey::fixture(
                            entity::RoomId::new("route-proof").unwrap(),
                        )
                        .into(),
                        participant_id: crate::entity::fixture_participant_id(),
                        connection_id,
                        profile: SignalingProtocol::State,
                        authorization_expiry: crate::entity::fixture_authorization_expiry(),
                        rtc: rtc.into(),
                        resources,
                    },
                    wake,
                );
                assert_eq!(participant.slow_deadline(), None);
                let input = |payload: &[u8], source_socket| {
                    pulsebeam_runtime::rt::EndpointInput::Udp((
                        net::RecvPacketBatch {
                            src: remote,
                            dst: local,
                            buf: payload.to_vec(),
                            stride: payload.len(),
                            len: payload.len(),
                            offset: 0,
                            transport: net::Transport::Udp(net::UdpMode::Scalar),
                            received_at,
                            ecn: None,
                        },
                        source_socket,
                    ))
                };
                for _ in 1..super::super::transport::MAX_PENDING_INGRESS {
                    assert!(ingress.offer(input(&invalid, SocketId::new(1))));
                }
                assert!(ingress.offer(input(&valid, SocketId::new(2))));
                assert!(!ingress.offer(input(&valid, SocketId::new(3))));
                let mut reports = std::collections::VecDeque::new();
                let mut sink = PipelineSinkRef::new(&mut reports, &participant);
                assert!(ready.take());
                assert!(!ready.take());
                assert_eq!(participant.turn(now, &mut sink).deadline, None);
                assert!(sink.authenticated().is_empty());
                for _ in 0..4 {
                    assert!(ready.take());
                    let deadline = participant.turn(now, &mut sink).deadline;
                    assert_eq!(participant.transport.clock(), now);
                    if !sink.authenticated().is_empty() {
                        assert!(deadline.is_none_or(|at| at > now));
                        break;
                    }
                    assert!(deadline.is_none());
                }
                assert_eq!(
                    sink.authenticated(),
                    vec![(remote, local, SocketId::new(2))]
                );
                assert_eq!(sink.exit_count(), 0);
            },
        );
    }

    #[test]
    fn native_readiness_overflow_emits_one_terminal_exit() {
        let (rtc, mut resources, _) =
            crate::control::application_only_test_connection_and_binding();
        let connection_id = entity::ConnectionId::new();
        let (sender, mut ready) = pulsebeam_queue::bounded(std::num::NonZeroUsize::MIN);
        let unrelated = entity::ConnectionId::new();
        sender.try_send(unrelated).unwrap();
        let (controller, endpoint) = crate::control::native::handoff::pair(
            connection_id,
            sender,
            crate::entity::fixture_authorization_expiry(),
        );
        resources.native_handoff = Some(endpoint);
        let (mut participant, _) = Connection::new(
            ConnectionConfig {
                scope: crate::entity::ProjectRoomKey::fixture(
                    entity::RoomId::new("native-overflow").unwrap(),
                )
                .into(),
                participant_id: crate::entity::fixture_participant_id(),
                connection_id,
                profile: SignalingProtocol::State,
                authorization_expiry: crate::entity::fixture_authorization_expiry(),
                rtc: rtc.into(),
                resources,
            },
            std::task::Waker::noop().clone(),
        );
        let mut reports = std::collections::VecDeque::new();
        let mut sink = PipelineSinkRef::new(&mut reports, &participant);

        participant.record_native_resource_observation(
            crate::participant::policy::ResourceObservation::Ended { binding: 1 },
        );
        assert!(controller.failed());
        assert_eq!(ready.try_recv().unwrap(), unrelated);
        assert!(ready.try_recv().is_err());
        let now = Instant::now();
        assert_eq!(participant.poll(now, &mut sink), None);
        assert_eq!(sink.exit_count(), 1);
        assert!(participant.transport.is_exited());
        assert_eq!(participant.poll(now, &mut sink), None);
        assert_eq!(sink.exit_count(), 1);
    }

    #[test]
    fn grant_replacement_updates_without_in_band_request_and_fences_stale_completions() {
        let (rtc, mut resources, _) =
            crate::control::application_only_test_connection_and_binding();
        let (connection_id, controller, _ready) = execution_handoff(&mut resources);
        let (mut participant, _) = Connection::new(
            ConnectionConfig {
                scope: crate::entity::ProjectRoomKey::fixture(
                    entity::RoomId::new("grant-proof").unwrap(),
                )
                .into(),
                participant_id: crate::entity::fixture_participant_id(),
                connection_id,
                profile: SignalingProtocol::State,
                authorization_expiry: pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(
                    200,
                ),
                rtc: rtc.into(),
                resources,
            },
            std::task::Waker::noop().clone(),
        );
        let replace = |revision, seconds| {
            controller.replace_grant(
                revision,
                pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(seconds),
            );
        };
        let old_scope = crate::participant::policy::ExecutionScope {
            binding: 1,
            sequence: 1,
            authorization: 1,
        };
        assert!(participant.native_execution.begin(old_scope));
        assert!(participant.native_execution_current(old_scope, 100));
        replace(2, 150);
        participant.observe_native_authority();
        assert_eq!(participant.authorization_revision, 2);
        assert_eq!(participant.authorization_expiry.unix_seconds(), 150);
        replace(1, 300);
        replace(2, 400);
        participant.observe_native_authority();
        assert_eq!(participant.authorization_revision, 2);
        assert_eq!(participant.authorization_expiry.unix_seconds(), 150);
        replace(3, 155);
        replace(4, 160);
        replace(3, 170);
        participant.observe_native_authority();
        assert_eq!(participant.authorization_revision, 4);
        assert_eq!(participant.authorization_expiry.unix_seconds(), 160);
        assert!(!participant.native_execution_current(old_scope, 100));
        let current = crate::participant::policy::ExecutionScope {
            sequence: 2,
            authorization: 4,
            ..old_scope
        };
        assert!(participant.native_execution.begin(current));
        participant.native_execution.finish(old_scope);
        assert!(participant.native_execution_current(current, 159));
        assert!(!participant.native_execution_current(current, 160));
        assert!(!participant.native_callback_fenced(current.binding));
        let other = crate::participant::policy::ExecutionScope {
            binding: 2,
            sequence: 3,
            ..current
        };
        assert!(participant.native_execution.begin(other));
        assert!(participant.native_execution_current(current, 100));
        assert!(participant.native_execution_current(other, 100));
        let retired = crate::participant::policy::ExecutionScope {
            sequence: 4,
            authorization: 1,
            ..other
        };
        assert!(participant.native_execution.retire(retired));
        assert!(!participant.native_execution.retire(retired));
        assert!(!participant.native_execution_current(other, 100));
        assert!(participant.native_execution_current(current, 100));
        participant.native_execution.finish(current);
        assert!(!participant.native_execution_current(current, 100));
        assert!(!participant.native_callback_fenced(current.binding));
        assert!(!participant.native_execution.begin(old_scope));
        assert!(!participant.native_execution.begin(other));
        let unadmitted = crate::participant::policy::ExecutionScope {
            binding: 3,
            sequence: 5,
            ..current
        };
        let retired = crate::participant::policy::ExecutionScope {
            sequence: 6,
            ..unadmitted
        };
        assert!(participant.native_execution.retire(retired));
        assert!(!participant.native_execution.begin(unadmitted));
        let replacement = crate::participant::policy::ExecutionScope {
            sequence: 7,
            ..unadmitted
        };
        assert!(participant.native_execution.begin(replacement));
        assert!(!participant.native_execution.retire(retired));
        assert!(participant.native_execution_current(replacement, 100));
        participant.native_execution.fence(replacement.binding);
        participant.native_execution.finish(replacement);
        assert!(!participant.native_execution_current(replacement, 100));
        assert!(participant.native_callback_fenced(replacement.binding));
        let late = crate::participant::policy::ExecutionScope {
            sequence: 8,
            ..replacement
        };
        assert!(!participant.native_execution.begin(late));
        let unrelated = crate::participant::policy::ExecutionScope {
            binding: 4,
            sequence: 9,
            ..replacement
        };
        assert!(participant.native_execution.begin(unrelated));
        assert!(participant.native_execution_current(unrelated, 100));
        assert!(!participant.native_execution.retire(retired));
        let retry = crate::participant::policy::ExecutionScope {
            sequence: 10,
            ..replacement
        };
        assert!(!participant.native_execution.begin(retry));
        let retirement = crate::participant::policy::ExecutionScope {
            sequence: 11,
            ..replacement
        };
        assert!(participant.native_execution.retire(retirement));
        assert!(participant.native_execution_current(unrelated, 100));
        let observation = crate::participant::policy::ExecutionScope {
            sequence: 12,
            ..unrelated
        };
        assert!(participant.native_execution.advance(observation));
        participant.native_execution.finish(observation);
        assert!(participant.native_execution_current(unrelated, 100));
        participant.native_execution.fence(replacement.binding);
        let observation = crate::participant::policy::ExecutionScope {
            sequence: 13,
            ..replacement
        };
        assert!(!participant.native_execution.advance(observation));
        assert!(participant.native_execution_current(unrelated, 100));
        participant.disconnect(DisconnectReason::SignalingOutput);
        assert!(participant.native_callback_fenced(unrelated.binding));
    }
}

#[cfg(test)]
mod upstream_route_table_tests {

    use super::*;
    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn authorization_and_late_removal_fence_only_the_old_fabric_binding() {
        let (_peer, config, mid, selected) = super::fabric_tests::video_sender();
        let room = config.scope.joined_room().unwrap();
        let name = config.resources.media(mid).unwrap().publish_name.unwrap();
        let address = pulsebeam_app::Address {
            room: room.room,
            participant: config.participant_id,
            kind: TrackKind::Video,
            track: name,
        };
        let activation = config
            .resources
            .publisher(mid)
            .unwrap()
            .activate(config.connection_id, address, crate::clock::unix_now())
            .unwrap();
        let publication_id = activation.publication();
        let meta = track::TrackMeta {
            room,
            id: publication_id,
            origin: config.participant_id,
            connection_id: config.connection_id,
            track_id: Some(name),
        };
        let (track, descriptor) =
            track::new_layered_encodings(meta, None, track::RankedEncodings::rids(&["q"]).unwrap());
        let (mut connection, _) = Connection::new(config, std::task::Waker::noop().clone());
        connection.sdp_senders.insert(mid, (selected, activation));
        assert!(
            connection
                .upstream
                .add_published_track(mid, TrackKind::Video, || (track, descriptor))
        );
        let old = PublicationLifetime(1);
        let current = PublicationLifetime(2);
        let mut reports = std::collections::VecDeque::new();
        let mut sink = PipelineSinkRef::new(&mut reports, &connection);
        connection.apply(
            &mut sink,
            ParticipantEffect::TrackPublished { publication_id },
            old,
        );

        let configured = |primary_ssrc, rid: &str, dd: bool, repair: Option<u32>, level| {
            use crate::rtp::fabric_ingress::{EndpointBinding, ExtensionForm};
            use pulsebeam_core::fabric::media_source::{Anchors, Limits};
            RtpIngress::new(
                EndpointBinding {
                    mid: mid.as_str().into(),
                    rid: Some(rid.into()),
                    primary_ssrc,
                    codec: pulsebeam_rtc::RtpReceiveCodec {
                        feedback: pulsebeam_rtc::RtpReceiveFeedback {
                            pli: true,
                            ..Default::default()
                        },
                        payload_type: 96,
                        clock_rate: 90_000,
                        channels: None,
                        profile: Some(pulsebeam_rtc::CodecProfile::H264 {
                            profile_level_id: level,
                            packetization_mode: 1,
                            level_asymmetry_allowed: false,
                        }),
                    },
                    repair: repair.map(|ssrc| crate::rtp::fabric_ingress::RepairBinding {
                        ssrc,
                        payload_type: 97,
                    }),
                    receive_extensions: Box::new([pulsebeam_rtc::RtpReceiveExtension {
                        id: 3,
                        uri: pulsebeam_core::dd::URI.into(),
                        attributes: None,
                    }]),
                    extension_form: ExtensionForm::OneByte,
                    allow_mixed_extensions: false,
                    qualified_extensions: dd
                        .then_some(pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor)
                        .into_iter()
                        .collect(),
                    capture_clock_ssrc: None,
                    allow_csrc_stripping: false,
                },
                Anchors::default(),
                Limits {
                    positions: std::num::NonZeroU16::new(4).unwrap(),
                    max_age: Duration::from_millis(120),
                    max_idle: Duration::from_secs(2),
                },
            )
            .unwrap()
        };
        let mut control = crate::fabric::Control::new();
        let mut actors = control.capture_publication_actor();
        connection.fabric = Some(control);
        let ingress = |primary, rid: &str, dd| configured(primary, rid, dd, None, None);
        let low = || configured(77, "q", true, Some(177), None);
        connection.authorization_expiry =
            pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(0);
        assert!(
            connection
                .install_encodings(publication_id, old, [low()])
                .is_none()
        );
        connection.authorization_expiry = crate::entity::fixture_authorization_expiry();
        let wrong_kind = PublicationKey::Audio(publication_id.publication_id());
        assert!(
            connection
                .install_encodings(wrong_kind, old, [low()])
                .is_none()
        );
        for conflict in [
            ingress(77, "h", true),
            ingress(78, "q", true),
            ingress(78, "h", false),
            ingress(177, "h", true),
            configured(78, "h", true, Some(77), None),
            configured(78, "h", true, Some(177), None),
            configured(78, "h", true, None, Some(0x42e01f)),
        ] {
            assert!(
                connection
                    .install_encodings(publication_id, old, [low(), conflict])
                    .is_none()
            );
        }
        assert!(actors.try_recv().is_err());
        assert!(connection.media_ingress.is_empty());
        let sources = connection
            .install_encodings(
                publication_id,
                old,
                [low(), ingress(78, "h", true), ingress(79, "f", true)],
            )
            .unwrap();
        let _driver = actors.try_recv().unwrap();
        assert_eq!(sources.len(), 3);
        assert!(
            connection
                .install_encodings(publication_id, old, [ingress(80, "x", true)])
                .is_none()
        );
        connection.media_ingress[&78].publisher.fence();
        assert!(!sources[1].1.is_live());
        assert!(sources[0].1.is_live() && sources[2].1.is_live());
        connection.apply(
            &mut sink,
            ParticipantEffect::TrackPublished { publication_id },
            current,
        );
        let _ = connection.poll_transport();
        assert!(
            connection.media_ingress.is_empty(),
            "replacement fences the old binding"
        );
        assert!(sources.iter().all(|(_, source)| !source.is_live()));
        let replacement = connection
            .install_encodings(publication_id, current, [low()])
            .unwrap();
        assert_ne!(replacement[0].1.incarnation(), sources[0].1.incarnation());
        connection.apply(
            &mut sink,
            ParticipantEffect::TrackUnpublished { publication_id },
            old,
        );
        assert!(
            !connection.media_ingress.is_empty(),
            "late removal cannot clear the successor"
        );
        assert!(replacement[0].1.is_live());
        assert_eq!(connection.media_ingress[&77].lifetime, current);
    }
}
