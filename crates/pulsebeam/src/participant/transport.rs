use std::{collections::hash_map::Entry, net::SocketAddr};

use ahash::{HashMap, HashMapExt};
use pulsebeam_rtc::{
    AuthenticatedPath, EcnCodepoint, Event, NetworkInput, NetworkProtocol, Output, RtcConnection,
    SessionInfo, TransmitTarget,
};
use pulsebeam_runtime::{
    net::{Ecn, RecvPacketBatch},
    rt::{EndpointInbox, EndpointInput, EndpointPort},
    time::Instant,
};
use pulsebeam_steer::ownership::{Change, Update, owns};

use crate::bitrate::Bitrate;
use crate::ice_tcp::{Adoption, FlowRoute, TcpFlow, TcpFlowId, TcpInput};
use crate::media::{ChannelId, KeyframeRequest, Mid, Rid, Ssrc};
use crate::participant::batcher::{Handoff, UdpWork};
use crate::rtp::publisher_clock::DeferredReport;

mod pictures;
pub(super) use pictures::PictureOutput;

pub(crate) const MAX_PENDING_INGRESS: usize = 256;
const MAX_PENDING_TCP: usize = 8;
const MAX_ENCODINGS: usize = super::upstream::MAX_UPSTREAM_ENCODED_STREAMS;

#[allow(
    clippy::disallowed_types,
    reason = "copy into RTC-owned immutable storage; Bytes never cross a service handoff"
)]
fn rtc_bytes(value: &[u8]) -> bytes::Bytes {
    bytes::Bytes::copy_from_slice(value)
}

fn fabric_wire(
    scope: pulsebeam_proto::data_endpoint::SctpRtpScope,
) -> Option<pulsebeam_rtc::ChannelWire> {
    let primary = pulsebeam_rtc::PrimaryRtp::new(
        scope.ssrc.get(),
        scope.payload_type,
        scope.plaintext_bytes,
    )?
    .with_metadata(
        pulsebeam_proto::data_endpoint::SCTP_DD_ID,
        pulsebeam_proto::data_endpoint::SCTP_ACT_ID,
    )?;
    pulsebeam_rtc::ChannelWire::new(primary, scope.rtcp_sender.get(), true)
}

