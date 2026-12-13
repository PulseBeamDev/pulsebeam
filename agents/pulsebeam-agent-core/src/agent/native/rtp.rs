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
// A channel completion can mean only local buffering. Limit each burst to
// one small drain turn, even when every host operation settles immediately.
const BURST_PACKETS: u8 = 8;
const BURST_INTERVAL: Duration = Duration::from_millis(1);

pub(in crate::agent) struct Sender {
    pub(super) channel: Channel,
    sender: message::Sender,
    sequence: u16,
    pending: Option<OperationId>,
    remaining: u8,
    refill: Duration,
}

impl Sender {
    pub(super) fn new(channel: Channel) -> Self {
        Self {
            channel,
            sender: message::Sender::default(),
            sequence: 0,
            pending: None,
            remaining: 0,
            refill: Duration::ZERO,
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

    fn paced(&self, now: Duration) -> bool {
        self.remaining == 0 && now < self.refill
    }

    pub(in crate::agent) fn deadline(&self, now: Duration) -> Option<Duration> {
        let expiry = self.sender.deadline()?;
        Some(if self.pending.is_none() && self.paced(now) {
            expiry.min(self.refill)
        } else {
            expiry
        })
    }

    pub(in crate::agent) fn next_effect(
        &mut self,
        ids: &mut IdGenerator,
        now: Duration,
    ) -> Option<DataChannelEffect> {
        if self.pending.is_some() || self.paced(now) {
            return None;
        }
        let bytes = self
            .sender
            .next_packet(now, self.channel.stream, &mut self.sequence)?;
        if now >= self.refill {
            self.remaining = BURST_PACKETS;
            self.refill = now.saturating_add(BURST_INTERVAL);
        }
        self.remaining = self.remaining.saturating_sub(1);
        let operation = ids.operation();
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
                    delivery: subscriber.mode,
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
            deliver(DataEvent::message(
                subscriber,
                publication,
                record.sequence,
                record.bytes,
            ));
        }
    }
}
