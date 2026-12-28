#![allow(
    clippy::arithmetic_side_effects,
    clippy::disallowed_types,
    reason = "SCTP admission bounds credit arithmetic; Bytes transfers completed packets into events without copying"
)]

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::Instant,
};

use bytes::Bytes;
use dcsctp::api::{
    DcSctpSocket, LifecycleId, Message, Options, PpId, ResetStreamsError, SendError, SendOptions,
    Socket, SocketEvent, SocketState, SocketTime, StreamId,
};

use crate::{
    AcceptError, ConnectionLimits, DataChannelConfig, DataChannelEvent, DataChannelFraming,
    DataChannelId, Event, WriteError, negotiation::SctpSessionFacts,
};

mod ownership;
#[cfg(test)]
mod ownership_proof;

use ownership::{Delivery, Generation, StreamUse};

/// One RTC-owned installation lifetime. Copying this token does not grant SID reuse.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DataChannelInstallation {
    context: [u8; 32],
    channel: DataChannelId,
    lifetime: Generation,
}

impl DataChannelInstallation {
    pub const fn channel(self) -> DataChannelId {
        self.channel
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataChannelInstallationState {
    Pending,
    Open { at: Instant },
    Closed,
}

const BINARY_PPID: PpId = PpId(53);
const MAX_WORK_PER_CALL: usize = 256;
const LIFECYCLE_BYTES: usize = std::mem::size_of::<(u64, usize)>();
const CHANNEL_BYTES: usize = std::mem::size_of::<(StreamId, Channel)>();
const EVENT_BYTES: usize = std::mem::size_of::<QueuedEvent>();
#[cfg(test)]
const PACKET_BYTES: usize = std::mem::size_of::<Vec<u8>>();
const CHANNEL_NOTIFICATIONS: u8 = 3;
const RESET_BYTES: usize =
    std::mem::size_of::<(StreamId, ResetState)>() + std::mem::size_of::<StreamId>();
const SCTP_MTU: usize = 1_191;

// TLSPlaintext limit, independent of the local send MTU.
const MAX_INBOUND_PACKET: usize = 1 << 14;
const MIN_RECEIVE_WINDOW: usize = 64 * 1024;

pub(crate) struct BufferLimits {
    receive_window_bytes: usize,
    send_buffer_bytes: usize,
}

pub(crate) const fn receive_message_bytes(limits: ConnectionLimits) -> usize {
    // Zero on the wire means unlimited.
    if limits.max_inbound_data_message_bytes == 0 {
        1
    } else {
        limits.max_inbound_data_message_bytes
    }
}

pub(crate) const fn buffer_limits(limits: ConnectionLimits) -> Option<BufferLimits> {
    // dcSCTP 0.1.17 stops accepting DATA at 90% of this window, even for
    // the final fragment. Leave margin above 10/9 for its f32 conversion.
    let message = receive_message_bytes(limits);
    let Some(window) = message.checked_add(message.div_ceil(8)) else {
        return None;
    };
    let receive_window_bytes = if window < MIN_RECEIVE_WINDOW {
        MIN_RECEIVE_WINDOW
    } else {
        window
    };
    let send_buffer_bytes = limits.max_buffered_data_bytes;
    if receive_window_bytes > u32::MAX as usize || send_buffer_bytes > u32::MAX as usize {
        return None;
    }
    Some(BufferLimits {
        receive_window_bytes,
        send_buffer_bytes,
    })
}

impl BufferLimits {
    fn receive_reservation(&self) -> Option<usize> {
        // Every admitted DATA chunk owns at least one byte. Charge a full
        // message slot plus TSN/MID/FSN per possible fragment and room to
        // coalesce it. Ordered and unordered stream indexes can outlive data.
        const FRAGMENT: usize = size_of::<(Message, u32, u32, u32)>() + 2;
        const STREAMS: usize = 2 * (u16::MAX as usize + 1) * size_of::<(StreamId, Vec<Message>)>();
        self.receive_window_bytes
            .checked_add(MAX_INBOUND_PACKET)?
            .checked_mul(FRAGMENT)?
            .checked_add(STREAMS)
    }
}

enum WriteRetry {
    Idle,
    Blocked,
    Ready,
}

pub(crate) struct Association {
    context: [u8; 32],
    socket: Socket,
    origin: Instant,
    now: Instant,

    max_inbound_message_bytes: usize,
    peer_max_message_bytes: usize,
    max_outbound_message_bytes: usize,
    max_buffered_bytes: usize,
    max_runtime_bytes: usize,
    max_packet_bytes: usize,
    outgoing_packet_bytes: usize,
    future_events: usize,
    channels: BTreeMap<StreamId, Channel>,
    pending_installations: BTreeMap<StreamId, Channel>,
    installation_cursor: Option<StreamId>,
    outgoing: VecDeque<Vec<u8>>,
    events: VecDeque<QueuedEvent>,
    lifecycles: BTreeMap<u64, usize>,
    next_lifecycle: u64,
    pub(crate) incomplete_messages: u64,
    pub(crate) unconfirmed_messages: u64,
    next_channel_lifetime: u64,
    resetting: BTreeMap<StreamId, ResetState>,
    ready_resets: BTreeSet<StreamId>,
    reset_all_cursor: Option<StreamId>,

    reset_runtime_bytes: usize,

    buffered_payload_bytes: usize,
    write_retry: WriteRetry,
    queued_inbound_payload_bytes: usize,
    shutdown_deadline: Option<Instant>,
    stopped: bool,
    // Native queues have no peek; an exhausted bounded drain needs a continuation.
    native_drain_exhausted: bool,
}

// SAFETY: dcsctp 0.1.17 uses Rc/RefCell only to share bookkeeping inside one
// Socket. Association uniquely owns that socket, never exposes a dcsctp handle,
// and all access requires &mut self, so moving the complete ownership graph to
// another thread cannot create concurrent access or a cross-thread drop race.
unsafe impl Send for Association {}

struct QueuedEvent {
    event: DataChannelEvent,
    retained_payload_bytes: usize,
}

impl DataChannelFraming {
    fn packet_bytes(self) -> usize {
        match self {
            Self::Primary(_, wire) => wire.primary().wire_budget(),
            Self::Resource(wire) => wire.wire_budget(),
        }
    }

    fn accepts(self, message: &Message) -> bool {
        match self {
            Self::Primary(direction, wire) => {
                message.ppid == BINARY_PPID
                    && wire.parse(direction.opposite(), &message.payload).is_ok()
            }
            Self::Resource(wire) => {
                message.ppid == BINARY_PPID && wire.payload(&message.payload).is_some()
            }
        }
    }
}

struct Channel {
    lifetime: Generation,
    config: DataChannelConfig,
    state: DataChannelInstallationState,
    reserved_events: u8,
}

#[derive(Default)]
struct ResetState {
    incoming: bool,
    outgoing: bool,
    failed: bool,
    notification_reserved: bool,
}

impl Association {
    pub(crate) fn new(
        facts: SctpSessionFacts,
        limits: ConnectionLimits,
        accepted_at: Instant,
        context: [u8; 32],
    ) -> Result<Self, AcceptError> {
        let buffers = buffer_limits(limits).ok_or(AcceptError::InvalidConfiguration)?;
        let max_runtime_bytes = buffers
            .receive_reservation()
            .and_then(|bytes| limits.max_data_runtime_bytes.checked_sub(bytes))
            .ok_or(AcceptError::InvalidConfiguration)?;
        let peer_max_message_bytes = if facts.unlimited_message_size {
            usize::MAX
        } else {
            facts.max_message_size.unwrap_or(64 * 1024)
        };
        let max_outbound_message_bytes = peer_max_message_bytes.min(limits.max_buffered_data_bytes);
        // Native defaults announce the full wire stream count without fixed
        // per-stream storage. Local records still need actual storage credit.
        let options = Options {
            local_port: facts.port,
            remote_port: facts.port,
            mtu: SCTP_MTU,
            max_message_size: max_outbound_message_bytes,
            max_receiver_window_buffer_size: buffers.receive_window_bytes,
            max_send_buffer_size: buffers.send_buffer_bytes,
            per_stream_send_queue_limit: buffers.send_buffer_bytes,
            total_buffered_amount_low_threshold: 0,
            enable_partial_reliability: true,
            enable_message_interleaving: true,
            ..Options::default()
        };
        Ok(Self {
            context,
            socket: Socket::new("pulsebeam-datachannels", &options),
            origin: accepted_at,
            now: accepted_at,

            max_inbound_message_bytes: limits.max_inbound_data_message_bytes,
            peer_max_message_bytes,
            max_outbound_message_bytes,
            max_buffered_bytes: limits.max_buffered_data_bytes,
            max_runtime_bytes,
            max_packet_bytes: limits.max_transport_output_bytes,
            outgoing_packet_bytes: 0,
            future_events: 0,
            channels: BTreeMap::new(),
            pending_installations: BTreeMap::new(),
            installation_cursor: None,
            outgoing: VecDeque::new(),
            events: VecDeque::new(),
            lifecycles: BTreeMap::new(),
            next_lifecycle: 1,
            incomplete_messages: 0,
            unconfirmed_messages: 0,
            next_channel_lifetime: 1,
            resetting: BTreeMap::new(),
            ready_resets: BTreeSet::new(),
            reset_all_cursor: None,

            reset_runtime_bytes: 0,

            buffered_payload_bytes: 0,
            write_retry: WriteRetry::Idle,
            queued_inbound_payload_bytes: 0,
            shutdown_deadline: None,
            stopped: false,
            native_drain_exhausted: false,
        })
    }

    pub(crate) fn connect(&mut self, at: Instant) {
        if self.stopped || self.socket.state() != SocketState::Closed {
            return;
        }
        self.advance_time(at);
        self.socket.connect();
        self.drain_socket();
    }

    pub(crate) fn install(
        &mut self,
        at: Instant,
        config: DataChannelConfig,
    ) -> Result<DataChannelInstallation, (WriteError, DataChannelConfig)> {
        let admission = (|| {
            if self.stopped || self.shutdown_deadline.is_some() || self.reset_all_cursor.is_some() {
                return Err(WriteError::InvalidState);
            }
            let stream = StreamId(config.id.value());
            if !self.admits_stream(stream, StreamUse::Declare)
                || self.pending_installations.contains_key(&stream)
                || self
                    .resetting
                    .get(&stream)
                    .is_some_and(|reset| reset.failed)
                || (self.channels.contains_key(&stream) && !self.resetting.contains_key(&stream))
            {
                return Err(WriteError::InvalidState);
            }
            self.validate_channel_config(&config)?;
            let events = self
                .prepare_events(
                    CHANNEL_BYTES + RESET_BYTES,
                    usize::from(CHANNEL_NOTIFICATIONS),
                )
                .ok_or(WriteError::WouldBlock)?;
            let lifetime = self.allocate_channel_lifetime()?;
            Ok((stream, lifetime, events))
        })();
        let (stream, lifetime, events) = match admission {
            Ok(admission) => admission,
            Err(reason) => return Err((reason, config)),
        };
        self.advance_time(at);
        self.reset_runtime_bytes += RESET_BYTES;
        events.commit(&mut self.events);
        self.future_events += usize::from(CHANNEL_NOTIFICATIONS);
        self.pending_installations.insert(
            stream,
            Channel {
                lifetime,
                config,
                state: DataChannelInstallationState::Pending,
                reserved_events: CHANNEL_NOTIFICATIONS,
            },
        );
        if self.socket.state() != SocketState::Connected {
            self.installation_cursor = Some(
                self.installation_cursor
                    .map_or(stream, |cursor| cursor.min(stream)),
            );
        }
        self.activate_installation(stream);
        Ok(DataChannelInstallation {
            context: self.context,
            channel: config.id,
            lifetime,
        })
    }

    pub(crate) fn installation_state(
        &self,
        installation: DataChannelInstallation,
    ) -> Option<DataChannelInstallationState> {
        if self.stopped
            || self.shutdown_deadline.is_some()
            || self.reset_all_cursor.is_some()
            || self.context != installation.context
        {
            return None;
        }
        let stream = StreamId(installation.channel.value());
        self.pending_installations
            .get(&stream)
            .filter(|channel| channel.lifetime == installation.lifetime)
            .or_else(|| {
                self.channels
                    .get(&stream)
                    .filter(|channel| channel.lifetime == installation.lifetime)
            })
            .map(|channel| channel.state)
    }

    pub(crate) fn cancel_installation(
        &mut self,
        at: Instant,
        installation: DataChannelInstallation,
    ) -> Result<(), WriteError> {
        if self.context != installation.context {
            return Ok(());
        }
        let stream = StreamId(installation.channel.value());
        if self
            .pending_installations
            .get(&stream)
            .is_some_and(|channel| channel.lifetime == installation.lifetime)
        {
            self.discard_installation(stream, false);
            return Ok(());
        }
        if self
            .channels
            .get(&stream)
            .is_some_and(|channel| channel.lifetime == installation.lifetime)
        {
            self.advance_time(at);
            let result = self.begin_reset(stream);
            self.drain_socket();
            return result;
        }
        Ok(())
    }

    fn activate_installation(&mut self, stream: StreamId) {
        if self.stopped
            || self.shutdown_deadline.is_some()
            || self.reset_all_cursor.is_some()
            || self.socket.state() != SocketState::Connected
            || self.resetting.contains_key(&stream)
        {
            return;
        }
        if !self.admits_stream(stream, StreamUse::ActivateDeclaration) {
            self.discard_installation(stream, true);
            return;
        }
        let Some(mut channel) = self.pending_installations.remove(&stream) else {
            return;
        };
        self.socket.set_stream_priority(
            stream,
            match channel.config.framing {
                DataChannelFraming::Resource(_) => 256,
                DataChannelFraming::Primary(..) => 512,
            },
        );
        channel.state = DataChannelInstallationState::Open { at: self.now };
        let config = channel.config;
        let installation = DataChannelInstallation {
            context: self.context,
            channel: config.id,
            lifetime: channel.lifetime,
        };
        self.channels.insert(stream, channel);
        if self.pending_installations.is_empty() {
            self.installation_cursor = None;
        }
        self.push_event(
            DataChannelEvent::Opened {
                installation,
                config,
            },
            0,
        );
    }

    fn visit_installation(&mut self) {
        let Some(cursor) = self.installation_cursor else {
            return;
        };
        if self.socket.state() != SocketState::Connected && self.shutdown_deadline.is_none() {
            return;
        }
        let Some(stream) = self
            .pending_installations
            .range(cursor..)
            .next()
            .map(|(&stream, _)| stream)
        else {
            self.installation_cursor = None;
            return;
        };
        self.installation_cursor = stream.0.checked_add(1).map(StreamId);
        if self.shutdown_deadline.is_some() {
            self.discard_installation(stream, true);
        } else {
            self.activate_installation(stream);
        }
    }

    fn discard_installation(&mut self, stream: StreamId, notify: bool) {
        let Some(channel) = self.pending_installations.remove(&stream) else {
            return;
        };
        self.future_events -= usize::from(channel.reserved_events);
        self.reset_runtime_bytes -= RESET_BYTES;
        if self.pending_installations.is_empty() {
            self.installation_cursor = None;
        }
        if notify {
            // The queued installation prepaid its terminal notification, even if
            // an older physical lifetime on this SID is still resetting.
            self.events.push_back(QueuedEvent {
                event: DataChannelEvent::InstallationFailed {
                    installation: DataChannelInstallation {
                        context: self.context,
                        channel: channel.config.id,
                        lifetime: channel.lifetime,
                    },
                },
                retained_payload_bytes: 0,
            });
        }
        self.release_idle_events();
    }

    fn validate_channel_config(&self, config: &DataChannelConfig) -> Result<(), WriteError> {
        let sid = config.id.value();
        let valid = match config.framing {
            DataChannelFraming::Resource(_) => {
                sid == pulsebeam_core::rtp_wire::resource::SCTP_RESOURCE_CHANNEL
            }
            DataChannelFraming::Primary(..) => (2..u16::MAX).contains(&sid),
        };
        if !valid || config.framing.packet_bytes() > self.message_limit() {
            return Err(WriteError::InvalidState);
        }
        Ok(())
    }

    pub(crate) fn message_limit(&self) -> usize {
        self.max_inbound_message_bytes
            .min(self.max_outbound_message_bytes)
    }

    pub(crate) fn primary(
        &self,
        installation: DataChannelInstallation,
    ) -> Option<(crate::RtpDirection, crate::ChannelWire)> {
        let DataChannelInstallationState::Open { .. } = self.installation_state(installation)?
        else {
            return None;
        };
        match self
            .channel(StreamId(installation.channel().value()))?
            .config
            .framing
        {
            DataChannelFraming::Primary(direction, wire) => Some((direction, wire)),
            _ => None,
        }
    }

    // The caller holds exclusive association access through submission. Include
    // the last lifecycle ID, not the cursor after it: u64::MAX is usable once.
    pub(crate) fn can_buffer(&self, count: usize, bytes: usize) -> bool {
        self.next_lifecycle != 0
            && count
                .checked_sub(1)
                .and_then(|last| u64::try_from(last).ok())
                .and_then(|last| self.next_lifecycle.checked_add(last))
                .is_some()
            && self
                .buffered_payload_bytes
                .checked_add(bytes)
                .is_some_and(|total| total <= self.max_buffered_bytes)
            && count
                .checked_mul(LIFECYCLE_BYTES)
                .is_some_and(|extra| self.runtime_fits(extra))
    }

    pub(crate) fn await_capacity(&mut self) {
        if matches!(self.write_retry, WriteRetry::Idle) {
            self.write_retry = WriteRetry::Blocked;
        }
    }

    pub(crate) fn take_write_retry(&mut self) -> bool {
        if matches!(self.write_retry, WriteRetry::Ready) {
            self.write_retry = WriteRetry::Idle;
            return true;
        }
        false
    }

    pub(crate) fn send_installed(
        &mut self,
        at: Instant,
        installation: DataChannelInstallation,
        message: Bytes,
    ) -> Result<(), (WriteError, Bytes)> {
        if !matches!(
            self.installation_state(installation),
            Some(DataChannelInstallationState::Open { .. })
        ) {
            return Err((WriteError::InvalidState, message));
        }
        let stream = StreamId(installation.channel().value());
        let admission = (|| {
            let Some(entry) = self.channel(stream) else {
                return Err(WriteError::InvalidState);
            };
            let payload_bytes = message.len();
            if !ownership::fits_outbound(
                payload_bytes,
                self.peer_max_message_bytes,
                self.max_buffered_bytes,
            ) || payload_bytes > entry.config.framing.packet_bytes()
            {
                return Err(WriteError::MessageTooLarge);
            }
            let valid = match entry.config.framing {
                DataChannelFraming::Primary(direction, wire) => {
                    wire.parse(direction, &message).is_ok()
                }
                DataChannelFraming::Resource(wire) => wire.opposite().payload(&message).is_some(),
            };
            if !valid {
                return Err(WriteError::InvalidRtp);
            }
            if !self.can_buffer(1, payload_bytes) {
                return Err(WriteError::WouldBlock);
            }
            let lifecycle = self.next_lifecycle;
            let options = SendOptions {
                unordered: true,
                max_retransmissions: Some(0),
                lifecycle_id: Some(LifecycleId::new(lifecycle).ok_or(WriteError::WouldBlock)?),
                ..Default::default()
            };
            self.advance_time(at);
            self.socket
                .send(
                    Message::new(stream, BINARY_PPID, message.to_vec()),
                    &options,
                )
                .map_err(map_send_error)?;
            Ok((lifecycle, payload_bytes))
        })();
        let (lifecycle, payload_bytes) = match admission {
            Ok(admission) => admission,
            Err(reason) => {
                if reason == WriteError::WouldBlock {
                    self.await_capacity();
                }
                return Err((reason, message));
            }
        };
        self.next_lifecycle = self.next_lifecycle.checked_add(1).unwrap_or(0);
        self.buffered_payload_bytes += payload_bytes;
        self.lifecycles.insert(lifecycle, payload_bytes);
        self.drain_socket();
        Ok(())
    }

    pub(crate) fn handle_input(&mut self, at: Instant, packet: &[u8]) {
        if self.stopped || packet.len() > MAX_INBOUND_PACKET {
            return;
        }
        self.advance_time(at);
        self.socket.handle_input(packet);
        self.drain_socket();
    }

    pub(crate) fn poll_event(&mut self, at: Instant) -> Option<Event> {
        if !self.stopped {
            self.advance_time(at);
            self.drain_socket();
            self.enforce_shutdown_deadline(at);
        }
        if self.stopped {
            self.close_all_channels();
        }
        for _ in 0..MAX_WORK_PER_CALL {
            let queued = self.events.pop_front()?;
            self.release_idle_events();

            self.queued_inbound_payload_bytes = self
                .queued_inbound_payload_bytes
                .saturating_sub(queued.retained_payload_bytes);
            let (id, lifetime, delivery) = match &queued.event {
                DataChannelEvent::Opened { installation, .. }
                | DataChannelEvent::Message { installation, .. } => (
                    installation.channel(),
                    Some(installation.lifetime),
                    Delivery::OpenChannel,
                ),
                DataChannelEvent::ResetComplete {
                    installation: Some(_),
                    ..
                }
                | DataChannelEvent::ResetFailed {
                    installation: Some(_),
                    ..
                } => return Some(Event::DataChannel(queued.event)),
                DataChannelEvent::Closed { installation } => (
                    installation.channel(),
                    Some(installation.lifetime),
                    Delivery::Terminal,
                ),
                DataChannelEvent::ResetComplete { channel, .. }
                | DataChannelEvent::ResetFailed { channel, .. } => {
                    (*channel, None, Delivery::Terminal)
                }
                DataChannelEvent::InstallationFailed { .. } => {
                    return Some(Event::DataChannel(queued.event));
                }
            };
            let channel = self.channel(StreamId(id.value()));
            let open = !self.stopped
                && self.reset_all_cursor.is_none()
                && channel
                    .is_some_and(|c| matches!(c.state, DataChannelInstallationState::Open { .. }));
            if delivery.allows(lifetime, channel.map(|c| c.lifetime), open) {
                return Some(Event::DataChannel(queued.event));
            }
        }
        None
    }

    pub(crate) fn has_pending_events(&self) -> bool {
        !self.events.is_empty()
            || (self.stopped
                && (!self.pending_installations.is_empty() || !self.channels.is_empty()))
            || (!self.stopped
                && (self.native_drain_exhausted
                    || (self.installation_cursor.is_some()
                        && (self.socket.state() == SocketState::Connected
                            || self.shutdown_deadline.is_some()))))
    }

    pub(crate) fn has_packet(&self) -> bool {
        !self.stopped && !self.outgoing.is_empty()
    }

    pub(crate) fn poll_packet(&mut self) -> Option<Vec<u8>> {
        let packet = self.outgoing.pop_front()?;
        self.outgoing_packet_bytes -= packet.capacity();
        self.release_idle_packets();
        Some(packet)
    }

    fn queue_packet(&mut self, packet: Vec<u8>) -> Result<(), Vec<u8>> {
        let admission = (|| {
            if self.stopped {
                return None;
            }
            let bytes = self.outgoing_packet_bytes.checked_add(packet.capacity())?;
            let backing = crate::event_buffer::Reservation::prepare(
                &self.outgoing,
                self.outgoing.len().checked_add(1)?,
                self.max_packet_bytes.checked_sub(bytes)?,
            )?;
            Some((bytes, backing))
        })();
        let Some((bytes, backing)) = admission else {
            return Err(packet);
        };
        backing.commit(&mut self.outgoing);
        self.outgoing_packet_bytes = bytes;
        self.outgoing.push_back(packet);
        Ok(())
    }

    fn clear_packets(&mut self) {
        self.outgoing = VecDeque::new();
        self.outgoing_packet_bytes = 0;
    }

    fn release_idle_packets(&mut self) {
        if self.outgoing.is_empty() && self.channels.is_empty() {
            self.outgoing = VecDeque::new();
        }
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        if self.stopped {
            return None;
        }
        let socket_deadline = self.socket.poll_timeout();
        let socket_deadline = (socket_deadline != SocketTime::infinite_future())
            .then(|| {
                self.origin
                    .checked_add(socket_deadline - SocketTime::zero())
            })
            .flatten();
        match (socket_deadline, self.shutdown_deadline) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (left, None) | (None, left) => left,
        }
    }

    pub(crate) fn begin_shutdown(&mut self, at: Instant, deadline: Instant) {
        if self.stopped {
            return;
        }
        self.advance_time(at);
        self.installation_cursor = self
            .pending_installations
            .first_key_value()
            .map(|(&stream, _)| stream);
        self.shutdown_deadline = Some(deadline);
        self.socket.shutdown();
        self.drain_socket();
        self.enforce_shutdown_deadline(at);
    }

    pub(crate) fn abort(&mut self) {
        if !self.stopped {
            self.socket.close();
        }
        self.clear_packets();
        self.events.clear();
        self.clear_channels();
        self.lifecycles.clear();
        self.future_events -= self
            .resetting
            .values()
            .filter(|reset| reset.notification_reserved)
            .count();
        self.resetting.clear();
        self.release_idle_events();
        self.ready_resets.clear();
        self.reset_all_cursor = None;
        self.reset_runtime_bytes = 0;
        self.buffered_payload_bytes = 0;
        self.queued_inbound_payload_bytes = 0;
        self.stopped = true;
    }

    pub(crate) const fn is_stopped(&self) -> bool {
        self.stopped
    }

    pub(crate) const fn buffered_payload_bytes(&self) -> usize {
        self.buffered_payload_bytes
    }

    pub(crate) fn channel_queued_payload_bytes(
        &self,
        installation: DataChannelInstallation,
    ) -> Option<usize> {
        matches!(
            self.installation_state(installation)?,
            DataChannelInstallationState::Open { .. }
        )
        .then(|| {
            self.socket
                .buffered_amount(StreamId(installation.channel.value()))
        })
    }

    pub(crate) fn stream_capacity(&self) -> Option<u16> {
        if self.stopped || self.socket.state() != SocketState::Connected {
            return None;
        }
        self.socket.get_metrics().map(|metrics| {
            metrics
                .negotiated_maximum_incoming_streams
                .min(metrics.negotiated_maximum_outgoing_streams)
        })
    }

    fn admits_stream(&self, stream: StreamId, kind: StreamUse) -> bool {
        ownership::admits_stream(stream.0, self.stream_capacity(), kind)
    }

    fn advance_time(&mut self, now: Instant) {
        self.now = self.now.max(now);
        self.socket
            .advance_time(SocketTime::zero() + now.saturating_duration_since(self.origin));
    }

    fn drain_socket(&mut self) {
        self.native_drain_exhausted = false;
        for _ in 0..MAX_WORK_PER_CALL {
            self.visit_reset_all();
            self.visit_installation();

            let event = self.socket.poll_event();
            let progressed = event.is_some();
            if let Some(event) = event {
                match event {
                    SocketEvent::SendPacket(packet) => {
                        if self.queue_packet(packet).is_err() {
                            self.abort_association();
                            break;
                        }
                    }
                    SocketEvent::OnClosed() | SocketEvent::OnAborted(_, _) => {
                        self.close_all_channels();
                        self.stopped = true;
                        break;
                    }
                    SocketEvent::OnConnected()
                    | SocketEvent::OnConnectionRestarted()
                    | SocketEvent::OnError(_, _)
                    | SocketEvent::OnBufferedAmountLow(_)
                    | SocketEvent::OnTotalBufferedAmountLow()
                    | SocketEvent::OnLifecycleMessageFullySent(_)
                    | SocketEvent::OnLifecycleMessageDelivered(_) => {}
                    // Only OnLifecycleEnd returns credit. A late SACK can
                    // leave delivery uncertain even when all chunks arrived.
                    SocketEvent::OnLifecycleMessageMaybeExpired(_) => {
                        self.unconfirmed_messages = self.unconfirmed_messages.saturating_add(1);
                    }
                    SocketEvent::OnLifecycleMessageExpired(_) => {
                        self.incomplete_messages = self.incomplete_messages.saturating_add(1);
                    }
                    SocketEvent::OnStreamsResetFailed(streams) => {
                        for stream in streams {
                            self.fail_reset(stream);
                        }
                    }
                    SocketEvent::OnStreamsResetPerformed(streams) => {
                        for stream in streams {
                            if let Some(reset) = self.resetting.get_mut(&stream) {
                                reset.outgoing = true;
                                self.queue_reset_completion(stream);
                            }
                        }
                    }
                    SocketEvent::OnIncomingStreamReset(streams) => {
                        if streams.is_empty() {
                            self.reset_all_cursor = Some(StreamId(0));
                        } else {
                            for stream in streams {
                                self.incoming_reset(stream);
                            }
                        }
                    }
                    SocketEvent::OnLifecycleEnd(id) => {
                        if let Some(message) = self.lifecycles.remove(&id.value()) {
                            if matches!(self.write_retry, WriteRetry::Blocked) {
                                self.write_retry = WriteRetry::Ready;
                            }
                            self.buffered_payload_bytes =
                                self.buffered_payload_bytes.saturating_sub(message);
                        }
                    }
                }
            }
            // CookieEchoed can reassemble DATA before COOKIE ACK supplies stream facts.
            // Keep that DATA in the native receive FIFO until declarations can activate.
            let connecting = self.socket.state() == SocketState::Connecting;
            let message = if connecting {
                None
            } else {
                self.socket.get_next_message()
            };
            let drained = ownership::native_drained(connecting, progressed, message.is_some());
            if let Some(message) = message {
                self.handle_message(message);
            } else if !progressed {
                if self.reset_all_cursor.is_some()
                    || (self.installation_cursor.is_some()
                        && (self.socket.state() == SocketState::Connected
                            || self.shutdown_deadline.is_some()))
                {
                    continue;
                }
                if drained {
                    self.complete_resets();
                }
                return;
            }
        }
        self.native_drain_exhausted = !self.stopped;
    }

    fn handle_message(&mut self, message: Message) {
        if self.stopped {
            return;
        }
        let stream = message.stream_id;
        self.activate_installation(stream);
        let Some(channel) = self.channel(stream) else {
            self.close_stream(stream);
            return;
        };
        if self.reset_all_cursor.is_some()
            || !matches!(channel.state, DataChannelInstallationState::Open { .. })
        {
            return;
        }
        if !ownership::fits_inbound(message.payload.len(), self.max_inbound_message_bytes)
            || !channel.config.framing.accepts(&message)
        {
            self.close_stream(stream);
            return;
        }
        let retained = message.payload.capacity();
        self.push_event(
            DataChannelEvent::Message {
                installation: DataChannelInstallation {
                    context: self.context,
                    channel: channel.config.id,
                    lifetime: channel.lifetime,
                },
                message: Bytes::from(message.payload),
            },
            retained,
        );
    }

    fn close_stream(&mut self, stream: StreamId) {
        let _ = self.begin_reset(stream);
    }

    fn begin_reset(&mut self, stream: StreamId) -> Result<(), WriteError> {
        if self.stopped {
            return Err(WriteError::InvalidState);
        }
        if let Some(reset) = self.resetting.get(&stream) {
            return if reset.failed {
                Err(WriteError::InvalidState)
            } else {
                Ok(())
            };
        }

        let notification_reserved = if self.channels.contains_key(&stream) {
            false
        } else {
            let Some(events) = self.prepare_events(RESET_BYTES, 1) else {
                self.abort_association();
                return Err(WriteError::WouldBlock);
            };
            events.commit(&mut self.events);
            self.future_events += 1;
            self.reset_runtime_bytes += RESET_BYTES;
            true
        };
        self.emit_closed(stream);
        if self.stopped {
            return Err(WriteError::InvalidState);
        }
        self.resetting.insert(
            stream,
            ResetState {
                incoming: self.reset_all_cursor.is_some(),
                notification_reserved,
                ..ResetState::default()
            },
        );
        match self.socket.reset_streams(&[stream]) {
            Ok(()) => Ok(()),
            Err(ResetStreamsError::NotConnected | ResetStreamsError::NotSupported) => {
                self.fail_reset(stream);
                Err(WriteError::InvalidState)
            }
        }
    }

    fn incoming_reset(&mut self, stream: StreamId) {
        let _ = self.begin_reset(stream);
        if let Some(reset) = self.resetting.get_mut(&stream) {
            reset.incoming = true;
            self.queue_reset_completion(stream);
        }
    }

    fn visit_reset_all(&mut self) {
        let Some(cursor) = self.reset_all_cursor else {
            return;
        };
        let next = self
            .channels
            .range(cursor..)
            .next()
            .map(|(&stream, _)| stream)
            .into_iter()
            .chain(
                self.resetting
                    .range(cursor..)
                    .next()
                    .map(|(&stream, _)| stream),
            )
            .chain(
                self.pending_installations
                    .range(cursor..)
                    .next()
                    .map(|(&stream, _)| stream),
            )
            .min();
        if let Some(stream) = next {
            self.discard_installation(stream, true);
            if self.channels.contains_key(&stream) || self.resetting.contains_key(&stream) {
                self.incoming_reset(stream);
            }
            self.reset_all_cursor = stream.0.checked_add(1).map(StreamId);
        } else {
            self.reset_all_cursor = None;
        }
    }

    fn fail_reset(&mut self, stream: StreamId) {
        if let Some(reset) = self.resetting.get_mut(&stream) {
            if reset.failed {
                return;
            }
            reset.failed = true;
            self.ready_resets.remove(&stream);
            self.push_reset_outcome(stream, false);
            self.discard_installation(stream, true);
        }
    }

    fn push_reset_outcome(&mut self, stream: StreamId, success: bool) {
        let channel = DataChannelId::from_value(stream.0);
        let installation = self.channel(stream).map(|active| DataChannelInstallation {
            context: self.context,
            channel,
            lifetime: active.lifetime,
        });
        let event = if success {
            DataChannelEvent::ResetComplete {
                channel,
                installation,
            }
        } else {
            DataChannelEvent::ResetFailed {
                channel,
                installation,
            }
        };
        if installation.is_some() {
            self.push_event(event, 0);
        } else if let Some(reset) = self.resetting.get_mut(&stream)
            && reset.notification_reserved
        {
            reset.notification_reserved = false;
            self.future_events -= 1;
            // A later channel suppresses this unknown-stream notice; otherwise it
            // wakes a reset-blocked opener.
            self.events.push_back(QueuedEvent {
                event,
                retained_payload_bytes: 0,
            });
        }
    }

    fn queue_reset_completion(&mut self, stream: StreamId) {
        if self.resetting.get(&stream).is_some_and(|reset| {
            ownership::reset_confirmed(reset.incoming, reset.outgoing, reset.failed)
        }) {
            self.ready_resets.insert(stream);
        }
    }

    fn complete_resets(&mut self) {
        // dcSCTP reset callbacks do not purge its separate reassembled-message
        // FIFO. Keep the old lifetime closed until that FIFO has been drained.
        for _ in 0..MAX_WORK_PER_CALL {
            let Some(stream) = self.ready_resets.pop_first() else {
                return;
            };
            self.push_reset_outcome(stream, true);
            if let Some(channel) = self.channels.remove(&stream) {
                self.future_events -= usize::from(channel.reserved_events);
            }
            self.resetting.remove(&stream);
            self.reset_runtime_bytes -= RESET_BYTES;
            self.activate_installation(stream);
            self.release_idle_events();
            self.release_idle_packets();
        }
        self.native_drain_exhausted = !self.ready_resets.is_empty();
    }

    fn emit_closed(&mut self, stream: StreamId) {
        let context = self.context;
        let Some(channel) = self.channel_mut(stream) else {
            return;
        };
        if channel.state == DataChannelInstallationState::Closed {
            return;
        }
        channel.state = DataChannelInstallationState::Closed;

        let installation = DataChannelInstallation {
            context,
            channel: channel.config.id,
            lifetime: channel.lifetime,
        };

        self.push_event(DataChannelEvent::Closed { installation }, 0);
    }

    fn close_all_channels(&mut self) {
        for _ in 0..MAX_WORK_PER_CALL {
            if let Some((&stream, _)) = self.pending_installations.first_key_value() {
                self.discard_installation(stream, true);
            } else if let Some((stream, channel)) = self.channels.pop_first() {
                self.future_events -= usize::from(channel.reserved_events);
                if !self.resetting.contains_key(&stream) {
                    self.reset_runtime_bytes -= RESET_BYTES;
                }
                if channel.state != DataChannelInstallationState::Closed {
                    // The installed channel prepaid this final event.
                    let installation = DataChannelInstallation {
                        context: self.context,
                        channel: channel.config.id,
                        lifetime: channel.lifetime,
                    };
                    self.events.push_back(QueuedEvent {
                        event: DataChannelEvent::Closed { installation },
                        retained_payload_bytes: 0,
                    });
                }
            } else {
                self.release_idle_packets();
                self.release_idle_events();
                break;
            }
        }
    }

    fn abort_association(&mut self) {
        self.socket.close();
        self.clear_packets();
        self.close_all_channels();
        self.stopped = true;
    }

    fn enforce_shutdown_deadline(&mut self, now: Instant) {
        if self
            .shutdown_deadline
            .is_some_and(|deadline| now >= deadline)
            && !self.stopped
        {
            self.abort_association();
        }
    }

    fn channel(&self, stream: StreamId) -> Option<&Channel> {
        self.channels.get(&stream)
    }

    fn channel_mut(&mut self, stream: StreamId) -> Option<&mut Channel> {
        self.channels.get_mut(&stream)
    }

    fn clear_channels(&mut self) {
        self.installation_cursor = None;
        let pending = std::mem::take(&mut self.pending_installations);
        self.reset_runtime_bytes -= pending.len() * RESET_BYTES;
        for (_, channel) in pending
            .into_iter()
            .chain(std::mem::take(&mut self.channels))
        {
            self.future_events -= usize::from(channel.reserved_events);
        }
        self.release_idle_events();
        self.release_idle_packets();
    }

    fn release_idle_events(&mut self) {
        if self.events.is_empty() && self.future_events == 0 {
            self.events = VecDeque::new();
        }
    }

    fn prepare_events(
        &self,
        additional_bytes: usize,
        additional_slots: usize,
    ) -> Option<crate::event_buffer::Reservation<QueuedEvent>> {
        let base = self
            .runtime_bytes()?
            .checked_sub(self.events.capacity().checked_mul(EVENT_BYTES)?)?
            .checked_add(additional_bytes)?;
        let required = ownership::required_event_slots(
            self.events.len(),
            self.future_events,
            additional_slots,
        )?;
        crate::event_buffer::Reservation::prepare(
            &self.events,
            required,
            self.max_runtime_bytes.checked_sub(base)?,
        )
    }

    fn runtime_bytes(&self) -> Option<usize> {
        self.lifecycles
            .len()
            .checked_mul(LIFECYCLE_BYTES)?
            .checked_add(
                self.channels
                    .len()
                    .checked_add(self.pending_installations.len())?
                    .checked_mul(CHANNEL_BYTES)?,
            )?
            .checked_add(self.reset_runtime_bytes)?
            .checked_add(self.events.capacity().checked_mul(EVENT_BYTES)?)
    }

    fn runtime_fits(&self, additional: usize) -> bool {
        self.runtime_bytes()
            .and_then(|bytes| bytes.checked_add(additional))
            .is_some_and(|bytes| bytes <= self.max_runtime_bytes)
    }

    #[cfg(test)]
    fn test_packet_bytes(&self) -> usize {
        let packets = self.outgoing.iter().map(Vec::capacity).sum::<usize>();
        assert_eq!(packets, self.outgoing_packet_bytes);
        let bytes = packets + self.outgoing.capacity() * PACKET_BYTES;
        assert!(bytes <= self.max_packet_bytes);
        bytes
    }

    #[cfg(test)]
    fn test_runtime_bytes(&self) -> usize {
        self.test_packet_bytes();

        assert_eq!(
            self.buffered_payload_bytes,
            self.lifecycles.values().copied().sum::<usize>()
        );
        assert_eq!(
            self.queued_inbound_payload_bytes,
            self.events
                .iter()
                .map(|event| event.retained_payload_bytes)
                .sum::<usize>()
        );
        assert!(self.buffered_payload_bytes <= self.max_buffered_bytes);
        assert!(self.queued_inbound_payload_bytes <= self.max_buffered_bytes);
        let bytes = self.lifecycles.len() * LIFECYCLE_BYTES
            + (self.channels.len() + self.pending_installations.len()) * CHANNEL_BYTES
            + self.reset_runtime_bytes
            + self.events.capacity() * EVENT_BYTES;
        assert_eq!(
            self.future_events,
            self.channels
                .values()
                .chain(self.pending_installations.values())
                .map(|channel| usize::from(channel.reserved_events))
                .sum::<usize>()
                + self
                    .resetting
                    .values()
                    .filter(|reset| reset.notification_reserved)
                    .count()
        );
        assert!(self.events.capacity() >= self.events.len() + self.future_events);
        assert_eq!(self.runtime_bytes(), Some(bytes));
        assert!(self.runtime_fits(0));
        bytes
    }

    #[cfg(test)]
    fn test_reset_runtime_bytes(&self) -> usize {
        let identities: BTreeSet<_> = self.channels.keys().chain(self.resetting.keys()).collect();
        assert_eq!(
            self.reset_runtime_bytes,
            (identities.len() + self.pending_installations.len()) * RESET_BYTES
        );
        assert!(
            self.ready_resets
                .iter()
                .all(|stream| self.resetting.contains_key(stream))
        );
        self.test_runtime_bytes();
        self.reset_runtime_bytes
    }

    fn allocate_channel_lifetime(&mut self) -> Result<Generation, WriteError> {
        let lifetime = Generation::new(self.next_channel_lifetime).ok_or(WriteError::WouldBlock)?;
        self.next_channel_lifetime = lifetime.get().checked_add(1).unwrap_or(0);
        Ok(lifetime)
    }

    fn push_event(&mut self, event: DataChannelEvent, retained_payload_bytes: usize) -> bool {
        let channel = match &event {
            DataChannelEvent::Opened { installation, .. }
            | DataChannelEvent::Message { installation, .. }
            | DataChannelEvent::Closed { installation } => installation.channel(),
            DataChannelEvent::ResetComplete { channel, .. }
            | DataChannelEvent::ResetFailed { channel, .. } => *channel,
            DataChannelEvent::InstallationFailed { .. } => return false,
        };
        let Some(entry) = self.channel(StreamId(channel.value())) else {
            return false;
        };
        let Some(payload_bytes) = self
            .queued_inbound_payload_bytes
            .checked_add(retained_payload_bytes)
            .filter(|bytes| *bytes <= self.max_buffered_bytes)
        else {
            self.close_stream(StreamId(channel.value()));
            return false;
        };
        let notification = !matches!(event, DataChannelEvent::Message { .. });
        let backing = if notification && entry.reserved_events == 0 {
            None
        } else {
            self.prepare_events(0, usize::from(!notification))
        };
        let Some(backing) = backing else {
            if notification {
                self.socket.close();
                self.clear_packets();
                self.clear_channels();
                self.lifecycles.clear();
                self.reset_runtime_bytes = self.resetting.len() * RESET_BYTES;
                self.buffered_payload_bytes = 0;
                self.stopped = true;
            } else {
                self.close_stream(StreamId(channel.value()));
            }
            return false;
        };
        backing.commit(&mut self.events);
        let Some(entry) = self.channels.get_mut(&StreamId(channel.value())) else {
            return false;
        };
        if notification {
            entry.reserved_events -= 1;
            self.future_events -= 1;
        }

        self.queued_inbound_payload_bytes = payload_bytes;
        self.events.push_back(QueuedEvent {
            event,
            retained_payload_bytes,
        });
        true
    }
}

fn map_send_error(error: SendError) -> WriteError {
    match error {
        SendError::MessageTooLarge { .. } => WriteError::MessageTooLarge,
        SendError::ResourceExhaustion => WriteError::WouldBlock,
        SendError::EmptyPayload | SendError::ShuttingDown => WriteError::InvalidState,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::RtpDirection::{Receive, Send};

    fn primary(sid: u16, direction: crate::RtpDirection) -> DataChannelConfig {
        let primary = crate::PrimaryRtp::new(7, 102, 1058).unwrap();
        DataChannelConfig {
            id: DataChannelId::from_value(sid),
            framing: DataChannelFraming::Primary(
                direction,
                crate::ChannelWire::new(primary, 9, true).unwrap(),
            ),
        }
    }

    fn primary_packet(payload: &[u8]) -> Bytes {
        let mut bytes = vec![0x80, 102, 0, 1, 0, 0, 0, 0, 0, 0, 0, 7];
        bytes.extend_from_slice(payload);
        Bytes::from(bytes)
    }

    fn facts() -> SctpSessionFacts {
        SctpSessionFacts {
            port: 5000,
            max_message_size: None,
            unlimited_message_size: false,
        }
    }

    fn drive(
        left: &mut Association,
        right: &mut Association,
        now: &mut Instant,
        left_events: &mut Vec<Event>,
        right_events: &mut Vec<Event>,
    ) {
        for _ in 0..500 {
            let mut progress = false;
            while let Some(packet) = left.poll_packet() {
                right.handle_input(*now, &packet);
                progress = true;
            }
            while let Some(packet) = right.poll_packet() {
                left.handle_input(*now, &packet);
                progress = true;
            }
            while let Some(event) = left.poll_event(*now) {
                left_events.push(event);
                progress = true;
            }
            while let Some(event) = right.poll_event(*now) {
                right_events.push(event);
                progress = true;
            }
            *now = now
                .checked_add(Duration::from_millis(10))
                .expect("test time");
            progress |= left.has_pending_events() || right.has_pending_events();
            if !progress
                && left.socket.state() == SocketState::Connected
                && right.socket.state() == SocketState::Connected
            {
                break;
            }
        }
    }

    fn connected_pair(
        left_limits: ConnectionLimits,
        right_limits: ConnectionLimits,
    ) -> (Association, Association, Instant) {
        let start = Instant::now();
        let mut now = start;
        let mut left = Association::new(facts(), left_limits, start, [1; 32]).unwrap();
        let mut right = Association::new(facts(), right_limits, start, [2; 32]).unwrap();
        left.connect(now);
        right.connect(now);
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        assert_eq!(left.socket.state(), SocketState::Connected);
        assert_eq!(right.socket.state(), SocketState::Connected);
        (left, right, now)
    }

    fn opened_channel(events: &[Event]) -> Option<DataChannelId> {
        events.iter().find_map(|event| match event {
            Event::DataChannel(DataChannelEvent::Opened { installation, .. }) => {
                Some(installation.channel())
            }
            _ => None,
        })
    }

    #[test]
    fn data_channel_admission_uses_actual_association_stream_capacity() {
        let wire = u32::MAX as usize;
        let left_limits = ConnectionLimits {
            max_inbound_data_message_bytes: wire - wire.div_ceil(9),
            max_data_runtime_bytes: usize::MAX,
            max_buffered_data_bytes: wire,
            ..ConnectionLimits::default()
        };
        let right_limits = ConnectionLimits::default();
        let start = Instant::now();
        let buffers = buffer_limits(left_limits).unwrap();
        assert_eq!(buffers.receive_window_bytes, wire);
        assert_eq!(buffers.send_buffer_bytes, wire);
        for invalid in [
            ConnectionLimits {
                max_inbound_data_message_bytes: left_limits.max_inbound_data_message_bytes + 1,
                ..left_limits
            },
            ConnectionLimits {
                max_buffered_data_bytes: left_limits.max_buffered_data_bytes + 1,
                ..left_limits
            },
            ConnectionLimits {
                max_inbound_data_message_bytes: usize::MAX,
                ..left_limits
            },
            ConnectionLimits {
                max_buffered_data_bytes: usize::MAX,
                ..left_limits
            },
        ] {
            assert_eq!(
                Association::new(facts(), invalid, start, [1; 32]).err(),
                Some(AcceptError::InvalidConfiguration)
            );
        }
        let mut now = start;
        let mut left = Association::new(facts(), left_limits, start, [1; 32]).unwrap();
        let mut right = Association::new(facts(), right_limits, start, [2; 32]).unwrap();
        right.socket = Socket::new(
            "bounded-peer",
            &Options {
                announced_maximum_incoming_streams: 16,
                announced_maximum_outgoing_streams: 8,
                ..Options::default()
            },
        );
        let sid = DataChannelId::from_value(1);
        let client = crate::SctpResourceRtp::new(crate::ResourceSender::Client, 1024).unwrap();
        let mut declared = DataChannelConfig {
            id: DataChannelId::from_value(2),
            framing: DataChannelFraming::Resource(client),
        };
        assert!(left.install(now, declared).is_err());
        declared.id = sid;
        let lifetime = left.next_channel_lifetime;
        left.max_runtime_bytes = 0;
        assert_eq!(
            left.install(now, declared),
            Err((WriteError::WouldBlock, declared))
        );
        assert_eq!(left.next_channel_lifetime, lifetime);
        assert_eq!(left.test_runtime_bytes(), 0);
        left.max_runtime_bytes = left_limits.max_data_runtime_bytes;
        let local = left.install(now, declared).unwrap();
        declared.framing = DataChannelFraming::Resource(client.opposite());
        let peer = right.install(now, declared).unwrap();
        assert_eq!(left.stream_capacity(), None);
        assert!(left.poll_event(now).is_none());
        assert_eq!(
            left.installation_state(local),
            Some(DataChannelInstallationState::Pending)
        );
        assert_eq!(left.future_events, usize::from(CHANNEL_NOTIFICATIONS));
        assert!(left.test_runtime_bytes() > 0);
        assert!(left.outgoing.is_empty());

        for invalid in [0, u16::MAX] {
            assert!(left.install(now, primary(invalid, Receive)).is_err());
        }
        let outside_peer_capacity = left.install(now, primary(10, Receive)).unwrap();
        let mut left_events = Vec::new();
        let mut right_events = Vec::new();
        left.connect(now);
        assert_eq!(
            left.outgoing.front().unwrap().get(20..24),
            Some(u32::MAX.to_be_bytes().as_slice()),
            "native INIT advertises the exact full-width receive window without allocating its capacity"
        );
        let init = left.poll_packet().expect("INIT");
        right.handle_input(now, &init);
        let init_ack = right.poll_packet().expect("INIT ACK");
        left.handle_input(now, &init_ack);
        let cookie_echo = left.poll_packet().expect("COOKIE ECHO");
        right.handle_input(now, &cookie_echo);
        let cookie_ack = right.poll_packet().expect("COOKIE ACK");
        assert_eq!(cookie_ack[12], 11);
        assert_eq!(left.socket.state(), SocketState::Connecting);
        assert_eq!(right.socket.state(), SocketState::Connected);

        let wrong = Bytes::from(client.opposite().packet(1, 0, b"wrong role").unwrap());
        assert_eq!(
            right.send_installed(now, peer, wrong.clone()),
            Err((WriteError::InvalidRtp, wrong))
        );
        let first = Bytes::from(client.packet(1, 0, b"first control").unwrap());
        right
            .send_installed(now, peer, first.clone())
            .expect("peer DATA before COOKIE ACK");
        let data = right.poll_packet().expect("first peer DATA");
        left.handle_input(now, &data);
        assert_eq!(left.socket.state(), SocketState::Connecting);
        assert_eq!(left.stream_capacity(), None);
        while let Some(event) = left.poll_event(now) {
            assert!(!matches!(
                event,
                Event::DataChannel(
                    DataChannelEvent::Opened { .. } | DataChannelEvent::Message { .. }
                )
            ));
            left_events.push(event);
        }
        assert_eq!(left.queued_inbound_payload_bytes, 0);
        left.handle_input(now, &cookie_ack);
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut left_events,
            &mut right_events,
        );
        assert_eq!(opened_channel(&left_events), Some(sid));
        assert_eq!(opened_channel(&right_events), Some(sid));
        assert_eq!(left.installation_state(outside_peer_capacity), None);
        assert!(left_events.iter().any(|event| matches!(event,
            Event::DataChannel(DataChannelEvent::InstallationFailed { installation })
            if *installation == outside_peer_capacity
        )));
        assert!(!left.pending_installations.contains_key(&StreamId(10)));
        assert!(!left.resetting.contains_key(&StreamId(10)));
        let opened = left_events.iter().position(|event| matches!(event, Event::DataChannel(DataChannelEvent::Opened { installation, .. }) if *installation == local)).unwrap();
        let message = left_events.iter().position(|event| matches!(event, Event::DataChannel(DataChannelEvent::Message { installation, message: bytes, .. }) if *installation == local && *bytes == first)).unwrap();
        assert!(opened < message);
        left.cancel_installation(now, local)
            .expect("reset active declaration");
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut left_events,
            &mut right_events,
        );
        assert!(left.channels.is_empty());
        assert!(right.channels.is_empty());

        assert_eq!(left.test_runtime_bytes(), 0);
        assert_eq!(left.stream_capacity(), Some(8));
        assert_eq!(right.stream_capacity(), Some(8));
        let metrics = left.socket.get_metrics().unwrap();
        assert_eq!(metrics.negotiated_maximum_incoming_streams, 8);
        assert_eq!(metrics.negotiated_maximum_outgoing_streams, 16);

        assert!(left.install(now, primary(8, Send)).is_err());
        let active = left.install(now, primary(7, Send)).unwrap();
        left.install(now, primary(6, Send)).unwrap();
        left.reset_all_cursor = Some(StreamId(0));
        assert_eq!(
            left.send_installed(now, active, primary_packet(b"fenced"))
                .unwrap_err()
                .0,
            WriteError::InvalidState
        );
        assert!(left.install(now, primary(5, Send)).is_err());
        left.visit_reset_all();
        assert!(left.channel(StreamId(6)).unwrap().state == DataChannelInstallationState::Closed);
        assert!(matches!(
            left.channel(StreamId(7)).unwrap().state,
            DataChannelInstallationState::Open { .. }
        ));
        assert_eq!(left.reset_all_cursor, Some(StreamId(7)));
        left.visit_reset_all();
        assert!(left.channel(StreamId(7)).unwrap().state == DataChannelInstallationState::Closed);
        assert_eq!(left.reset_all_cursor, Some(StreamId(8)));
        left.visit_reset_all();

        assert_eq!(left.reset_all_cursor, None);
    }

