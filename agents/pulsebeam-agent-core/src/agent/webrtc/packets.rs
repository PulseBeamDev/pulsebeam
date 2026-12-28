use super::*;
use crate::{
    OpaquePublication, OpaqueSubscription, ResourceResult, TrackResourceError,
    ffi::{ErrorCode, ErrorInfo},
};
use pulsebeam_core::rtp_wire::{
    ChannelPacket,
    channel::{ChannelMessage, RtpDirection, projected_payload_budget},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PacketIntent {
    Publish(OpaquePublication),
    Subscribe(OpaqueSubscription),
}

impl PacketIntent {
    pub(crate) fn apply(&self, desired: &mut DesiredState) {
        match self {
            Self::Publish(publication) => desired.opaque_publications.push(publication.clone()),
            Self::Subscribe(subscription) => {
                desired.opaque_subscriptions.push(subscription.clone());
            }
        }
    }

    fn resource(&self) -> Resource {
        match self {
            Self::Publish(publication) => Resource::Publication {
                kind: state::TrackKind::Data,
                track_id: publication.label.clone(),
            },
            Self::Subscribe(subscription) => Resource::ByteReception(subscription.source.clone()),
        }
    }
}

/// One encoded payload. The installed sender supplies all transport coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
pub struct PacketPayload {
    pub payload: Vec<u8>,
    pub timestamp: u32,
    pub marker: bool,
    pub descriptor: Option<Vec<u8>>,
    pub capture_time: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
pub enum PacketEvent {
    Ready {
        publication_id: String,
        clock_rate: u32,
        packet_bytes: u16,
        require_descriptor: bool,
        require_capture_time: bool,
        refreshable: bool,
    },
    Primary {
        position: u64,
        arrival_micros: u64,
        packet: PacketPayload,
    },
    Refresh,
    SenderReport {
        seconds: u32,
        fraction: u32,
        timestamp: u32,
    },
    ReceiverReport {
        highest_sequence: u32,
        cumulative_lost: i32,
        fraction_lost: u8,
        jitter: u32,
    },
    Bye,
    /// The host accepted or refused this write, not a delivery receipt.
    Write {
        accepted: bool,
    },
}

pub(crate) struct PacketHandle {
    pub(crate) intent: PacketIntent,
    resource: Resource,
    port: Option<Port>,
}

struct Port {
    channel: rtp::Channel,
    facts: state::DataTrack,
    publication: String,
    direction: RtpDirection,
    high: Option<u64>,
    pending: Option<Write>,
    ready: Option<u16>,
    events: VecDeque<PacketEvent>,
}

enum Write {
    Prepared(Vec<u8>),
    Submitted(OperationId),
}

impl PacketHandle {
    fn installed<'s>(
        &self,
        session: &'s WebRtcSession,
    ) -> Option<(rtp::Channel, state::DataTrack, &'s str)> {
        let id = *session.payload_resources.get(&self.resource)?;
        let physical = session.payloads.get(&id)?;
        let prepared = session.data_preparations.get(&id)?.as_ref().ok()?;
        let (channel, track) = match &self.intent {
            PacketIntent::Publish(publication) => {
                let live = session.state.eligible(&self.resource)?;
                let PayloadPlan::Publish { clock, options } = physical.plan else {
                    return None;
                };
                if clock != u32::from(publication.clock)
                    || options != publication.requirements.into()
                {
                    return None;
                }
                let track = live.track.as_ref()?;
                if track.kind
                    != Some(state::track::Kind::Data(
                        options.admit_channel(&physical.parameters).ok()?,
                    ))
                {
                    return None;
                }
                (
                    physical.prepared_publisher(session.generation, id, live, Some(prepared))?,
                    track,
                )
            }
            PacketIntent::Subscribe(subscription) => {
                let track = installed_data_source(&session.state, physical)?;
                if subscription.decode_target.is_some()
                    && !matches!(&track.kind,Some(state::track::Kind::Data(data)) if data.require_descriptor)
                {
                    return None;
                }
                (
                    rtp::Channel::prepare(id, session.generation, physical.parameters, prepared)?,
                    track,
                )
            }
        };
        let state::track::Kind::Data(facts) = track.kind.as_ref()? else {
            return None;
        };
        if facts.clock_rate != physical.parameters.clock_rate
            || facts
                .portable_bytes
                .is_none_or(|bytes| bytes > physical.parameters.packet_bytes)
        {
            return None;
        }
        Some((channel, *facts, &track.publication_id))
    }

    fn project(&mut self, session: Option<&WebRtcSession>) -> bool {
        let Some((channel, facts, publication)) =
            session.and_then(|session| self.installed(session))
        else {
            self.port = None;
            return false;
        };
        if self.port.as_ref().is_some_and(|port| {
            port.channel == channel && port.publication == publication && port.facts == facts
        }) {
            return false;
        }
        let Some(bytes) = facts.portable_bytes.and_then(state::channel_limit) else {
            self.port = None;
            return false;
        };
        self.port = Some(Port {
            channel,
            facts,
            publication: publication.to_owned(),
            direction: match self.intent {
                PacketIntent::Publish(_) => RtpDirection::Send,
                PacketIntent::Subscribe(_) => RtpDirection::Receive,
            },
            high: None,
            pending: None,
            ready: Some(bytes),
            events: VecDeque::new(),
        });
        true
    }
}

impl Port {
    fn read(&mut self) -> Option<PacketEvent> {
        if let Some(packet_bytes) = self.ready.take() {
            return Some(PacketEvent::Ready {
                publication_id: self.publication.clone(),
                clock_rate: self.facts.clock_rate,
                packet_bytes,
                require_descriptor: self.facts.require_descriptor,
                require_capture_time: self.facts.require_capture_time,
                refreshable: self.facts.refreshable,
            });
        }
        self.events.pop_front()
    }

    fn replaceable(&self) -> Option<usize> {
        self.events
            .iter()
            .position(|event| !matches!(event, PacketEvent::Write { .. }))
    }

    fn busy(&self) -> bool {
        self.pending.is_some()
            || (self.events.len() == crate::track::DATA_RECEIVE_CAPACITY
                && self.replaceable().is_none())
    }

    fn deliver(&mut self, event: PacketEvent) {
        // The single pending write owns a slot ahead of lossy receive events.
        if self.events.len() == crate::track::DATA_RECEIVE_CAPACITY {
            let Some(index) = self.replaceable() else {
                debug_assert!(!matches!(event, PacketEvent::Write { .. }));
                return;
            };
            self.events.remove(index);
        }
        self.events.push_back(event);
    }

    fn admit(&mut self, sequence: u16, packet: &PacketPayload) -> Result<(), ErrorCode> {
        if self.direction != RtpDirection::Send {
            return Err(ErrorCode::InvalidArgument);
        }
        if self.busy() {
            return Err(ErrorCode::CapacityExceeded);
        }
        let data = ChannelPacket {
            sequence,
            timestamp: packet.timestamp,
            marker: packet.marker,
            payload: &packet.payload,
            descriptor: packet.descriptor.as_deref(),
            capture_time: packet.capture_time.as_deref(),
        };
        let limit = self
            .facts
            .portable_bytes
            .and_then(state::channel_limit)
            .ok_or(ErrorCode::NotReady)?;
        if data.payload.is_empty()
            || (self.facts.require_descriptor && data.descriptor.is_none())
            || (self.facts.require_capture_time && data.capture_time.is_none())
            || (data.descriptor.is_some() && !self.facts.dependency_descriptor)
            || (data.capture_time.is_some() && !self.facts.capture_time)
            || projected_payload_budget(
                limit,
                data.descriptor.is_some(),
                data.capture_time.map(<[u8]>::len),
            )
            .is_none_or(|bytes| data.payload.len() > bytes)
        {
            return Err(ErrorCode::InvalidArgument);
        }
        let mut bytes = Vec::with_capacity(usize::from(limit));
        if !self.channel.wire.primary().write(data, &mut bytes) {
            return Err(ErrorCode::InvalidArgument);
        }
        self.pending = Some(Write::Prepared(bytes));
        Ok(())
    }

    fn receive(&mut self, now: Duration, message: ChannelMessage<'_>) -> bool {
        match message {
            ChannelMessage::Primary(packet) if self.direction == RtpDirection::Receive => {
                if packet.payload.is_empty()
                    || (self.facts.require_descriptor && packet.descriptor.is_none())
                    || (self.facts.require_capture_time && packet.capture_time.is_none())
                {
                    return false;
                }
                let position = match self.high {
                    None => u64::from(packet.sequence),
                    Some(high) => {
                        let Ok(position) =
                            pulsebeam_core::rtp_serial::extend_u16(packet.sequence, high)
                        else {
                            return false;
                        };
                        position
                    }
                };
                self.high = Some(self.high.map_or(position, |high| high.max(position)));
                self.deliver(PacketEvent::Primary {
                    position,
                    arrival_micros: u64::try_from(now.as_micros()).unwrap_or(u64::MAX),
                    packet: PacketPayload {
                        payload: packet.payload.to_vec(),
                        timestamp: packet.timestamp,
                        marker: packet.marker,
                        descriptor: packet.descriptor.map(<[u8]>::to_vec),
                        capture_time: packet.capture_time.map(<[u8]>::to_vec),
                    },
                });
            }
            ChannelMessage::Primary(_) => return false,
            ChannelMessage::Control(control) => {
                if let Some(sr) = control.sender {
                    self.deliver(PacketEvent::SenderReport {
                        seconds: sr.ntp_seconds(),
                        fraction: sr.ntp_fraction(),
                        timestamp: sr.rtp_timestamp(),
                    });
                }
                if let Some(rr) = control.receipt {
                    self.deliver(PacketEvent::ReceiverReport {
                        highest_sequence: rr.highest_sequence,
                        cumulative_lost: rr.cumulative_lost,
                        fraction_lost: rr.fraction_lost,
                        jitter: rr.jitter,
                    });
                }
                if control.refresh && self.facts.refreshable {
                    self.deliver(PacketEvent::Refresh);
                }
                if control.bye {
                    self.deliver(PacketEvent::Bye);
                }
            }
        }
        true
    }
}

impl Agent {
    pub(in crate::agent) fn open_packets(
        &mut self,
        intent: PacketIntent,
    ) -> Result<TrackOwner, AgentError> {
        if self.transport != Transport::Sdp {
            return Err(TrackResourceError::WrongKind.into());
        }
        let resource = intent.resource();
        if self
            .resources
            .packets
            .values()
            .any(|handle| handle.resource == resource)
        {
            return Err(TrackResourceError::AlreadyOwned.into());
        }
        if matches!(intent, PacketIntent::Publish(_))
            && self.resources.owned_publication_capacity_exceeded()
        {
            return Err(TrackResourceError::PublicationCapacityExceeded.into());
        }
        let mut candidate = self.desired.clone();
        intent.apply(&mut candidate);
        candidate.validate()?;
        let owner = self.resources.new_owner()?;
        self.resources.packets.insert(
            owner,
            PacketHandle {
                intent,
                resource,
                port: None,
            },
        );
        Ok(owner)
    }

    pub(in crate::agent) fn project_packet_ports(&mut self) {
        let session = self
            .active
            .as_ref()
            .and_then(Session::webrtc)
            .filter(|active| {
                self.closing.is_none() && !active.signaling_terminal && self.desired.connected
            });
        for (owner, handle) in &mut self.resources.packets {
            if handle.project(session) {
                self.notifications.push_back(Notification::DataReady {
                    owners: vec![owner.id()],
                });
            }
        }
    }

    pub(in crate::agent) fn read_packet(
        &mut self,
        owner: u64,
    ) -> Result<ResourceResult, AgentError> {
        let handle = self
            .resources
            .packets
            .get_mut(&TrackOwner(owner))
            .ok_or(TrackResourceError::Released)?;
        Ok(ResourceResult::Packet(
            handle.port.as_mut().and_then(Port::read),
        ))
    }

    pub(in crate::agent) fn submit_packet(
        &mut self,
        owner: u64,
        packet: PacketPayload,
    ) -> ResourceResult {
        let result = self
            .resources
            .packets
            .get_mut(&TrackOwner(owner))
            .ok_or(ErrorCode::Closed)
            .and_then(|handle| {
                let port = handle.port.as_mut().ok_or(ErrorCode::NotReady)?;
                let physical = self
                    .active
                    .as_ref()
                    .and_then(Session::webrtc)
                    .and_then(|session| session.payloads.get(&port.channel.id))
                    .ok_or(ErrorCode::NotReady)?;
                port.admit(physical.sequence, &packet)
            });
        match result {
            Ok(()) => ResourceResult::Updated,
            Err(reason) => ResourceResult::PacketRejected { packet, reason },
        }
    }

    pub(in crate::agent) fn request_packet_refresh(
        &mut self,
        owner: u64,
    ) -> Result<ResourceResult, AgentError> {
        let handle = self
            .resources
            .packets
            .get_mut(&TrackOwner(owner))
            .ok_or(TrackResourceError::Released)?;
        let port = handle
            .port
            .as_mut()
            .ok_or(TrackResourceError::NotConnected)?;
        if port.direction != RtpDirection::Receive || !port.facts.refreshable {
            return Err(TrackResourceError::WrongKind.into());
        }
        if port.busy() {
            return Err(AgentError::OperationFailed(ErrorInfo::new(
                ErrorCode::CapacityExceeded,
                "Channel busy",
            )));
        }
        let bytes = port
            .channel
            .wire
            .receiver_report("viewer", None, true)
            .ok_or(TrackResourceError::WrongKind)?;
        port.pending = Some(Write::Prepared(bytes));
        Ok(ResourceResult::Updated)
    }

    pub(in crate::agent) fn next_packet_effect(&mut self) -> Option<Effect> {
        let active = self
            .active
            .as_mut()
            .and_then(Session::webrtc_mut)
            .filter(|active| {
                self.closing.is_none() && !active.signaling_terminal && self.desired.connected
            })?;
        for handle in self.resources.packets.values_mut() {
            if !matches!(
                handle.port.as_ref().and_then(|port| port.pending.as_ref()),
                Some(Write::Prepared(_))
            ) {
                continue;
            }
            handle.project(Some(active));
            let Some(port) = handle.port.as_mut() else {
                continue;
            };
            let Some(Write::Prepared(bytes)) = port.pending.take() else {
                continue;
            };
            if port.direction == RtpDirection::Send {
                let physical = active.payloads.get_mut(&port.channel.id)?;
                physical.sequence = physical.sequence.wrapping_add(1);
            }
            let operation = self.ids.operation();
            port.pending = Some(Write::Submitted(operation));
            return Some(Effect::DataChannel(port.channel.send(operation, bytes)));
        }
        None
    }

    pub(in crate::agent) fn packet_completion(&mut self, event: &DataChannelEvent) {
        let (generation, id, operation, accepted) = match *event {
            DataChannelEvent::Sent {
                generation,
                channel,
                operation,
            } => (generation, channel, operation, true),
            DataChannelEvent::SendFailed {
                generation,
                channel,
                operation,
                ..
            } => (generation, channel, operation, false),
            _ => return,
        };
        for (owner, handle) in &mut self.resources.packets {
            if let Some(port) = &mut handle.port
                && port.channel.matches(generation, id)
                && matches!(port.pending,Some(Write::Submitted(pending)) if pending==operation)
            {
                port.pending = None;
                port.deliver(PacketEvent::Write { accepted });
                self.notifications.push_back(Notification::DataReady {
                    owners: vec![owner.id()],
                });
                return;
            }
        }
    }
}

pub(super) fn receive(
    resources: &mut crate::TrackResources,
    channel: ChannelId,
    now: Duration,
    message: ChannelMessage<'_>,
) -> Option<u64> {
    resources.packets.iter_mut().find_map(|(owner, handle)| {
        let port = handle.port.as_mut()?;
        (port.channel.id == channel && port.receive(now, message)).then_some(owner.id())
    })
}
