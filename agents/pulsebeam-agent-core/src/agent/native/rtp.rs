use super::*;
use crate::{
    PreparedDataChannel,
    message::{self, SendRefused, Step},
};

#[derive(Clone, Copy)]
pub(in crate::agent) struct Channel {
    id: ChannelId,
    generation: Generation,
    binding: state::SctpDataV1Parameters,
    stream: message::ByteStream,
}

impl Channel {
    pub(super) fn prepare(
        id: ChannelId,
        generation: Generation,
        binding: state::SctpDataV1Parameters,
        prepared: &PreparedDataChannel,
    ) -> Option<Self> {
        let scope = binding.rtp_scope()?;
        if prepared.validate().is_err()
            || !prepared.negotiated
            || prepared.ordered
            || prepared.reliability != DataChannelReliability::MaxRetransmits(0)
            || Some(u32::from(prepared.stream_id)) != binding.stream_id
        {
            return None;
        }
        let stream =
            message::ByteStream::new(scope.ssrc.get(), scope.payload_type, scope.plaintext_bytes)?;
        Some(Self {
            id,
            generation,
            binding,
            stream,
        })
    }

    pub(super) fn matches_binding(
        self,
        generation: Generation,
        binding: state::SctpDataV1Parameters,
    ) -> bool {
        self.generation == generation && self.binding == binding
    }

    fn matches(self, generation: Generation, id: ChannelId) -> bool {
        self.generation == generation && self.id == id
    }

    fn send(self, operation: OperationId, payload: Vec<u8>) -> DataChannelEffect {
        DataChannelEffect::Send {
            operation,
            generation: self.generation,
            channel: self.id,
            binary: true,
            payload,
        }
    }
}

const RECORD_LIFETIME: Duration = Duration::from_secs(2);

pub(in crate::agent) fn reject_metadata(requested: bool) -> Result<(), AgentError> {
    if requested {
        return Err(AgentError::OperationFailed(crate::ffi::ErrorInfo::new(
            crate::ffi::ErrorCode::Unsupported,
            "Browser RTP byte records do not support capture or fragment metadata",
        )));
    }
    Ok(())
}

pub(in crate::agent) fn has_metadata(options: &crate::ffi::DataSendOptions) -> bool {
    options.captured_at.is_some() || options.fragment_descriptors.is_some()
}

pub(in crate::agent) struct Sender {
    pub(super) channel: Channel,
    sender: message::Sender,
    sequence: u16,
    pending: Option<OperationId>,
}

impl Sender {
    pub(super) fn new(channel: Channel) -> Self {
        Self {
            channel,
            sender: message::Sender::default(),
            sequence: 0,
            pending: None,
        }
    }

    pub(in crate::agent) fn enqueue(
        &mut self,
        bytes: Vec<u8>,
        now: Duration,
    ) -> Result<(), SendRefused> {
        if self.pending.is_some() {
            return Err(SendRefused::Busy);
        }
        self.sender
            .enqueue(bytes, now, now.saturating_add(RECORD_LIFETIME))
    }

    pub(in crate::agent) fn deadline(&self) -> Option<Duration> {
        self.sender.deadline()
    }

    pub(in crate::agent) fn next_effect(
        &mut self,
        operation: OperationId,
        now: Duration,
    ) -> Option<DataChannelEffect> {
        if self.pending.is_some() {
            return None;
        }
        let bytes = self
            .sender
            .next_packet(now, self.channel.stream, &mut self.sequence)?;
        self.pending = Some(operation);
        Some(self.channel.send(operation, bytes))
    }

    pub(in crate::agent) fn settle(&mut self, event: &DataChannelEvent, now: Duration) {
        let (operation, generation, channel, sent) = match *event {
            DataChannelEvent::Sent {
                operation,
                generation,
                channel,
            } => (operation, generation, channel, true),
            DataChannelEvent::SendFailed {
                operation,
                generation,
                channel,
                ..
            } => (operation, generation, channel, false),
            _ => return,
        };
        if self.pending == Some(operation) && self.channel.matches(generation, channel) {
            self.pending = None;
            self.expire(now, !sent);
        }
    }

    pub(super) fn expire(&mut self, now: Duration, discard: bool) {
        if discard {
            self.sender.discard();
        } else {
            self.sender.expire(now);
        }
    }
}

pub(super) fn receiver(
    channel: Channel,
    registration: &crate::TopicChannel,
) -> Option<message::Receiver> {
    let crate::TopicChannel::Subscriber(subscriber) = registration else {
        return None;
    };
    Some(message::Receiver::new(
        channel.stream,
        subscriber.mode,
        crate::jitter::Limits::for_rtp(Duration::from_millis(60), 64, 128, 128 * 1024)?,
        RECORD_LIFETIME,
    ))
}

pub(super) fn drain(
    receiver: &mut message::Receiver,
    subscriber: &crate::TopicSubscriber,
    publication: &str,
    now: Duration,
    mut deliver: impl FnMut(crate::DataEvent),
) {
    use crate::{
        DataEvent,
        ffi::{ErrorCode, ErrorInfo},
    };
    while let Ok(step) = receiver.poll(now) {
        let assembly = match step {
            Step::Pending => break,
            Step::Failed => {
                deliver(DataEvent::SourceFailed {
                    participant_id: subscriber.participant_id.clone(),
                    track_id: subscriber.topic.clone(),
                    publication_id: publication.into(),
                    delivery: subscriber.mode.into(),
                    error: ErrorInfo::new(ErrorCode::ContinuityLost, "Reliable message was lost"),
                });
                break;
            }
            Step::Progress(assembly) => assembly,
        };
        if let Some(gap) = assembly.gap {
            deliver(DataEvent::Gap {
                participant_id: subscriber.participant_id.clone(),
                publication_id: publication.into(),
                from: *gap.start(),
                to: gap.end().saturating_add(1),
            });
        }
        if let Some(record) = assembly.record {
            deliver(DataEvent::Message {
                participant_id: subscriber.participant_id.clone(),
                track_id: subscriber.topic.clone(),
                publication_id: publication.into(),
                delivery: subscriber.mode.into(),
                sequence: record.sequence,
                data: record.bytes,
                captured_at: None,
                fragment_descriptors: None,
            });
        }
    }
}