    #[test]
    fn managed_installation_owns_funded_waiting_cancellation_and_reset_progress() {
        let limits = ConnectionLimits {
            max_inbound_data_message_bytes: 1_058,
            ..ConnectionLimits::default()
        };
        let buffers = buffer_limits(limits).unwrap();
        assert_eq!(buffers.send_buffer_bytes, limits.max_buffered_data_bytes);
        assert_eq!(receive_message_bytes(limits), 1_058);
        let reserved = buffers.receive_reservation().unwrap();
        let start = Instant::now();
        let mut now = start;
        let funded = |max_data_runtime_bytes| {
            Association::new(
                facts(),
                ConnectionLimits {
                    max_data_runtime_bytes,
                    ..limits
                },
                start,
                [1; 32],
            )
        };
        assert_eq!(
            funded(reserved - 1).err(),
            Some(AcceptError::InvalidConfiguration)
        );
        let mut left = funded(reserved).unwrap();
        let mut right = Association::new(facts(), limits, start, [2; 32]).unwrap();

        let declaration = primary(2, Send);
        let stream = StreamId(2);
        assert_eq!(left.max_runtime_bytes, 0);
        let lifetime = left.next_channel_lifetime;
        assert_eq!(
            left.install(now, declaration),
            Err((WriteError::WouldBlock, declaration))
        );
        assert_eq!(left.next_channel_lifetime, lifetime);
        assert_eq!(left.test_runtime_bytes(), 0);
        assert!(left.pending_installations.is_empty());
        left = funded(limits.max_data_runtime_bytes).unwrap();
        assert_eq!(
            left.max_runtime_bytes,
            limits.max_data_runtime_bytes - reserved
        );
        let canceled = left.install(now, declaration).unwrap();
        assert_eq!(
            left.installation_state(canceled),
            Some(DataChannelInstallationState::Pending)
        );
        assert_eq!(left.test_reset_runtime_bytes(), RESET_BYTES);
        assert_eq!(left.future_events, usize::from(CHANNEL_NOTIFICATIONS));
        assert!(left.outgoing.is_empty() && !left.has_pending_events());
        left.cancel_installation(now, canceled).unwrap();
        assert_eq!(left.installation_state(canceled), None);
        assert_eq!(left.test_reset_runtime_bytes(), 0);
        assert_eq!(left.test_runtime_bytes(), 0);
        assert!(left.outgoing.is_empty() && !left.has_pending_events());
        assert!(left.poll_event(now).is_none());
        let original = left.install(now, declaration).unwrap();
        left.cancel_installation(now, canceled).unwrap();
        assert_eq!(
            left.installation_state(original),
            Some(DataChannelInstallationState::Pending)
        );
        right.install(now, primary(2, Receive)).unwrap();
        left.connect(now);
        right.connect(now);
        let mut left_events = Vec::new();
        let mut right_events = Vec::new();
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut left_events,
            &mut right_events,
        );
        let Some(DataChannelInstallationState::Open { at: opened_at }) =
            left.installation_state(original)
        else {
            panic!("managed channel did not activate")
        };
        assert!(opened_at >= start && opened_at <= now);
        assert_eq!(left.primary(original).unwrap().0, Send);
        assert_eq!(right.primary(original), None);
        assert_eq!(right.installation_state(original), None);
        right.cancel_installation(now, original).unwrap();
        assert!(matches!(
            right.channel(stream).unwrap().state,
            DataChannelInstallationState::Open { .. }
        ));
        left.cancel_installation(now, original).unwrap();
        assert_eq!(
            left.installation_state(original),
            Some(DataChannelInstallationState::Closed)
        );
        let replacement = left.install(now, declaration).unwrap();
        assert_eq!(
            left.installation_state(replacement),
            Some(DataChannelInstallationState::Pending)
        );
        assert_eq!(left.test_reset_runtime_bytes(), 2 * RESET_BYTES);
        left.cancel_installation(now, original).unwrap();
        assert_eq!(
            left.installation_state(replacement),
            Some(DataChannelInstallationState::Pending)
        );
        assert!(left.ready_resets.is_empty());
        assert_eq!(
            left.installation_state(replacement),
            Some(DataChannelInstallationState::Pending)
        );
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut left_events,
            &mut right_events,
        );
        assert!(matches!(
            left.installation_state(replacement),
            Some(DataChannelInstallationState::Open { .. })
        ));
        assert_eq!(left.installation_state(original), None);
        left.cancel_installation(now, original).unwrap();
        right.install(now, primary(2, Receive)).unwrap();
        let stale = primary_packet(b"stale");
        let before = left.buffered_payload_bytes;
        assert_eq!(
            left.send_installed(now, original, stale.clone()),
            Err((WriteError::InvalidState, stale.clone()))
        );
        assert_eq!(
            right.send_installed(now, replacement, stale.clone()),
            Err((WriteError::InvalidState, stale))
        );
        assert_eq!(left.buffered_payload_bytes, before);
        left.send_installed(now, replacement, primary_packet(b"replacement"))
            .unwrap();
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut left_events,
            &mut right_events,
        );
        assert!(right_events.iter().any(|event| matches!(event, Event::DataChannel(DataChannelEvent::Message { message: bytes, .. }) if *bytes==primary_packet(b"replacement"))));
        left.cancel_installation(now, replacement).unwrap();
        let failed = left.install(now, declaration).unwrap();
        left.fail_reset(stream);
        assert_eq!(left.installation_state(failed), None);
        assert!(
            left.channel(stream).is_some(),
            "the old failed-reset lifetime still owns the SID"
        );
        let mut reported = false;
        while let Some(event) = left.poll_event(now) {
            reported |= matches!(event, Event::DataChannel(DataChannelEvent::InstallationFailed { installation }) if installation == failed);
        }
        assert!(
            reported,
            "an old SID occupant cannot suppress the managed failure fact"
        );
        assert_eq!(
            left.install(now, declaration),
            Err((WriteError::InvalidState, declaration))
        );
        left.test_reset_runtime_bytes();
        left.abort();
        assert_eq!(left.test_runtime_bytes(), 0);
        assert_eq!(left.installation_state(replacement), None);
    }

    #[test]
    fn bounded_fragment_reassembly_fences_only_the_installed_stream() {
        const LIMIT: usize = 1_058;
        let limits = ConnectionLimits::default();
        let start = Instant::now();
        let mut now = start;
        let mut left = Association::new(facts(), limits, start, [3; 32]).unwrap();
        let mut right = Association::new(facts(), limits, start, [4; 32]).unwrap();
        let mut small = left.socket.options();
        // Force genuine SCTP fragmentation: every individual chunk fits the
        // bound even when the reconstructed message would exceed it.
        small.mtu = 600;
        left.socket = Socket::new("small-mtu-test", &small);
        let stream = DataChannelId::from_value(2);

        let signal = DataChannelId::from_value(3);
        let wire = crate::PrimaryRtp::new(7, 102, u16::try_from(LIMIT).unwrap())
            .unwrap()
            .with_metadata(1, 2)
            .unwrap();
        let scoped = crate::ChannelWire::new(wire, 9, true).unwrap();

        let mut data = DataChannelConfig {
            id: DataChannelId::from_value(1),
            framing: DataChannelFraming::Primary(Receive, scoped),
        };
        assert!(right.install(now, data).is_err());
        data.id = stream;
        let installation = right.install(now, data).unwrap();
        data.framing = DataChannelFraming::Primary(Send, scoped);
        let sender = left.install(now, data).unwrap();
        data.id = signal;
        let other = left.install(now, data).unwrap();
        data.framing = DataChannelFraming::Primary(Receive, scoped);
        right.install(now, data).unwrap();
        left.connect(now);
        right.connect(now);
        let mut left_events = Vec::new();
        let mut right_events = Vec::new();
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut left_events,
            &mut right_events,
        );
        assert_eq!(
            right.primary(installation),
            Some((crate::RtpDirection::Receive, scoped))
        );
        let header = crate::ChannelPacket {
            sequence: 1,
            timestamp: 2,
            marker: true,
            descriptor: Some(&[0xc0, 0, 0, 0x80, 0, 0xe0]),
            capture_time: Some(&[9; 8]),
            payload: &[],
        };
        let mut packet = Vec::with_capacity(LIMIT);
        let payload = vec![1; LIMIT - wire.layout(header).unwrap().wire_bytes()];
        let primary = crate::ChannelPacket {
            payload: &payload,
            ..header
        };
        assert!(wire.write(primary, &mut packet));
        assert_eq!(wire.parse(&packet), Ok(primary));
        let framing = DataChannelFraming::Primary(crate::RtpDirection::Receive, scoped);
        for (ppid, payload) in [
            (PpId(51), packet.clone()),
            (BINARY_PPID, Vec::new()),
            (BINARY_PPID, packet[..20].to_vec()),
        ] {
            assert!(!framing.accepts(&Message::new(StreamId(stream.value()), ppid, payload)));
        }
        let legal = Bytes::from(packet);

        let mut sibling = legal.to_vec();
        *sibling.last_mut().unwrap() = 4;
        let sibling = Bytes::from(sibling);
        let mut tails = Vec::new();
        for (token, bytes) in [(sender, &legal), (other, &sibling)] {
            left.send_installed(now, token, bytes.clone()).unwrap();
            right.handle_input(now, &left.poll_packet().expect("first fragment"));
            tails.push(left.poll_packet().expect("last fragment"));
            assert!(!left.has_packet());
        }
        assert_eq!(right.socket.get_metrics().unwrap().rx_messages_count, 0);
        assert_eq!(right.queued_inbound_payload_bytes, 0);
        for tail in tails {
            right.handle_input(now, &tail);
        }
        assert_eq!(right.socket.get_metrics().unwrap().rx_messages_count, 2);
        assert_eq!(right.queued_inbound_payload_bytes, 2 * LIMIT);
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut left_events,
            &mut right_events,
        );
        assert!(right_events.iter().any(|event| matches!(event, Event::DataChannel(DataChannelEvent::Message { installation, message: bytes, .. }) if installation.channel() == stream && *bytes == legal)));
        assert!(right_events.iter().any(|event| matches!(event, Event::DataChannel(DataChannelEvent::Message { installation, message: bytes, .. }) if installation.channel() == signal && *bytes == sibling)));
        assert_eq!(right.queued_inbound_payload_bytes, 0);
        right_events.clear();

        let mut oversized = legal.to_vec();
        oversized.push(2);

        let oversized = Bytes::from(oversized);
        assert_eq!(
            left.send_installed(now, sender, oversized.clone()),
            Err((WriteError::MessageTooLarge, oversized.clone()))
        );
        left.socket
            .send(
                Message::new(StreamId(stream.value()), BINARY_PPID, oversized.to_vec()),
                &SendOptions {
                    unordered: true,
                    max_retransmissions: Some(0),
                    ..Default::default()
                },
            )
            .unwrap();
        left.drain_socket();
        let independent = legal;
        left.send_installed(now, other, independent.clone())
            .unwrap();
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut left_events,
            &mut right_events,
        );
        assert_eq!(right.primary(installation), None);
        assert!(right_events.iter().any(|event| matches!(event, Event::DataChannel(DataChannelEvent::Closed { installation }) if installation.channel() == stream)));
        assert!(!right_events.iter().any(|event| matches!(event, Event::DataChannel(DataChannelEvent::Message { installation, .. }) if installation.channel() == stream)));
        assert!(right_events.iter().any(|event| matches!(event, Event::DataChannel(DataChannelEvent::Message { installation, message: bytes, .. }) if installation.channel() == signal && *bytes == independent)));
    }

    #[test]
    fn stopped_association_reclaims_installations_in_bounded_turns() {
        let now = Instant::now();
        let mut association =
            Association::new(facts(), ConnectionLimits::default(), now, [9; 32]).unwrap();
        let mut installations = Vec::new();
        for index in 0..=MAX_WORK_PER_CALL {
            let declaration = primary(u16::try_from(index + 2).unwrap(), Receive);
            installations.push(association.install(now, declaration).unwrap());
        }
        association.abort_association();
        assert_eq!(
            association.pending_installations.len(),
            1,
            "terminal reclamation must yield"
        );
        assert!(association.has_pending_events());
        let mut failed = Vec::new();
        while let Some(event) = association.poll_event(now) {
            let Event::DataChannel(DataChannelEvent::InstallationFailed { installation }) = event
            else {
                panic!("an unadmitted channel produced a physical event")
            };
            failed.push(installation);
        }
        assert_eq!(failed, installations);
        let (mut active, _, now) =
            connected_pair(ConnectionLimits::default(), ConnectionLimits::default());
        let mut expected = Vec::new();
        for index in 0..=MAX_WORK_PER_CALL {
            expected.push(
                active
                    .install(now, primary(u16::try_from(index + 2).unwrap(), Receive))
                    .unwrap(),
            );
        }
        active.abort_association();
        assert_eq!(active.channels.len(), 1);
        let mut closed = Vec::new();
        while active.has_pending_events() {
            if let Some(event) = active.poll_event(now) {
                let Event::DataChannel(DataChannelEvent::Closed { installation }) = event else {
                    panic!("stale open after stop")
                };
                closed.push(installation);
            }
        }
        assert_eq!(closed, expected);
        assert_eq!(active.test_runtime_bytes(), 0);
        assert!(association.pending_installations.is_empty());
        assert_eq!(association.installation_cursor, None);
        assert_eq!(association.test_runtime_bytes(), 0);
        assert!(!association.has_pending_events());
        association.abort();
        assert_eq!(association.test_runtime_bytes(), 0);
    }

    #[test]
    fn data_channel_reuse_waits_for_both_resets_and_discards_old_lifetime_events() {
        let limits = ConnectionLimits::default();
        let (mut left, mut right, mut now) = connected_pair(limits, limits);

        let channel = primary(2, Receive);
        let id = channel.id;
        let stream = StreamId(id.value());
        let installation = left.install(now, channel).unwrap();
        let old_lifetime = installation.lifetime;
        let sender = right.install(now, primary(2, Send)).unwrap();
        right
            .send_installed(now, sender, primary_packet(b"old"))
            .unwrap();
        while let Some(packet) = right.poll_packet() {
            left.handle_input(now, &packet);
        }
        assert!(
            left.events
                .iter()
                .any(|queued| matches!(queued.event, DataChannelEvent::Message { .. }))
        );
        let queued = left
            .events
            .iter()
            .map(|event| event.retained_payload_bytes)
            .sum::<usize>();
        assert!(queued >= b"old".len());
        assert_eq!(left.queued_inbound_payload_bytes, queued);
        assert_eq!(left.test_reset_runtime_bytes(), RESET_BYTES);
        left.max_runtime_bytes = left.test_runtime_bytes();
        left.cancel_installation(now, installation).unwrap();
        assert_eq!(left.test_reset_runtime_bytes(), RESET_BYTES);
        assert_eq!(left.queued_inbound_payload_bytes, queued);
        assert!(
            !left
                .events
                .iter()
                .any(|event| { matches!(event.event, DataChannelEvent::ResetComplete { .. }) })
        );
        assert_eq!(
            left.send_installed(now, installation, primary_packet(b"blocked"))
                .map_err(|(error, _)| error),
            Err(WriteError::InvalidState)
        );
        // Exchange real reset traffic while the caller withholds its left event drain.
        for _ in 0..500 {
            while let Some(packet) = left.poll_packet() {
                right.handle_input(now, &packet);
            }
            while let Some(packet) = right.poll_packet() {
                left.handle_input(now, &packet);
            }
            if left.resetting.is_empty() && right.resetting.is_empty() {
                break;
            }
            now = now.checked_add(Duration::from_millis(10)).unwrap();
            for association in [&mut left, &mut right] {
                association.advance_time(now);
                association.drain_socket();
            }
        }
        assert!(left.channels.is_empty() && right.channels.is_empty());
        assert!(left.resetting.is_empty() && right.resetting.is_empty());
        assert_eq!(left.test_reset_runtime_bytes(), 0);
        assert_eq!(right.test_reset_runtime_bytes(), 0);
        assert_eq!(left.queued_inbound_payload_bytes, queued);
        assert_eq!(left.future_events, 0);
        let mut events = left.events.iter();
        assert!(
            matches!(events.next().map(|event| &event.event), Some(DataChannelEvent::Opened { installation, .. }) if installation.lifetime==old_lifetime)
        );
        assert!(matches!(
            events.next().map(|event| &event.event),
            Some(DataChannelEvent::Message {installation,..}) if installation.lifetime==old_lifetime
        ));
        assert!(
            matches!(events.next().map(|event| &event.event), Some(DataChannelEvent::Closed { installation }) if installation.lifetime==old_lifetime)
        );
        assert!(
            matches!(events.next().map(|event| &event.event), Some(DataChannelEvent::ResetComplete { channel, installation: Some(token) }) if *channel == id && *token == installation)
        );
        assert!(events.next().is_none());

        let mut right_events = Vec::new();
        while let Some(event) = right.poll_event(now) {
            right_events.push(event);
        }
        assert!(right_events.iter().any(|event| matches!(event,
            Event::DataChannel(DataChannelEvent::ResetComplete { channel, .. }) if *channel == id
        )));

        let exact = CHANNEL_BYTES
            + RESET_BYTES
            + (left.events.len() + usize::from(CHANNEL_NOTIFICATIONS)) * EVENT_BYTES;
        left.max_runtime_bytes = exact - 1;
        let generation = left.next_channel_lifetime;
        let held = left.test_runtime_bytes();
        assert_eq!(
            left.install(now, channel),
            Err((WriteError::WouldBlock, channel))
        );
        assert_eq!(left.next_channel_lifetime, generation);
        assert_eq!(left.test_runtime_bytes(), held);
        left.max_runtime_bytes = exact;
        left.install(now, channel).unwrap();
        let sender = right.install(now, primary(2, Send)).unwrap();
        assert_eq!(left.test_runtime_bytes(), left.max_runtime_bytes);
        assert_ne!(left.channel(stream).unwrap().lifetime, old_lifetime);
        let mut left_events = Vec::new();
        while let Some(event) = left.poll_event(now) {
            left_events.push(event);
        }
        assert_eq!(opened_channel(&left_events), Some(id));
        assert!(matches!(
            left_events.as_slice(),
            [
                Event::DataChannel(DataChannelEvent::ResetComplete { installation: Some(token), .. }),
                Event::DataChannel(DataChannelEvent::Opened { .. }),
            ] if *token == installation
        ));
        left.cancel_installation(now, installation).unwrap();
        assert!(matches!(
            left.channel(stream).unwrap().state,
            DataChannelInstallationState::Open { .. }
        ));

        assert_eq!(left.queued_inbound_payload_bytes, 0);
        right
            .send_installed(now, sender, primary_packet(b"new"))
            .unwrap();
        left_events.clear();
        right_events.clear();
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut left_events,
            &mut right_events,
        );
        assert!(left_events.iter().any(|event| matches!(event, Event::DataChannel(DataChannelEvent::Message { installation: current, message: bytes, .. }) if current.channel() == id && *current != installation && *bytes==primary_packet(b"new"))));
        assert!(left_events.iter().all(|event| !matches!(
            event,
            Event::DataChannel(
                DataChannelEvent::Closed { .. } | DataChannelEvent::ResetComplete { .. }
            )
        )));
        assert!(left_events.iter().all(|event| !matches!(event, Event::DataChannel(DataChannelEvent::Message { message: bytes, .. }) if *bytes==primary_packet(b"old"))));
        assert_eq!(left.queued_inbound_payload_bytes, 0);

        let unknown = right.install(now, primary(4, Receive)).unwrap();
        right.cancel_installation(now, unknown).unwrap();
        left.max_runtime_bytes += RESET_BYTES + 4 * EVENT_BYTES;
        while let Some(packet) = right.poll_packet() {
            left.handle_input(now, &packet);
        }
        assert!(left.resetting.contains_key(&StreamId(4)));
        assert!(left.channel(StreamId(4)).is_none());
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut left_events,
            &mut right_events,
        );
        assert!(left_events.iter().any(|event| matches!(event,Event::DataChannel(DataChannelEvent::ResetComplete{channel,installation:None}) if channel.value()==4)));
        assert!(matches!(
            left.channels[&stream].state,
            DataChannelInstallationState::Open { .. }
        ));
        assert_eq!(left.test_reset_runtime_bytes(), RESET_BYTES);
    }

    #[test]
    fn data_channel_failed_reset_and_exhausted_counters_never_reuse_a_lifetime() {
        let (mut left, mut right, mut now) =
            connected_pair(ConnectionLimits::default(), ConnectionLimits::default());

        let stream = StreamId(3);
        let channel = primary(3, Send);
        let token = left.install(now, channel).unwrap();
        right.install(now, primary(3, Receive)).unwrap();
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        assert!(left.can_buffer(2, left.max_buffered_bytes));
        assert!(!left.can_buffer(2, left.max_buffered_bytes + 1));
        assert!(!left.can_buffer(usize::MAX, 1));
        let runtime = left.max_runtime_bytes;
        left.max_runtime_bytes = left.runtime_bytes().unwrap() + LIFECYCLE_BYTES;
        assert!(!left.can_buffer(2, 2));
        assert!(left.can_buffer(1, 1));
        left.max_runtime_bytes = runtime;
        left.next_lifecycle = u64::MAX;
        assert!(!left.can_buffer(2, 2));
        left.send_installed(now, token, primary_packet(b"last"))
            .unwrap();
        assert_eq!(left.next_lifecycle, 0);
        assert_eq!(
            left.send_installed(now, token, primary_packet(b"no-wrap"))
                .map_err(|(error, _)| error),
            Err(WriteError::WouldBlock)
        );
        left.cancel_installation(now, token).unwrap();
        left.fail_reset(stream);
        let mut events = Vec::new();
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut events,
            &mut Vec::new(),
        );
        assert!(left.resetting.get(&stream).unwrap().failed);
        assert_eq!(
            left.install(now, channel),
            Err((WriteError::InvalidState, channel))
        );
        assert!(events.iter().any(|event| matches!(
            event,
            Event::DataChannel(DataChannelEvent::ResetFailed { .. })
        )));
        assert!(events.iter().all(|event| !matches!(
            event,
            Event::DataChannel(DataChannelEvent::ResetComplete { .. })
        )));
        assert_eq!(left.test_reset_runtime_bytes(), RESET_BYTES);

        right.install(now, primary(2, Receive)).unwrap();
        right.install(now, primary(6, Receive)).unwrap();
        right.max_runtime_bytes = right.test_runtime_bytes();
        let available = right.events.capacity() - right.events.len() - right.future_events;
        for _ in 0..available {
            right.handle_message(Message::new(
                StreamId(2),
                BINARY_PPID,
                primary_packet(b"x").to_vec(),
            ));
            assert!(matches!(
                right.channels[&StreamId(2)].state,
                DataChannelInstallationState::Open { .. }
            ));
        }
        let capacity = right.events.capacity();
        right.handle_message(Message::new(
            StreamId(2),
            BINARY_PPID,
            primary_packet(b"x").to_vec(),
        ));
        assert!(right.channels[&StreamId(2)].state == DataChannelInstallationState::Closed);
        assert!(matches!(
            right.channels[&StreamId(6)].state,
            DataChannelInstallationState::Open { .. }
        ));
        assert!(
            !right.stopped,
            "event exhaustion resets only the offending stream"
        );
        assert_eq!(right.events.capacity(), capacity);
        right.test_reset_runtime_bytes();
        for _ in 0..MAX_WORK_PER_CALL {
            while let Some(packet) = left.poll_packet() {
                right.handle_input(now, &packet);
            }
            while let Some(packet) = right.poll_packet() {
                left.handle_input(now, &packet);
            }
            left.advance_time(now);
            left.drain_socket();
            right.advance_time(now);
            right.drain_socket();
            if !right.channels.contains_key(&StreamId(2))
                && !left.channels.contains_key(&StreamId(2))
            {
                break;
            }
            now = now.checked_add(Duration::from_millis(10)).unwrap();
        }
        assert!(!right.channels.contains_key(&StreamId(2)));
        assert!(!left.channels.contains_key(&StreamId(2)));
        let mut cutoffs = Vec::new();
        while let Some(event) = right.poll_event(now) {
            cutoffs.push(event);
        }
        assert!(cutoffs.iter().all(|event| !matches!(event, Event::DataChannel(DataChannelEvent::Message { installation, .. }) if installation.channel().value() == 2)));
        assert!(cutoffs.iter().any(|event| matches!(event, Event::DataChannel(DataChannelEvent::ResetComplete { channel, .. }) if channel.value() == 2)));
        assert!(cutoffs.iter().all(|event| !matches!(event, Event::DataChannel(DataChannelEvent::Closed { installation }) if installation.channel().value() == 6)));
        let records = MAX_WORK_PER_CALL * 3 + 1;
        right.max_runtime_bytes = right.test_runtime_bytes() + records * EVENT_BYTES;
        right
            .prepare_events(0, records)
            .unwrap()
            .commit(&mut right.events);
        for _ in 0..records {
            right.handle_message(Message::new(
                StreamId(6),
                BINARY_PPID,
                primary_packet(b"x").to_vec(),
            ));
        }
        assert_eq!(
            right.events.len(),
            records,
            "funded events can outlive one processing turn"
        );
        assert!(matches!(
            right.channels[&StreamId(6)].state,
            DataChannelInstallationState::Open { .. }
        ));
        right.test_runtime_bytes();
        for _ in 0..records {
            assert!(
                matches!(right.poll_event(now), Some(Event::DataChannel(DataChannelEvent::Message { installation, message: bytes, .. })) if installation.channel().value() == 6 && bytes==primary_packet(b"x"))
            );
        }
        right.test_runtime_bytes();
        assert_eq!(left.test_reset_runtime_bytes(), RESET_BYTES);
        let unknown = StreamId(4);
        left.max_runtime_bytes = left.test_runtime_bytes() + RESET_BYTES + 4 * EVENT_BYTES;
        left.incoming_reset(unknown);
        assert!(!left.channels.contains_key(&unknown));
        assert!(left.resetting[&unknown].incoming);
        assert_eq!(left.test_reset_runtime_bytes(), 2 * RESET_BYTES);
        let credited = left.test_runtime_bytes();
        left.incoming_reset(unknown);
        assert_eq!(left.test_reset_runtime_bytes(), 2 * RESET_BYTES);
        assert_eq!(left.test_runtime_bytes(), credited);
        left.fail_reset(unknown);
        let mut failed = Vec::new();
        while let Some(event) = left.poll_event(now) {
            failed.push(event);
        }
        assert_eq!(failed.iter().filter(|event| matches!(event, Event::DataChannel(DataChannelEvent::ResetFailed { channel, installation: None }) if channel.value() == unknown.0)).count(), 1);
        left.fail_reset(unknown);
        assert!(left.poll_event(now).is_none());
        assert!(left.resetting[&unknown].failed);
        assert_eq!(left.test_reset_runtime_bytes(), 2 * RESET_BYTES);
        left.max_runtime_bytes = left.test_runtime_bytes();
        left.incoming_reset(StreamId(6));
        assert!(
            left.stopped,
            "cannot retain an unknown reset barrier at full capacity"
        );
        assert!(!left.resetting.contains_key(&StreamId(6)));
        assert_eq!(left.test_reset_runtime_bytes(), 2 * RESET_BYTES);
        assert_eq!(left.begin_reset(StreamId(8)), Err(WriteError::InvalidState));
        assert!(!left.resetting.contains_key(&StreamId(8)));
        left.abort();
        assert_eq!(left.test_reset_runtime_bytes(), 0);
        let lifetime = left.next_channel_lifetime;

        left.handle_message(Message::new(StreamId(1), PpId(50), vec![3]));
        assert_eq!(left.next_channel_lifetime, lifetime);
        assert!(left.channels.is_empty());
        assert_eq!(left.test_reset_runtime_bytes(), 0);
        left.next_channel_lifetime = u64::MAX;
        assert_eq!(
            left.allocate_channel_lifetime().map(Generation::get),
            Ok(u64::MAX)
        );
        assert_eq!(
            left.allocate_channel_lifetime(),
            Err(WriteError::WouldBlock)
        );
        right.incoming_reset(StreamId(8));
        assert!(right.resetting[&StreamId(8)].notification_reserved);
        right.test_reset_runtime_bytes();
        right.abort();
        assert_eq!(right.future_events, 0);
        assert_eq!(right.events.capacity(), 0);
        assert_eq!(right.test_runtime_bytes(), 0);
    }

    #[test]
    fn activation_is_bounded_and_fenced_by_reset_all() {
        let start = Instant::now();
        let limits = ConnectionLimits::default();
        let mut left = Association::new(facts(), limits, start, [1; 32]).unwrap();
        let mut right = Association::new(facts(), limits, start, [2; 32]).unwrap();

        for index in 0..=2 * MAX_WORK_PER_CALL {
            left.install(start, primary(u16::try_from(index + 2).unwrap(), Receive))
                .unwrap();
        }
        left.connect(start);
        right.connect(start);
        let mut fenced = false;
        for _ in 0..32 {
            while let Some(packet) = left.poll_packet() {
                right.handle_input(start, &packet);
            }
            while let Some(packet) = right.poll_packet() {
                left.socket.handle_input(&packet);
                if !fenced && left.socket.state() == SocketState::Connected {
                    left.drain_socket();
                    assert!(!left.channels.is_empty());
                    assert!(!left.pending_installations.is_empty());
                    let last_installation =
                        StreamId(u16::try_from(2 * MAX_WORK_PER_CALL + 2).unwrap());
                    left.reset_all_cursor = Some(StreamId(0));
                    left.activate_installation(last_installation);
                    assert!(left.pending_installations.contains_key(&last_installation));
                    left.handle_message(Message::new(
                        StreamId(2),
                        BINARY_PPID,
                        primary_packet(b"fenced").to_vec(),
                    ));
                    left.drain_socket();
                    assert!(
                        left.reset_all_cursor.is_some(),
                        "reset traversal must yield"
                    );
                    assert!(left.has_pending_events());
                    fenced = true;
                } else {
                    left.drain_socket();
                }
            }
            while let Some(event) = left.poll_event(start) {
                assert!(matches!(
                    event,
                    Event::DataChannel(
                        DataChannelEvent::Closed { .. }
                            | DataChannelEvent::ResetFailed { .. }
                            | DataChannelEvent::InstallationFailed { .. }
                    )
                ));
            }

            if fenced && left.reset_all_cursor.is_none() && left.installation_cursor.is_none() {
                break;
            }
        }
        assert!(fenced);
        assert!(left.pending_installations.is_empty());
        left.abort();
        assert_eq!(left.test_runtime_bytes(), 0);
        let mut pending = Association::new(facts(), limits, start, [1; 32]).unwrap();
        pending.install(start, primary(2, Send)).unwrap();
        let installation = pending.install(start, primary(3, Receive)).unwrap();
        pending.begin_shutdown(start, start);
        assert!(pending.is_stopped());
        let mut closed = Vec::new();
        while let Some(event) = pending.poll_event(start) {
            let channel = match event {
                Event::DataChannel(
                    DataChannelEvent::Closed { installation }
                    | DataChannelEvent::InstallationFailed { installation },
                ) => installation.channel(),
                _ => panic!("shutdown admitted a pending declaration"),
            };
            closed.push(channel.value());
        }
        closed.sort_unstable();
        assert_eq!(closed, [2, 3]);
        assert_eq!(pending.installation_state(installation), None);
        pending.abort();
        assert_eq!(pending.test_runtime_bytes(), 0);
    }

    #[test]
    fn delayed_sacks_discard_an_unfinished_message_and_release_writer_credit() {
        // Native maximum record: 65,536 bytes in 84 primaries with 24 bytes
        // of framing per message. Use the same sizes with a plain RTP header.
        let limits = ConnectionLimits {
            max_buffered_data_bytes: 65_536 + 84 * 24,
            ..ConnectionLimits::default()
        };
        let fragment = |tag| {
            let size = if tag == 83 { 642 } else { 794 };
            primary_packet(&vec![tag; size])
        };
        let (mut left, mut right, mut now) = connected_pair(limits, limits);
        let sender = left.install(now, primary(2, Send)).unwrap();
        let sibling = left.install(now, primary(3, Send)).unwrap();
        let receiver = right.install(now, primary(2, Receive)).unwrap();
        let other = right.install(now, primary(3, Receive)).unwrap();
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut Vec::new(),
            &mut Vec::new(),
        );

        let mut received = Vec::new();
        for tag in 0..84 {
            left.send_installed(now, sender, fragment(tag)).unwrap();
        }
        let healthy = primary_packet(b"healthy");
        assert_eq!(
            left.send_installed(now, sibling, healthy.clone()),
            Err((WriteError::WouldBlock, healthy.clone()))
        );
        // Deliver every SCTP packet but defer SACKs until the sender's T3 timer.

        while let Some(packet) = left.poll_packet() {
            right.handle_input(now, &packet);
        }
        assert!(right.has_packet());
        now = left.next_deadline().unwrap();
        assert!(left.poll_event(now).is_none());
        assert!(left.take_write_retry());
        assert!(!left.take_write_retry());
        left.send_installed(now, sibling, healthy.clone()).unwrap();
        for _ in 0..100 {
            drive(
                &mut left,
                &mut right,
                &mut now,
                &mut Vec::new(),
                &mut received,
            );
            if left.buffered_payload_bytes() == 0 {
                break;
            }
        }
        assert_eq!(left.buffered_payload_bytes(), 0);
        let mut tags = std::collections::BTreeSet::new();
        let mut siblings = 0;
        for event in received {
            let Event::DataChannel(DataChannelEvent::Message {
                installation,
                message,
                ..
            }) = event
            else {
                panic!("unexpected channel transition")
            };
            if installation == other {
                assert_eq!(message, healthy);
                siblings += 1;
            } else {
                assert_eq!(installation, receiver);
                let tag = *message.last().unwrap();
                assert!(tag < 84);
                assert_eq!(message, fragment(tag));
                assert!(tags.insert(tag));
            }
        }
        assert_eq!(siblings, 1);
        assert_eq!(left.incomplete_messages, 1);
        assert_eq!(tags.len() as u64 + left.incomplete_messages, 84);
        assert!(left.unconfirmed_messages > 0);
        assert_eq!(
            (right.incomplete_messages, right.unconfirmed_messages),
            (0, 0)
        );
    }

    #[test]
    fn capped_native_lifecycle_drain_remains_ready_without_user_events() {
        let limits = ConnectionLimits::default();
        let (mut left, mut right, mut now) = connected_pair(limits, limits);

        let channel = left.install(now, primary(2, Send)).unwrap();
        right.install(now, primary(2, Receive)).unwrap();
        let mut left_events = Vec::new();
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut left_events,
            &mut Vec::new(),
        );
        let mut acknowledgements = Vec::new();
        for _ in 0..192 {
            left.send_installed(now, channel, primary_packet(&[1]))
                .expect("bounded tiny message");
            while let Some(packet) = left.poll_packet() {
                right.handle_input(now, &packet);
                while right.poll_event(now).is_some() {}
                while let Some(ack) = right.poll_packet() {
                    acknowledgements.push(ack);
                }
            }
        }
        let before = left.buffered_payload_bytes();
        let cumulative = acknowledgements.pop().expect("cumulative acknowledgement");
        left.handle_input(now, &cumulative);
        assert!(
            left.native_drain_exhausted,
            "real cumulative ACK exhausts callback work"
        );
        assert!(left.has_pending_events());
        for _ in 0..8 {
            assert!(
                left.poll_event(now).is_none(),
                "lifecycle work is not an application event"
            );
            if !left.has_pending_events() {
                break;
            }
        }
        assert!(
            !left.has_pending_events(),
            "bounded continuation makes progress"
        );
        assert!(left.buffered_payload_bytes() < before);
    }

    #[test]

    fn packet_limits_follow_direction_and_reject_unsupported_framing() {
        let start = Instant::now();
        for (maximum, unlimited, expected) in [
            (None, false, 65536),
            (None, true, usize::MAX),
            (Some(1057), false, 1057),
            (Some(1058), false, 1058),
        ] {
            let peer = SctpSessionFacts {
                max_message_size: maximum,
                unlimited_message_size: unlimited,
                ..facts()
            };
            let mut owner =
                Association::new(peer, ConnectionLimits::default(), start, [8; 32]).unwrap();
            assert_eq!(owner.peer_max_message_bytes, expected);
            assert_eq!(
                owner.install(start, primary(2, Receive)).is_ok(),
                expected >= 1058
            );
        }
        let limits = ConnectionLimits {
            max_inbound_data_message_bytes: 1057,
            ..Default::default()
        };
        let mut owner = Association::new(facts(), limits, start, [8; 32]).unwrap();
        assert!(owner.install(start, primary(2, Send)).is_err());
        let limits = ConnectionLimits::default();
        let (mut left, mut right, now) = connected_pair(limits, limits);
        let sibling = right.install(now, primary(2, Receive)).unwrap();
        for (sid, ppid) in (3..).zip([50, 51, 56, 57, 99, 53]) {
            let token = right.install(now, primary(sid, Receive)).unwrap();
            let payload = if ppid == 53 {
                vec![1]
            } else {
                primary_packet(b"valid").to_vec()
            };
            right.handle_message(Message::new(StreamId(sid), PpId(ppid), payload));
            assert_eq!(
                right.installation_state(token),
                Some(DataChannelInstallationState::Closed)
            );
            assert!(right.primary(sibling).is_some());
        }
        let token = left.install(now, primary(2, Send)).unwrap();
        let one = primary_packet(&[1; 36]);
        left.send_installed(now, token, one.clone()).unwrap();
        assert_eq!(left.channel_queued_payload_bytes(token), Some(0));
        assert_eq!(left.buffered_payload_bytes(), one.len());
        for _ in 0..64 {
            left.send_installed(now, token, primary_packet(&[2; 1024]))
                .unwrap();
        }
        let queued = left.channel_queued_payload_bytes(token).unwrap();
        assert!(queued > 0 && queued <= 64 * 1036);
        assert_eq!(left.buffered_payload_bytes(), one.len() + 64 * 1036);
        assert_eq!(left.channel_queued_payload_bytes(sibling), None);
    }

    #[test]
    fn packet_credit_and_shutdown_are_bounded() {
        let right_limits = ConnectionLimits {
            max_buffered_data_bytes: 1058,
            ..Default::default()
        };
        let (mut left, mut right, mut now) = connected_pair(right_limits, right_limits);
        let sender = left.install(now, primary(3, Send)).unwrap();
        let receiver = right.install(now, primary(3, Receive)).unwrap();
        let incoming = left.install(now, primary(2, Receive)).unwrap();
        let offender = right.install(now, primary(2, Receive)).unwrap();
        let mut left_events = Vec::new();
        let mut right_events = Vec::new();
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut left_events,
            &mut right_events,
        );

        left.send_installed(now, sender, primary_packet(&[7; 4]))
            .unwrap();
        let data_packet = left.poll_packet().expect("real native DATA packet");
        for _ in 0..MAX_WORK_PER_CALL * 2 {
            right.handle_input(now, &data_packet);
            if right.outgoing.len() > MAX_WORK_PER_CALL {
                break;
            }
        }
        assert!(!right.stopped);
        assert!(
            right.outgoing.len() > MAX_WORK_PER_CALL,
            "real duplicate DATA generates more queued native SACKs than the former packet ceiling"
        );
        right.test_packet_bytes();
        let mut acknowledgement = right.poll_packet().unwrap();
        acknowledgement.reserve(acknowledgement.capacity() + 64);
        let pointer = acknowledgement.as_ptr();
        let capacity = acknowledgement.capacity();
        let contents = acknowledgement.clone();
        right.clear_packets();
        right.max_packet_bytes = capacity + PACKET_BYTES - 1;
        let acknowledgement = right
            .queue_packet(acknowledgement)
            .expect_err("one byte short including packet capacity and deque backing");
        assert_eq!(acknowledgement.as_ptr(), pointer);
        assert_eq!(acknowledgement, contents);
        assert_eq!(right.test_packet_bytes(), 0);
        right.max_packet_bytes += 1;
        right.queue_packet(acknowledgement).unwrap();
        assert_eq!(right.test_packet_bytes(), right.max_packet_bytes);
        let held_packet = right.poll_packet().unwrap();
        assert_eq!(held_packet.as_ptr(), pointer);
        assert_eq!(right.outgoing_packet_bytes, 0);
        assert_eq!(
            right.test_packet_bytes(),
            PACKET_BYTES,
            "live channels reuse the funded deque backing, caller retains the packet"
        );
        right.max_packet_bytes = right_limits.max_transport_output_bytes;
        right.queue_packet(held_packet.clone()).unwrap();
        drive(
            &mut left,
            &mut right,
            &mut now,
            &mut left_events,
            &mut right_events,
        );

        assert!(right_events.iter().any(|event|matches!(event,Event::DataChannel(DataChannelEvent::Message{installation,message}) if *installation==receiver && *message==primary_packet(&[7;4]))));
        let mut full = Vec::with_capacity(1058);
        full.extend_from_slice(&primary_packet(b"held"));
        right.handle_message(Message::new(StreamId(3), BINARY_PPID, full));
        assert_eq!(right.queued_inbound_payload_bytes, 1058);
        right.handle_message(Message::new(
            StreamId(2),
            BINARY_PPID,
            primary_packet(b"excess").to_vec(),
        ));
        assert_eq!(
            right.installation_state(offender),
            Some(DataChannelInstallationState::Closed)
        );
        assert!(right.primary(receiver).is_some());
        let Some(Event::DataChannel(DataChannelEvent::Message {
            installation,
            message: held,
        })) = right.poll_event(now)
        else {
            panic!("sibling delivery lost")
        };
        assert_eq!(installation, receiver);
        assert_eq!(right.queued_inbound_payload_bytes, 0);
        let deadline = now
            .checked_add(Duration::from_millis(20))
            .expect("deadline");
        right.begin_shutdown(now, deadline);
        let after = deadline
            .checked_add(Duration::from_millis(1))
            .expect("after");
        let _ = right.poll_event(after);
        assert!(right.stopped);
        assert!(!right.has_packet());
        let mut payload = Vec::with_capacity(64);

        payload.extend_from_slice(&primary_packet(b"bye"));
        left.handle_message(Message::new(
            StreamId(incoming.channel().value()),
            BINARY_PPID,
            payload,
        ));
        assert_eq!(left.queued_inbound_payload_bytes, 64);
        left.max_packet_bytes = 0;
        left.send_installed(now, sender, primary_packet(b"end"))
            .expect("native send commits before its packet cannot be retained");
        assert!(
            left.stopped,
            "unretainable emitted native packet fails the association closed"
        );
        assert_eq!(left.test_packet_bytes(), 0);
        assert!(
            left.events
                .iter()
                .any(|event| matches!(event.event, DataChannelEvent::Closed { .. })),
            "prepaid cutoff notifications survive packet exhaustion"
        );
        left.abort_association();
        assert_eq!(left.queued_inbound_payload_bytes, 64);
        left.abort();
        assert!(left.stopped);
        assert!(!left.has_packet());
        assert!(left.events.is_empty());
        assert_eq!(left.queued_inbound_payload_bytes, 0);
        let rejected = left
            .queue_packet(held_packet)
            .expect_err("late output after abort cannot resurrect storage");
        assert_eq!(rejected.as_ptr(), pointer);
        assert_eq!(left.test_packet_bytes(), 0);
        assert_eq!(left.outgoing.capacity(), 0);
        assert_eq!(held, primary_packet(b"held"));
    }
}