pub(super) fn fabric_data_config(
    direction: pulsebeam_rtc::RtpDirection,
    parameters: pulsebeam_proto::data_endpoint::SctpRtpScope,
) -> Option<pulsebeam_rtc::DataChannelConfig> {
    let stream = parameters.stream_id;
    Some(pulsebeam_rtc::DataChannelConfig {
        framing: pulsebeam_rtc::DataChannelFraming::Primary(direction, fabric_wire(parameters)?),
        id: ChannelId::from_value(stream),
    })
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct SdpSender {
    pub primary: u32,
    pub codec: pulsebeam_rtc::CodecInfo,
}

impl SdpSender {
    pub(super) fn fabric_profile(self) -> Option<pulsebeam_core::fabric::Profile> {
        use pulsebeam_rtc::CodecProfile;
        match self.codec.profile {
            CodecProfile::Opaque | CodecProfile::Av1 { .. } => None,
            codec => pulsebeam_endpoint::client::rtp::packet_profile(codec),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RtcState {
    Ready,
    Idle(Option<Instant>),
    Closed,
}

impl RtcState {
    fn wake(&mut self) {
        if matches!(self, Self::Idle(_)) {
            *self = Self::Ready;
        }
    }

    fn wake_if(&mut self, changed: bool) {
        if changed {
            self.wake();
        }
    }
}

pub(crate) enum TransportPollOutput {
    Pending,
    Idle,
    Transmit,
    Event(Box<Event>),
    Closed(pulsebeam_rtc::CloseReason),
}
pub(crate) enum IngressResult {
    Empty,
    Received,
}
type Datagram = (RecvPacketBatch, crate::SocketId);
pub(crate) type Ingress = EndpointPort<Datagram, TcpInput>;
pub(crate) type Inbox = EndpointInbox<Datagram, TcpInput>;
pub(crate) type Writes = pulsebeam_runtime::rt::EndpointWrites<super::batcher::TcpFrame, TcpFlowId>;

pub(crate) fn ingress(wake: std::task::Waker) -> (Ingress, Inbox) {
    Inbox::pair::<MAX_PENDING_INGRESS, MAX_PENDING_TCP>(wake)
}
pub(super) type AuthenticatedIngressObserver<'a> =
    dyn for<'packet> FnMut(pulsebeam_rtc::AuthenticatedRtp<'packet>) + 'a;

struct ScopedMedia {
    id: u64,
    scope: pulsebeam_rtc::MediaScope,
    transmit: pulsebeam_rtc::Transmit,
    tcp_flow: Option<TcpFlowId>,
}

struct InputObservation {
    path: AuthenticatedPath,
    source_socket: crate::SocketId,
    tcp_flow: Option<TcpFlowId>,
}
struct Encoding {
    mid: Mid,
    rid: Option<Rid>,
    payload_types: Box<[u8]>,
    pending_fabric_report: Option<DeferredReport>,
    fabric_claimed: bool,
}
pub(crate) struct RtcDriver {
    rtc: RtcConnection,
    sdp: Option<SessionInfo>,
    native_control: Option<pulsebeam_rtc::UdpRtpControlStream>,
    encodings: HashMap<Ssrc, Encoding>,
    input_observation: Option<InputObservation>,
    pub(super) udp_packets: UdpWork,
    udp_receipt: Option<(u64, pulsebeam_runtime::sync::oneshot::Receiver<bool>)>,
    tcp_capacity: Option<std::pin::Pin<Box<dyn Future<Output = ()> + Send>>>,
    scoped_media: Option<ScopedMedia>,
    tcp_flows: HashMap<(SocketAddr, SocketAddr), TcpFlow>,
    pending_ingress: Inbox,
    input: Ingress,
    pub(super) writes: Writes,
    rtc_clock: Instant,
    state: RtcState,
    #[cfg(feature = "sim")]
    pub(crate) sim_span: tracing::Span,
}

impl RtcDriver {
    pub(crate) fn new(
        wake: std::task::Waker,
        endpoint: super::EndpointRtc,
        now: Instant,
        #[cfg(feature = "sim")] sim_span: tracing::Span,
    ) -> (Self, Ingress) {
        let (port, pending_ingress) = ingress(wake);
        (
            Self {
                rtc: endpoint.connection,
                sdp: endpoint.sdp,
                native_control: endpoint.native_control,
                encodings: HashMap::new(),
                input_observation: None,
                udp_packets: UdpWork::default(),
                udp_receipt: None,
                tcp_capacity: None,
                scoped_media: None,
                tcp_flows: HashMap::new(),
                pending_ingress,
                input: port.clone(),
                writes: Writes::default(),
                rtc_clock: now,
                state: RtcState::Ready,
                #[cfg(feature = "sim")]
                sim_span,
            },
            port,
        )
    }

    pub(super) fn reap_closed_tcp(&mut self) {
        self.tcp_flows.retain(|_, flow| flow.is_open());
    }

    pub(super) fn bind_tcp_flow(&mut self, mut flow: TcpFlow) -> bool {
        let id = flow.route.id;
        let cancel = flow.cancellation();
        let Some(drain) = flow.take_drain() else {
            return false;
        };
        if !flow.is_open() {
            return false;
        }
        self.reap_closed_tcp();
        let next = flow.route;
        let entry = self.tcp_flows.entry((next.local, next.remote));
        let current = match &entry {
            Entry::Vacant(_) => None,
            Entry::Occupied(entry) => Some(&entry.get().route),
        };
        let change = current.map_or(Change::Bind(next), |&expected| Change::Replace {
            expected,
            next,
        });
        if !matches!(change.decide(current), Update::Install(_)) {
            return false;
        }
        match entry {
            Entry::Vacant(entry) => {
                entry.insert(flow);
            }
            Entry::Occupied(mut entry) => {
                entry.insert(flow);
            }
        }
        self.writes
            .track_flow_socket(id, drain, move || cancel.cancel());
        true
    }

    fn retire_tcp_flow(&mut self, route: FlowRoute) {
        if let Entry::Occupied(entry) = self.tcp_flows.entry((route.local, route.remote))
            && Change::Withdraw(route).decide(Some(&entry.get().route)) == Update::Clear
        {
            entry.remove();
        }
    }

    pub(crate) fn incoming_layers(&self, mid: Mid) -> Option<crate::track::RankedEncodings> {
        let section = self
            .sdp
            .as_ref()?
            .inbound_media
            .iter()
            .find(|info| info.mid.as_ref() == mid.as_str())?;
        crate::track::RankedEncodings::rids(&section.rids)
    }

    #[cfg(test)]
    pub(crate) fn enqueue_ingress(&self, batch: RecvPacketBatch, source_socket: crate::SocketId) {
        assert!(self.input.offer(EndpointInput::Udp((batch, source_socket))));
    }
    pub(super) fn staged_handoff(&self) -> Option<Handoff> {
        let scoped = self.scoped_media.as_ref()?;
        Some(Handoff {
            scope: scoped.scope,
            id: scoped.id,
        })
    }

    pub(super) fn dispatch_handoff(
        &mut self,
        handoff: Handoff,
        permit: Option<crate::fabric::WritePermit>,
    ) -> Option<crate::ice_tcp::SubmittedWrite> {
        let scoped = self
            .scoped_media
            .take_if(|media| media.id == handoff.id && media.scope == handoff.scope)?;
        let Some(permit) = permit.filter(|_| self.rtc.submit_handoff(handoff.id)) else {
            self.resolve_handoff(handoff.id, false);
            return None;
        };
        match scoped.transmit.target {
            TransmitTarget::Udp { remote, .. } => {
                debug_assert!(self.udp_receipt.is_none());
                if let Some(receipt) =
                    self.udp_packets
                        .push_media(remote, scoped.transmit.payload.into(), permit)
                {
                    self.udp_receipt = Some((handoff.id, receipt));
                } else {
                    self.resolve_handoff(handoff.id, false);
                }
            }
            TransmitTarget::IceTcp { local, remote } => {
                let payload = scoped.transmit.payload;
                if let Some(submission) =
                    self.with_tcp_writer(local, remote, scoped.tcp_flow, payload.len(), |writer| {
                        Some(crate::ice_tcp::SubmittedWrite {
                            flow: writer.route.id,
                            grant: Some(permit.authority.grant().clone()),
                            completion: writer.try_send_tracked(payload.into(), permit)?,
                        })
                    })
                {
                    return Some(submission);
                }
                self.resolve_handoff(handoff.id, false);
            }
        }
        None
    }

    fn tcp_flow_for(&self, local: SocketAddr, remote: SocketAddr) -> Option<TcpFlowId> {
        self.input_observation
            .as_ref()
            .filter(|observation| {
                observation.path.protocol == NetworkProtocol::IceTcp
                    && observation.path.local == local
                    && observation.path.remote == remote
            })
            .map_or_else(
                || {
                    self.tcp_flows
                        .get(&(local, remote))
                        .map(|flow| flow.route.id)
                },
                |observation| observation.tcp_flow,
            )
    }

    fn with_tcp_writer<T>(
        &mut self,
        local: SocketAddr,
        remote: SocketAddr,
        flow: Option<TcpFlowId>,
        bytes: usize,
        send: impl FnOnce(&TcpFlow) -> Option<T>,
    ) -> Option<T> {
        let Some(handle) = self
            .tcp_flows
            .get(&(local, remote))
            .filter(|handle| Some(handle.route.id) == flow)
        else {
            metrics::counter!("participant_tcp_egress_dropped_bytes", "reason" => "missing_flow")
                .increment(bytes as u64);
            return None;
        };
        let result = send(handle);
        if result.is_none() {
            let route = handle.route;
            tracing::debug!(%remote, id = ?route.id, "ICE-TCP egress full or closed; retiring flow");
            self.retire_tcp_flow(route);
        }
        result
    }

    #[cfg(test)]
    pub(super) fn fabric_primary_progress(&self, mid: Mid) -> Option<(u64, u64, usize)> {
        let progress = self.rtc.rtp_egress_progress(mid.as_str(), None)?;
        let stats = self.rtc.stats();
        let sender = stats
            .senders
            .iter()
            .find(|s| s.mid.as_ref() == mid.as_str())?;
        Some((progress.primary?, progress.issued?, sender.queued_packets))
    }

    #[cfg(test)]
    pub(super) fn connection_stats(&self) -> pulsebeam_rtc::ConnectionStats {
        self.rtc.stats().connection
    }

    pub(super) fn send_tcp(&mut self, local: SocketAddr, remote: SocketAddr, packet: Vec<u8>) {
        // Deferred replies belong to the original socket, even after EOF.
        let flow = self.tcp_flow_for(local, remote);
        self.tcp_capacity = self
            .with_tcp_writer(local, remote, flow, packet.len(), |writer| {
                writer.try_send(packet).then(|| writer.wait_if_full())
            })
            .flatten()
            .map(|wait| Box::pin(wait) as _);
    }

    pub(super) fn poll_tcp_capacity(&mut self, wake: &std::task::Waker) -> bool {
        if let Some(wait) = &mut self.tcp_capacity {
            if wait
                .as_mut()
                .poll(&mut std::task::Context::from_waker(wake))
                .is_pending()
            {
                return false;
            }
            self.tcp_capacity = None;
        }
        true
    }

    pub(super) fn poll_udp_receipt(&mut self, wake: &std::task::Waker) -> bool {
        use std::{future::Future, pin::Pin, task::Context};
        let Some((id, receipt)) = self.udp_receipt.as_mut() else {
            return true;
        };
        let id = *id;
        let std::task::Poll::Ready(result) = Pin::new(receipt).poll(&mut Context::from_waker(wake))
        else {
            return false;
        };
        self.udp_receipt = None;
        self.resolve_handoff(id, result.unwrap_or(false));
        true
    }

    pub(super) fn handoff_pending(&self, id: u64) -> bool {
        self.rtc.handoff_pending(id)
    }

    pub(super) fn resolve_handoff(&mut self, id: u64, accepted: bool) -> bool {
        let resolved = self.rtc.resolve_handoff(id, accepted);
        self.state.wake_if(resolved);
        resolved
    }

    pub(super) fn set_sender_report_time(
        &mut self,
        clock: &mut crate::clock::reference::MediaClock,
    ) {
        let at = self.rtc_clock.into_std();
        if self.rtc.sender_report_due(at) {
            self.rtc
                .set_sender_report_time(at, clock.sender_report_time(self.rtc_clock));
        }
    }

    fn park(&mut self, deadline: Option<Instant>) -> TransportPollOutput {
        if deadline.is_some_and(|at| at <= self.rtc_clock) {
            return TransportPollOutput::Pending;
        }
        // Only quiescence ends the processed input's attribution window.
        self.input_observation = None;
        self.state = RtcState::Idle(deadline);
        TransportPollOutput::Idle
    }

    pub(super) fn poll_output(
        &mut self,
        observer: Option<&mut AuthenticatedIngressObserver<'_>>,
    ) -> TransportPollOutput {
        if self.udp_packets.is_full() {
            return TransportPollOutput::Pending;
        }
        let now = self.rtc_clock.into();
        let output = match (observer, &self.input_observation) {
            (Some(observer), Some(input)) => self.rtc.poll_with_rtp_observer(
                now,
                &mut |packet: pulsebeam_rtc::AuthenticatedRtp<'_>| {
                    if packet.arrival == input.path.arrival {
                        observer(packet);
                    }
                },
            ),
            _ => self.rtc.poll(now),
        };
        match output {
            Output::Idle { next_wakeup } => self.park(next_wakeup.map(Into::into)),
            Output::Handoff {
                id,
                scope,
                transmit,
            } => {
                let Some(scope) = scope else {
                    self.resolve_handoff(id, false);
                    return TransportPollOutput::Pending;
                };
                let tcp_flow = match transmit.target {
                    TransmitTarget::IceTcp { local, remote } => self.tcp_flow_for(local, remote),
                    _ => None,
                };
                self.scoped_media = Some(ScopedMedia {
                    id,
                    scope,
                    transmit,
                    tcp_flow,
                });
                TransportPollOutput::Pending
            }
            Output::Transmit(tx) => {
                match tx.target {
                    TransmitTarget::Udp { remote, .. } => {
                        let len = tx.payload.len();
                        if !self
                            .udp_packets
                            .push_control(&self.input, remote, tx.payload.into())
                        {
                            metrics::counter!("participant_udp_egress_dropped_bytes", "reason" => "queue_full")
                                .increment(len as u64);
                        }
                    }
                    TransmitTarget::IceTcp { local, remote, .. } => {
                        self.send_tcp(local, remote, tx.payload.into());
                    }
                }
                TransportPollOutput::Transmit
            }
            Output::Event(event) => TransportPollOutput::Event(Box::new(event)),
            Output::Closed(reason) => {
                self.state = RtcState::Closed;
                TransportPollOutput::Closed(reason)
            }
            _ => TransportPollOutput::Pending,
        }
    }
    pub(crate) fn install_data_channel(
        &mut self,
        config: pulsebeam_rtc::DataChannelConfig,
    ) -> Result<pulsebeam_rtc::DataChannelInstallation, pulsebeam_rtc::WriteError> {
        let installation = self
            .rtc
            .install_data_channel(self.rtc_clock.into(), config)
            .map_err(|(reason, _)| reason)?;
        self.state.wake();
        Ok(installation)
    }

    pub(crate) fn data_channel_installation(
        &self,
        installation: pulsebeam_rtc::DataChannelInstallation,
    ) -> Option<pulsebeam_rtc::DataChannelInstallationState> {
        self.rtc.data_channel_installation(installation)
    }

    pub(super) fn install_fabric_data(
        &mut self,
        direction: pulsebeam_rtc::RtpDirection,
        parameters: pulsebeam_proto::data_endpoint::SctpRtpScope,
    ) -> Result<pulsebeam_rtc::DataChannelInstallation, super::policy::ExecutionFailureKind> {
        use super::policy::ExecutionFailureKind;
        let config =
            fabric_data_config(direction, parameters).ok_or(ExecutionFailureKind::Invalid)?;
        self.install_data_channel(config)
            .map_err(|reason| match reason {
                pulsebeam_rtc::WriteError::WouldBlock => ExecutionFailureKind::Capacity,
                _ => ExecutionFailureKind::Conflict,
            })
    }

    pub(super) fn bind_rtp_data(
        &self,
        installation: pulsebeam_rtc::DataChannelInstallation,
        parameters: pulsebeam_proto::data_endpoint::SctpRtpScope,
    ) -> Option<pulsebeam_rtc::RtpDataChannel> {
        if parameters.stream_id != installation.channel().value() {
            return None;
        }
        self.rtc
            .bind_rtp_data_channel(installation, fabric_wire(parameters)?)
    }

    pub(super) fn read_rtp_data<'a>(
        &self,
        binding: pulsebeam_rtc::RtpDataChannel,
        installation: pulsebeam_rtc::DataChannelInstallation,
        message: &'a [u8],
    ) -> Option<pulsebeam_rtc::ChannelMessage<'a>> {
        self.rtc.read_rtp_data(binding, installation, message)
    }

    pub(super) fn request_channel_refresh(
        &mut self,
        installation: pulsebeam_rtc::DataChannelInstallation,
        parameters: pulsebeam_proto::data_endpoint::SctpRtpScope,
    ) -> bool {
        let Some(compound) =
            fabric_wire(parameters).and_then(|wire| wire.receiver_report("edge", None, true))
        else {
            return false;
        };
        let sent = self
            .rtc
            .send_installed_data(self.rtc_clock.into(), installation, compound.into())
            .is_ok();
        self.state.wake_if(sent);
        sent
    }

    pub(super) fn write_channel_entry(
        &mut self,
        batch: pulsebeam_rtc::RtpDataBatch,
        authorized: impl FnMut() -> bool,
    ) -> Result<(), (usize, pulsebeam_rtc::WriteError)> {
        let result = self
            .rtc
            .send_rtp_data_batch(self.rtc_clock.into(), batch, authorized);
        self.state.wake_if(!matches!(result, Err((0, _))));
        result
    }

    pub(super) fn write_rtp_data(
        &mut self,
        binding: pulsebeam_rtc::RtpDataChannel,
        packet: pulsebeam_rtc::ChannelPacket<'_>,
    ) -> Result<(), pulsebeam_rtc::WriteError> {
        self.rtc
            .send_rtp_data(self.rtc_clock.into(), binding, packet)?;
        self.state.wake();
        Ok(())
    }

    pub(crate) fn cancel_data_channel_installation(
        &mut self,
        installation: pulsebeam_rtc::DataChannelInstallation,
    ) -> Result<(), pulsebeam_rtc::WriteError> {
        self.state.wake();
        self.rtc
            .cancel_data_channel_installation(self.rtc_clock.into(), installation)
    }

    pub(crate) fn update_compiled_rtp(
        &mut self,
        patch: pulsebeam_rtc::CompiledRtpConfigurationPatch,
    ) -> Result<(), pulsebeam_rtc::RtpConfigurationError> {
        for binding in &patch.outbound {
            let binding = binding.description();
            if !matches!(binding.encodings.as_slice(), [encoding] if encoding.rid.is_none())
                || Mid::new(&binding.mid).is_err()
            {
                return Err(pulsebeam_rtc::RtpConfigurationError::Unsupported);
            }
        }
        self.rtc.update_compiled_rtp(patch)?;
        self.cancel_stale_handoff();
        self.state.wake();
        Ok(())
    }

    pub(crate) fn set_rtp_encoding_active(
        &mut self,
        primary: u32,
        active: bool,
    ) -> Result<(), pulsebeam_rtc::RtpConfigurationError> {
        self.rtc.set_rtp_encoding_active(primary, active)?;
        self.cancel_stale_handoff();
        self.state.wake();
        Ok(())
    }

    pub(crate) fn discard_rtp(&mut self, mid: Mid) -> bool {
        let discarded = self.rtc.discard_pending_rtp(mid.as_str()).is_ok();
        self.cancel_stale_handoff();
        discarded
    }

    pub(super) fn uses_native_control(&self) -> bool {
        self.native_control.is_some()
    }

    pub(super) fn native_control_payload<'a>(&self, event: &'a Event) -> Option<&'a [u8]> {
        self.native_control
            .as_ref()?
            .receive_payload(event)
            .map(AsRef::as_ref)
    }

    pub(super) fn write_native_control(&mut self, payload: Vec<u8>) {
        if let Some(stream) = self.native_control.as_mut() {
            // A refused datagram is loss. Only the requester retries, with the same identity.
            self.state.wake_if(
                stream
                    .write_payload(
                        &mut self.rtc,
                        self.rtc_clock.into(),
                        &payload.into(),
                        usize::from(pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES),
                    )
                    .is_ok(),
            );
        }
    }

    pub(super) fn write_web_control(
        &mut self,
        installation: pulsebeam_rtc::DataChannelInstallation,
        bytes: Vec<u8>,
    ) {
        let message = bytes.into();
        let accepted = self
            .rtc
            .send_installed_data(self.rtc_clock.into(), installation, message)
            .is_ok();
        self.state.wake_if(accepted);
    }
    pub(super) fn sender_binding(&self, mid: Mid) -> Option<(u32, u8)> {
        self.rtc.rtp_sender(mid.as_str())
    }
    pub(crate) fn stream_tx_ssrc(&self, mid: Mid) -> Option<Ssrc> {
        self.sender_binding(mid).map(|(ssrc, _)| ssrc.into())
    }
    pub(crate) fn set_desired_bitrate(&mut self, bitrate: Bitrate) {
        self.rtc
            .set_desired_bitrate(Some(pulsebeam_rtc::MediaPayloadBitrate::from_bps(
                bitrate.as_bps(),
            )));
        self.state.wake();
    }
    pub(crate) fn authenticated_source(
        &mut self,
        path: AuthenticatedPath,
    ) -> Option<crate::SocketId> {
        self.input_observation
            .as_ref()
            .filter(|observation| observation.path == path)
            .map(|observation| observation.source_socket)
    }
    pub(crate) fn register_encoding(&mut self, info: pulsebeam_rtc::EncodingInfo) {
        if self.encodings.len() >= MAX_ENCODINGS && !self.encodings.contains_key(&info.ssrc.into())
        {
            return;
        }
        self.register_owned_encoding(info);
    }

    // Native callers have already reserved per-resource execution credit and
    // checked this SSRC against the admitted source's index.
    pub(crate) fn register_owned_encoding(&mut self, info: pulsebeam_rtc::EncodingInfo) {
        let (Ok(mid), Ok(rid)) = (
            Mid::new(&info.mid),
            info.rid.as_deref().map(Rid::new).transpose(),
        ) else {
            return;
        };
        if info.payloads.is_empty() {
            return;
        }
        self.encodings
            .entry(info.ssrc.into())
            .or_insert_with(|| Encoding {
                mid,
                rid,
                payload_types: info
                    .payloads
                    .iter()
                    .map(|payload| payload.payload_type)
                    .collect(),
                pending_fabric_report: None,
                fabric_claimed: false,
            });
    }
    pub(super) fn rtp_receive_binding_at(
        &self,
        group: &pulsebeam_rtc::CompiledRtpBinding,
        rank: usize,
    ) -> Option<pulsebeam_rtc::RtpReceiveBinding<'_>> {
        self.rtc.rtp_receive_binding_at(group, rank)
    }

    pub(super) fn sdp_receive_binding(
        &self,
        mid: Mid,
        primary: u32,
    ) -> Option<(SdpSender, pulsebeam_rtc::RtpReceiveBinding<'_>)> {
        let binding = self.rtc.sdp_receive_binding(primary)?;
        if binding.mid != mid.as_str() {
            return None;
        }
        let media = self
            .sdp
            .as_ref()?
            .inbound_media
            .iter()
            .find(|media| media.mid.as_ref() == binding.mid)?;
        let codec = media
            .codecs
            .iter()
            .find(|codec| codec.payload_type == binding.primary_codec.payload_type)?;
        Some((
            SdpSender {
                primary,
                codec: *codec,
            },
            binding,
        ))
    }

    pub(super) fn direct_rtp_output(
        &self,
        mid: Mid,
        primary: u32,
        profile: pulsebeam_core::fabric::Profile,
    ) -> Option<(Mid, u32, pulsebeam_rtc::CodecProfile)> {
        let codec = self.rtc.rtp_egress_profile(mid.as_str(), Some(primary))?;
        let matches = pulsebeam_endpoint::client::rtp::packet_profile(codec) == Some(profile)
            || codec
                .independent_video(u16::MAX, u16::MAX)
                .is_some_and(|video| video.profile() == profile);
        matches.then_some((mid, primary, codec))
    }

    pub(super) fn local_rtp_output_form(
        &self,
        mid: Mid,
        primary: u32,
    ) -> Option<pulsebeam_endpoint::client::ingress::ExtensionForm> {
        self.rtc
            .rtp_egress_extension_form(mid.as_str(), Some(primary))
    }

    pub(super) fn fabric_rtp_answer_fid(&self, mid: Mid, primary: u32) -> Option<[u32; 2]> {
        self.rtc.rtp_egress_answer_fid(mid.as_str(), primary)
    }

    pub(super) fn fabric_rtp_extension_id(&self, mid: Mid, primary: u32, uri: &str) -> Option<u8> {
        self.rtc
            .rtp_egress_extension_id(mid.as_str(), Some(primary), uri)
    }

    pub(super) fn bind_fabric_sender(
        &self,
        leg: &mut pulsebeam_endpoint::client::egress::SenderLeg,
    ) -> Option<pulsebeam_rtc::SenderId> {
        leg.bind_sender(&self.rtc).map(|progress| progress.sender)
    }

    pub(super) fn restore_repair(&mut self, miss: pulsebeam_rtc::RepairMiss, payload: &[u8]) {
        self.state.wake_if(
            self.rtc
                .restore_repair(self.rtc_clock.into(), miss, payload),
        );
    }

    pub(super) fn retire_fabric_rtp_scope(&mut self, scope: pulsebeam_rtc::MediaScope) {
        if self.rtc.retire_rtp_scope(scope).is_ok() {
            self.cancel_stale_handoff();
            self.state.wake();
        }
    }

    pub(super) fn discard_pending_fabric_rtp(&mut self, scope: pulsebeam_rtc::MediaScope) -> bool {
        if self.rtc.discard_pending_rtp_scope(scope).is_err() {
            return false;
        }
        self.cancel_stale_handoff();
        self.state.wake();
        true
    }

    fn cancel_stale_handoff(&mut self) {
        // Only an offer can be withdrawn. Submitted work still owes a receipt.
        if let Some(media) = self
            .scoped_media
            .take_if(|media| !self.rtc.handoff_pending(media.id))
        {
            self.resolve_handoff(media.id, false);
        }
    }

    fn record_batch(_stats: pulsebeam_endpoint::client::egress::BatchStats) {
        #[cfg(feature = "sim")]
        for _ in 0.._stats.av1_dd {
            crate::sim_metrics::record_routing_counter("fabric_rtp_av1_dd_enqueued");
        }
        #[cfg(feature = "sim")]
        for _ in 0.._stats.av1_wan {
            crate::sim_metrics::record_routing_counter("fabric_rtp_av1_wan_enqueued");
        }
    }
    pub(super) fn queue_fabric_rtp(
        &mut self,
        leg: &mut pulsebeam_endpoint::client::egress::SenderLeg,
        scope: pulsebeam_rtc::MediaScope,
        source: pulsebeam_endpoint::client::egress::SourceMetadata,
        packet: pulsebeam_endpoint::client::egress::CandidatePacket<'_>,
    ) -> Result<(), pulsebeam_endpoint::client::egress::AdmissionError> {
        use pulsebeam_endpoint::client::egress::AdmissionError;

        // Let already protected UDP datagrams cross the adapter before
        // committing a cut. At this point they cannot be scoped by sender.
        if leg.changes_epoch(scope) && !self.udp_packets.is_empty() {
            return Err(AdmissionError::Rtc(pulsebeam_rtc::WriteError::WouldBlock));
        }
        Self::record_batch(leg.admit::<{ cfg!(feature = "sim") }>(
            &mut self.rtc,
            self.rtc_clock.into(),
            scope,
            source,
            packet,
        )?);
        self.state.wake();
        Ok(())
    }

    pub(super) fn queue_fabric_rtp_batch<'p>(
        &mut self,
        leg: &mut pulsebeam_endpoint::client::egress::SenderLeg,
        scope: pulsebeam_rtc::MediaScope,
        source: pulsebeam_endpoint::client::egress::SourceMetadata,
        packets: impl ExactSizeIterator<Item = pulsebeam_endpoint::client::egress::CandidatePacket<'p>>,
    ) -> Result<(), pulsebeam_endpoint::client::egress::AdmissionError> {
        if leg.changes_epoch(scope) && !self.udp_packets.is_empty() {
            return Err(pulsebeam_endpoint::client::egress::AdmissionError::Rtc(
                pulsebeam_rtc::WriteError::WouldBlock,
            ));
        }
        Self::record_batch(leg.admit_batch::<{ cfg!(feature = "sim") }>(
            &mut self.rtc,
            self.rtc_clock.into(),
            scope,
            source,
            packets,
        )?);
        self.state.wake();
        Ok(())
    }

    pub(crate) fn retire_encoding(&mut self, ssrc: u32) {
        self.encodings.remove(&ssrc.into());
    }
    pub(super) fn accepts_primary(
        &mut self,
        header: &pulsebeam_rtc::RtpHeader,
        mid: Mid,
        rid: Option<Rid>,
    ) -> bool {
        let Some(encoding) = self.encodings.get_mut(&header.ssrc.into()) else {
            return false;
        };
        if encoding.mid != mid
            || encoding.rid.is_some_and(|known| Some(known) != rid)
            || !encoding.payload_types.contains(&header.payload_type)
        {
            return false;
        }
        encoding.rid = rid;
        true
    }

    pub(super) fn defer_fabric_sender_report(&mut self, report: pulsebeam_rtc::SenderReport) {
        if let Some(encoding) = self.encodings.get_mut(&report.ssrc.into())
            && !encoding.fabric_claimed
        {
            let _ = DeferredReport::record(&mut encoding.pending_fabric_report, report);
        }
    }

    pub(super) fn claim_fabric_sender_report(
        &mut self,
        ssrc: u32,
        mid: Mid,
    ) -> Option<DeferredReport> {
        let encoding = self.encodings.get_mut(&ssrc.into())?;
        if encoding.mid != mid || std::mem::replace(&mut encoding.fabric_claimed, true) {
            return None;
        }
        encoding.pending_fabric_report.take()
    }

    pub(crate) fn keyframe_request(
        &self,
        ssrc: u32,
        kind: pulsebeam_rtc::PictureRequest,
    ) -> Option<KeyframeRequest> {
        let mid = Mid::new(self.rtc.rtp_sender_mid(ssrc)?).ok()?;
        Some(KeyframeRequest {
            kind,
            mid,
            rid: None,
        })
    }
    pub(crate) fn has_pending_ingress(&mut self) -> bool {
        self.pending_ingress.front_mut().is_some()
    }
    pub(crate) fn clock(&self) -> Instant {
        self.rtc_clock
    }
    pub(crate) fn advance_clock(&mut self, now: Instant) {
        self.rtc_clock = self.rtc_clock.max(now);
        if self.deadline().is_some_and(|at| at <= self.rtc_clock) {
            self.state.wake();
        }
    }
    pub(super) fn ready(&self) -> bool {
        self.state == RtcState::Ready
    }
    pub(super) fn deadline(&self) -> Option<Instant> {
        match self.state {
            RtcState::Idle(deadline) => deadline,
            RtcState::Ready | RtcState::Closed => None,
        }
    }
    pub(super) fn is_exited(&self) -> bool {
        self.state == RtcState::Closed
    }
    pub(super) fn has_tcp_flows(&self) -> bool {
        !self.tcp_flows.is_empty()
    }
    pub(super) fn request_fabric_repair(&mut self, ssrc: u32, position: u64) -> bool {
        let accepted = self.rtc.request_rtp_repair(ssrc, position).is_ok();
        self.state.wake_if(accepted);
        accepted
    }

    pub(super) fn request_full_intra(&mut self, now: Instant, ssrc: u32) -> bool {
        let accepted = self.rtc.request_full_intra(now.into_std(), ssrc).is_ok();
        self.state.wake_if(accepted);
        accepted
    }

    pub(super) fn request_fabric_refresh(&mut self, ssrc: u32) -> bool {
        let accepted = self.rtc.request_keyframe(ssrc).is_ok();
        self.state.wake_if(accepted);
        accepted
    }

    pub(super) fn service_ingress_before_drain(&mut self) {
        if self.ready()
            && self.tcp_capacity.is_none()
            && self.has_pending_ingress()
            && self.rtc.can_advance_ingress()
        {
            self.receive_pending();
        }
    }

    pub(crate) fn receive_pending(&mut self) -> IngressResult {
        let (protocol, local, remote, received_at, tcp_flow, source_socket, input) =
            match self.pending_ingress.front_mut() {
                Some(EndpointInput::Udp((batch, source_socket))) => {
                    let source_socket = *source_socket;
                    let (remote, local, received_at) = (batch.src, batch.dst, batch.received_at);
                    let batch_ecn = batch.ecn.map(|ecn| match ecn {
                        Ecn::NotEct => EcnCodepoint::NotEct,
                        Ecn::Ect0 => EcnCodepoint::Ect0,
                        Ecn::Ect1 => EcnCodepoint::Ect1,
                        Ecn::Ce => EcnCodepoint::Ce,
                    });
                    let Some(packet) = batch.next_packet() else {
                        self.pending_ingress.pop();
                        return IngressResult::Empty;
                    };
                    let payload = rtc_bytes(packet);
                    if batch.offset == batch.len {
                        self.pending_ingress.pop();
                    }
                    (
                        NetworkProtocol::Udp,
                        local,
                        remote,
                        received_at,
                        None,
                        source_socket,
                        NetworkInput::Udp {
                            local,
                            remote,
                            ecn: batch_ecn,
                            payload,
                        },
                    )
                }
                Some(EndpointInput::Tcp(_)) => {
                    let Some(EndpointInput::Tcp(input)) = self.pending_ingress.pop() else {
                        return IngressResult::Empty;
                    };
                    let packet = match input {
                        TcpInput::Frame(packet) => packet,
                        TcpInput::Adopt(adoption) => {
                            let Adoption {
                                flow,
                                first_stun,
                                reply,
                            } = *adoption;
                            let route = flow.route;
                            if first_stun.route != route
                                || reply.is_closed()
                                || !self.bind_tcp_flow(flow)
                            {
                                return IngressResult::Empty;
                            }
                            if reply.send(self.input.clone()).is_err() {
                                self.retire_tcp_flow(route);
                                return IngressResult::Empty;
                            }
                            first_stun
                        }
                    };
                    let route = packet.route;
                    if !owns(
                        self.tcp_flows
                            .get(&(route.local, route.remote))
                            .map(|flow| &flow.route),
                        &route,
                    ) {
                        return IngressResult::Empty;
                    }
                    let FlowRoute {
                        local,
                        remote,
                        id,
                        address,
                    } = packet.route;

                    (
                        NetworkProtocol::IceTcp,
                        local,
                        remote,
                        packet.received_at,
                        Some(id),
                        address.socket,
                        NetworkInput::IceTcp {
                            local,
                            remote,
                            payload: packet.packet.into(),
                        },
                    )
                }
                None => return IngressResult::Empty,
            };
        let arrival = received_at.monotonic;
        self.input_observation = Some(InputObservation {
            path: AuthenticatedPath {
                protocol,
                local,
                remote,
                arrival: arrival.into(),
            },
            source_socket,
            tcp_flow,
        });
        // Another worker can enqueue after our turn sampled its clock.
        self.advance_clock(arrival);
        if let Err(error) = self
            .rtc
            .receive(self.rtc_clock.into(), arrival.into(), input)
        {
            metrics::counter!("participant_ingress_rtc_rejected").increment(1);
            tracing::debug!(?error, %remote, "RTC rejected ingress");
        }
        self.state.wake();
        IngressResult::Received
    }
    pub(crate) fn disconnect(&mut self) {
        self.pending_ingress.close();
        self.input_observation = None;
        self.udp_receipt = None;
        self.tcp_capacity = None;
        self.udp_packets.discard();
        self.tcp_flows.clear();
        self.rtc.abort();
        self.state.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ice_tcp::TcpPacket;
    use crate::media::MediaKind;
    use std::time::Duration;

    #[test]
    fn mixed_ingress_keeps_fifo_and_never_moves_tcp_output_to_a_replacement_flow() {
        let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.16");
        pulsebeam_runtime::testing::run_local(host, async move {
            let (accepted, _, binding) =
                crate::control::application_only_test_connection_and_binding();
            let local = "127.0.0.1:6000".parse().unwrap();
            let remote = "127.0.0.1:5000".parse().unwrap();
            let address = crate::SocketBinding::new(crate::SocketId::new(0), 7);
            let (mut transport, port) = RtcDriver::new(
                std::task::Waker::noop().clone(),
                accepted.into(),
                Instant::now(),
                #[cfg(feature = "sim")]
                tracing::Span::none(),
            );
            let (flow, mut original_output, _drain) =
                crate::ice_tcp::fixture_with_drain(address, local, remote);
            let original = flow.route;
            let (reply, mut adopted) = pulsebeam_runtime::sync::oneshot::channel();
            // A pinned reader can post after the endpoint sampled this turn.
            let turn = transport.clock();
            let mut first = TcpPacket::fixture(original, &binding);
            let arrival = turn.checked_add(Duration::from_millis(1)).unwrap();
            first.received_at.monotonic = arrival;
            assert!(
                port.offer(EndpointInput::Tcp(TcpInput::Adopt(Box::new(Adoption {
                    flow,
                    first_stun: first,
                    reply
                }))))
            );
            assert!(matches!(
                adopted.try_recv(),
                Err(pulsebeam_runtime::sync::oneshot::error::TryRecvError::Empty)
            ));
            transport.enqueue_ingress(
                RecvPacketBatch {
                    src: remote,
                    dst: local,
                    buf: vec![0],
                    stride: 1,
                    len: 1,
                    transport: pulsebeam_runtime::net::Transport::Udp(
                        pulsebeam_runtime::net::UdpMode::Scalar,
                    ),
                    received_at: pulsebeam_runtime::net::ReceiveTime {
                        monotonic: turn,
                        ..pulsebeam_runtime::net::ReceiveTime::now()
                    },
                    ecn: None,
                    offset: 0,
                },
                address.socket,
            );
            let receive_and_drain = |transport: &mut RtcDriver, expected: NetworkProtocol| {
                assert!(matches!(
                    transport.receive_pending(),
                    IngressResult::Received
                ));
                assert_eq!(
                    transport.input_observation.as_ref().unwrap().path.protocol,
                    expected
                );
                loop {
                    match transport.poll_output(None) {
                        TransportPollOutput::Idle => break,
                        TransportPollOutput::Event(event) => {
                            if let Event::AuthenticatedPath(path) = *event {
                                assert_eq!(
                                    transport.authenticated_source(path),
                                    Some(crate::SocketId::new(0))
                                );
                            }
                        }
                        TransportPollOutput::Pending | TransportPollOutput::Transmit => {}
                        TransportPollOutput::Closed(reason) => {
                            panic!("unexpected close: {reason:?}")
                        }
                    }
                }
            };
            receive_and_drain(&mut transport, NetworkProtocol::IceTcp);
            // The reply fills the one-slot writer. Only a dequeue can resume output.
            let (mut wakes, wake) = pulsebeam_runtime::rt::EndpointWake::pair();
            assert!(!transport.poll_tcp_capacity(&wake));
            assert!(!wakes.take());
            assert!(original_output.try_recv().is_ok());
            assert!(wakes.take());
            assert!(transport.poll_tcp_capacity(&wake));
            let port = adopted.try_recv().unwrap();
            assert!(
                port.offer(EndpointInput::Tcp(TcpInput::Frame(TcpPacket::fixture(
                    original, &binding
                ))))
            );
            assert_eq!(transport.clock(), arrival);
            receive_and_drain(&mut transport, NetworkProtocol::Udp);
            assert_eq!(transport.clock(), arrival);
            transport.retire_tcp_flow(original);
            let (replacement, mut replacement_output, _replacement_drain) =
                crate::ice_tcp::fixture_with_drain(address, local, remote);
            let replacement_route = replacement.route;
            assert!(transport.bind_tcp_flow(replacement));
            assert!(matches!(transport.receive_pending(), IngressResult::Empty));
            assert!(replacement_output.try_recv().is_err());
            // Late close and frame events cannot retire or feed a successor.
            transport.retire_tcp_flow(original);
            assert!(
                port.offer(EndpointInput::Tcp(TcpInput::Frame(TcpPacket::fixture(
                    original, &binding
                ))))
            );
            assert!(matches!(transport.receive_pending(), IngressResult::Empty));
            assert_eq!(
                transport.tcp_flows.get(&(local, remote)).unwrap().route,
                replacement_route
            );
            assert!(
                transport
                    .tcp_flows
                    .get(&(local, remote))
                    .unwrap()
                    .try_send(b"new".to_vec())
            );
            assert_eq!(replacement_output.try_recv().unwrap().payload, b"new");
            for _ in 0..pulsebeam_runtime::net::BATCH_SIZE {
                assert!(
                    transport
                        .udp_packets
                        .push_control(&transport.input, remote, vec![1])
                );
            }
            assert!(
                !transport
                    .udp_packets
                    .push_control(&transport.input, remote, vec![2])
            );
            assert!(matches!(
                transport.poll_output(None),
                TransportPollOutput::Pending
            ));
            transport.disconnect();
            assert!(matches!(
                transport.poll_output(None),
                TransportPollOutput::Closed(_)
            ));
            assert!(!transport.has_pending_ingress());
            assert!(transport.tcp_flows.is_empty());
        });
    }

    #[test]
    fn deferred_reports_cannot_choose_a_clock_by_event_order() {
        use crate::clock::reference::MediaClock;
        use crate::rtp::publisher_clock::PublisherClock;
        use pulsebeam_clock::time::{Binding, ClockRate, DomainId, Generation, GlobalInstant};

        let start = Instant::now();
        let now = start + Duration::from_secs(1);
        let mid = Mid::new("audio").unwrap();
        let first = pulsebeam_rtc::SenderReport {
            arrival: now.into(),
            ssrc: 5,
            ntp_seconds: u32::MAX - 1,
            ntp_fraction: 0,
            rtp_timestamp: 48_000,
        };
        let conflict = pulsebeam_rtc::SenderReport {
            rtp_timestamp: 0,
            ..first
        };
        // The pair spans more than the admission slack. Neither report
        // may be lost when both arrive before the publication is claimed.
        let prior = pulsebeam_rtc::SenderReport {
            arrival: start.into(),
            ntp_seconds: first.ntp_seconds - 1,
            rtp_timestamp: 0,
            ..first
        };
        let drift = pulsebeam_rtc::SenderReport {
            rtp_timestamp: 48_100,
            ..first
        };
        for (reports, aligned) in [
            ([first, first, first], true),
            ([first, conflict, first], false),
            ([conflict, first, conflict], false),
            ([first, conflict, drift], false),
            ([prior, first, first], true),
            ([prior, drift, drift], false),
        ] {
            for split in 0..=reports.len() {
                let (mut transport, _) = RtcDriver::new(
                    std::task::Waker::noop().clone(),
                    crate::control::application_only_test_connection().into(),
                    start,
                    #[cfg(feature = "sim")]
                    tracing::Span::none(),
                );
                transport.register_encoding(pulsebeam_rtc::EncodingInfo {
                    mid: mid.as_str().into(),
                    ssrc: first.ssrc,
                    kind: MediaKind::Audio,
                    rid: None,
                    payloads: Box::new([pulsebeam_rtc::RtpPayloadInfo {
                        payload_type: 111,
                        clock_rate: 48_000,
                    }]),
                });
                for report in &reports[..split] {
                    transport.defer_fabric_sender_report(*report);
                }
                let claim = if split == 0 { start } else { now };
                let reference = MediaClock::fixture(
                    start,
                    GlobalInstant::from_nanos(2_085_978_493_000_000_000),
                )
                .now(claim)
                .unwrap();
                let mut clock = PublisherClock::admit(
                    Binding {
                        domain: DomainId(1),
                        generation: Generation(0),
                    },
                    first.ssrc,
                    ClockRate::OPUS,
                    claim,
                    &reference,
                    transport.claim_fabric_sender_report(first.ssrc, mid),
                )
                .unwrap();
                for report in &reports[split..] {
                    let _ = clock.report(*report, now);
                }
                let initial = clock.assign_sample(0, 48_000, now, now);
                assert_eq!(
                    initial.timing_at(&clock, now).unwrap().source.is_some(),
                    aligned,
                    "{split} reports before claim: {reports:?}"
                );
                assert_eq!(clock.report(first, now), Err(pulsebeam_clock::Error::Stale));
                if !aligned && reports[0].arrival == reports[1].arrival {
                    let retry = now + Duration::from_millis(1);
                    for report in reports {
                        let copy = pulsebeam_rtc::SenderReport {
                            arrival: retry.into(),
                            ..report
                        };
                        assert_eq!(
                            clock.report(copy, retry),
                            Err(pulsebeam_clock::Error::Stale)
                        );
                    }
                }

                let later = now + std::time::Duration::from_secs(1);
                clock
                    .report(
                        pulsebeam_rtc::SenderReport {
                            arrival: later.into(),
                            ntp_seconds: u32::MAX,
                            rtp_timestamp: 96_000,
                            ..first
                        },
                        later,
                    )
                    .unwrap();
                let renewed = clock.assign_sample(0, 96_000, later, later);
                assert!(renewed.timing_at(&clock, later).unwrap().source.is_some());
                assert_eq!(renewed.timestamp.wrapping_sub(initial.timestamp), 48_000);
            }
        }
    }

    #[test]
    fn ingress_uses_accepted_encoding_formats_not_bootstrap_media() {
        let accepted = crate::control::application_only_test_connection();
        let (mut transport, _) = RtcDriver::new(
            std::task::Waker::noop().clone(),
            accepted.into(),
            Instant::now(),
            #[cfg(feature = "sim")]
            tracing::Span::none(),
        );
        assert!(transport.sdp.as_ref().unwrap().inbound_media.is_empty());
        let mid = Mid::new("dynamic").unwrap();
        let info = |ssrc, payload_type, kind| pulsebeam_rtc::EncodingInfo {
            mid: mid.as_str().into(),
            ssrc,
            kind,
            rid: None,
            payloads: Box::new([pulsebeam_rtc::RtpPayloadInfo {
                payload_type,
                clock_rate: 48_000,
            }]),
        };
        let report = pulsebeam_rtc::SenderReport {
            arrival: std::time::Instant::now(),
            ssrc: 0,
            ntp_seconds: 1,
            ntp_fraction: 0,
            rtp_timestamp: 2000,
        };
        transport.defer_fabric_sender_report(report);
        transport.register_encoding(info(0, 111, MediaKind::Audio));
        // SSRC-only reports from before registration do not enter Fabric.
        assert!(
            transport
                .encodings
                .get(&0.into())
                .unwrap()
                .pending_fabric_report
                .is_none()
        );
        transport.defer_fabric_sender_report(report);
        assert_eq!(
            transport.claim_fabric_sender_report(0, Mid::new("other").unwrap()),
            None
        );
        assert_eq!(
            transport.claim_fabric_sender_report(0, mid),
            Some(DeferredReport::new(report))
        );
        transport.defer_fabric_sender_report(report);
        assert_eq!(transport.claim_fabric_sender_report(0, mid), None);
        let mut header = pulsebeam_rtc::RtpHeader {
            sequence: 65535,
            timestamp: 2400,
            ssrc: 0,
            payload_type: 111,
            marker: true,
        };
        assert!(transport.accepts_primary(&header, mid, None));
        assert!(!transport.accepts_primary(&header, Mid::new("other").unwrap(), None));
        let rid = Rid::new("late").unwrap();
        header.payload_type = 112;
        assert!(!transport.accepts_primary(&header, mid, Some(rid)));
        header.payload_type = 111;
        assert!(transport.accepts_primary(&header, mid, Some(rid)));
        assert!(!transport.accepts_primary(&header, mid, None));
        assert!(!transport.accepts_primary(&header, mid, Some(Rid::new("other").unwrap())));
        transport.retire_encoding(0);
        transport.register_encoding(info(1, 112, MediaKind::Audio));
        assert!(!transport.accepts_primary(&header, mid, Some(rid)));
        header.ssrc = 1;
        header.payload_type = 112;
        assert!(transport.accepts_primary(&header, mid, None));
        transport.defer_fabric_sender_report(pulsebeam_rtc::SenderReport { ssrc: 1, ..report });
        transport.retire_encoding(1);
        transport.register_encoding(info(1, 112, MediaKind::Audio));
        assert_eq!(transport.claim_fabric_sender_report(1, mid), None);
        transport.register_encoding(info(2, 96, MediaKind::Video));
        header.ssrc = 2;
        header.payload_type = 96;
        assert!(transport.accepts_primary(&header, mid, None));
        transport.defer_fabric_sender_report(pulsebeam_rtc::SenderReport { ssrc: 2, ..report });
        assert_eq!(
            transport.claim_fabric_sender_report(2, mid),
            Some(DeferredReport::new(pulsebeam_rtc::SenderReport {
                ssrc: 2,
                ..report
            }))
        );
    }

    #[test]
    fn sender_lookups_follow_only_committed_rtc_bindings() {
        use pulsebeam_rtc::{
            PacketFeedbackKind, RtcpParameters, RtpBinding, RtpCapabilities, RtpCodec,
            RtpCodecCapability, RtpCodecParameters, RtpConfigurationError, RtpConfigurationPatch,
            RtpEncoding, RtpExtensionMapping,
        };
        use std::collections::BTreeSet;

        let accepted = crate::control::application_only_test_connection();
        let (mut transport, _) = RtcDriver::new(
            std::task::Waker::noop().clone(),
            accepted.into(),
            Instant::now(),
            #[cfg(feature = "sim")]
            tracing::Span::none(),
        );
        let parameters = RtpCodecParameters {
            name: Some("vp8".into()),
            clock_rate: 90_000,
            channels: None,
            fmtp: Default::default(),
            feedback: BTreeSet::from(["transport-cc".into(), "nack".into()]),
        };
        let extensions = [pulsebeam_rtc::MID_EXTENSION, pulsebeam_rtc::TWCC_EXTENSION];
        transport
            .rtc
            .set_rtp_capabilities(RtpCapabilities {
                codecs: vec![RtpCodecCapability {
                    parameters: parameters.clone(),
                    repair: true,
                }],
                extensions: extensions.into_iter().map(str::to_owned).collect(),
                feedback: PacketFeedbackKind::TransportWide,
                limits: Default::default(),
            })
            .unwrap();
        let compiler = transport.rtc.rtp_binding_compiler().unwrap();
        let binding = |mid: &str, ssrc, repair| RtpBinding {
            mid: mid.into(),
            kind: MediaKind::Video,
            codec: RtpCodec {
                payload_type: 96,
                repair_payload_type: Some(97),
                parameters: parameters.clone(),
            },
            encodings: vec![RtpEncoding {
                primary: ssrc,
                repair: Some(repair),
                rid: None,
                active: true,
            }],
            extensions: extensions
                .into_iter()
                .zip([1, 2])
                .map(|(uri, id)| RtpExtensionMapping {
                    id,
                    uri: uri.into(),
                })
                .collect(),
            rtcp: RtcpParameters {
                cname: "patch-fixture".into(),
                reduced_size: false,
            },
            extmap_allow_mixed: None,
        };
        let patch = |inbound, outbound, remove_encodings| {
            compiler
                .compile_patch(RtpConfigurationPatch {
                    inbound,
                    outbound,
                    remove_encodings,
                })
                .unwrap()
        };
        let old = binding("old", 100, 101);
        let keep = binding("keep", 300, 301);
        let old_mid = Mid::new("old").unwrap();
        let keep_mid = Mid::new("keep").unwrap();
        let new = binding("new", 400, 401);
        transport
            .update_compiled_rtp(patch(
                vec![binding("input", 200, 201)],
                vec![old.clone(), keep],
                BTreeSet::new(),
            ))
            .unwrap();
        assert_eq!(transport.rtc.rtp_sender_mid(100), Some("old"));
        assert_eq!(transport.rtc.rtp_sender_mid(101), None);
        assert_eq!(transport.rtc.rtp_sender_mid(200), None);
        let before = transport.rtc.rtp_configuration();
        let now = transport.clock();
        assert!(matches!(
            transport.park(Some(now)),
            TransportPollOutput::Pending
        ));
        assert!(transport.ready());
        assert!(matches!(transport.park(None), TransportPollOutput::Idle));
        transport.advance_clock(now + Duration::from_secs(2));
        transport.advance_clock(now);
        assert_eq!(transport.clock(), now + Duration::from_secs(2));
        assert!(!transport.ready());
        assert_eq!(transport.deadline(), None);
        assert!(!transport.is_exited());
        assert_eq!(
            transport.update_compiled_rtp(patch(
                vec![],
                vec![new.clone(), binding("collision", 201, 202)],
                BTreeSet::from([100]),
            )),
            Err(RtpConfigurationError::Collision)
        );
        assert_eq!(transport.rtc.rtp_configuration(), before);
        assert!(!transport.ready());
        assert_eq!(transport.stream_tx_ssrc(old_mid), Some(100.into()));
        assert_eq!(transport.stream_tx_ssrc(keep_mid), Some(300.into()));
        assert_eq!(transport.rtc.rtp_sender_mid(400), None);

        let mut paused = old.clone();
        paused.encodings[0].active = false;
        transport
            .update_compiled_rtp(patch(vec![], vec![paused], BTreeSet::new()))
            .unwrap();
        assert!(transport.ready());
        assert_eq!(transport.stream_tx_ssrc(old_mid), Some(100.into()));
        transport
            .update_compiled_rtp(patch(vec![], vec![new], BTreeSet::from([100])))
            .unwrap();
        assert_eq!(transport.stream_tx_ssrc(old_mid), None);
        assert_eq!(transport.rtc.rtp_sender_mid(100), None);
        assert_eq!(transport.rtc.rtp_sender("new"), Some((400, 96)));
        assert_eq!(transport.stream_tx_ssrc(keep_mid), Some(300.into()));
        assert_eq!(
            transport.update_compiled_rtp(patch(vec![], vec![old], BTreeSet::new())),
            Err(RtpConfigurationError::Collision)
        );
        assert_eq!(transport.stream_tx_ssrc(old_mid), None);
    }
}
