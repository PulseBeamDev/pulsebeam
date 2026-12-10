use super::*;
use crate::{
    PreparedDataChannel,
    rtp_data::{self, SendRefused, Step},
};

#[derive(Clone, Copy)]
pub(in crate::agent) struct Channel {
    id: ChannelId,
    generation: Generation,
    binding: state::SctpDataV1Parameters,
    stream: rtp_data::ByteStream,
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
            rtp_data::ByteStream::new(scope.ssrc.get(), scope.payload_type, scope.plaintext_bytes)?;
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
    sender: rtp_data::Sender,
    pending: Option<OperationId>,
}

impl Sender {
    pub(super) fn new(channel: Channel) -> Self {
        Self {
            channel,
            sender: rtp_data::Sender::new(channel.stream, 0),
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
        let bytes = self.sender.next_packet(now)?;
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

pub(in crate::agent) struct Receiver {
    receiver: Option<rtp_data::Receiver>,
    // Established by the first complete record or a proven offset-zero prefix.
    next_record: Option<u64>,
}

impl Receiver {
    pub(super) fn new(channel: Channel) -> Option<Self> {
        Some(Self {
            receiver: Some(
                rtp_data::Receiver::new(
                    channel.stream,
                    Duration::from_millis(60),
                    64,
                    128,
                    128 * 1024,
                )?
                .with_assembly_lifetime(RECORD_LIFETIME),
            ),
            next_record: None,
        })
    }

    pub(in crate::agent) fn deadline(&self) -> Option<Duration> {
        self.receiver.as_ref()?.deadline()
    }

    pub(super) fn push(&mut self, mode: crate::TopicMode, now: Duration, packet: &[u8]) {
        if let Some(receiver) = &mut self.receiver {
            let _ = if mode == crate::TopicMode::Latest {
                receiver.push_latest(now, now, packet)
            } else {
                receiver.push(now, now, packet)
            };
        }
    }

    pub(super) fn drain(
        &mut self,
        subscriber: &crate::TopicSubscriber,
        publication: &str,
        now: Duration,
        mut deliver: impl FnMut(crate::DataEvent),
    ) {
        use crate::{
            DataEvent, TopicMode,
            ffi::{ErrorCode, ErrorInfo},
        };
        let Some(receiver) = &mut self.receiver else {
            return;
        };
        while let Ok(step) = receiver.poll(now) {
            let (discontinuous, record, expired) = match step {
                Step::Pending => break,
                Step::Packet(assembly) => (assembly.discontinuity, assembly.record, None),
                Step::Gap(_) => (true, None, None),
                Step::RecordExpired(sequence) => (true, None, Some(sequence)),
            };
            let partial = receiver.partial_sequence();
            let observed = record.as_ref().map(|record| record.sequence).or(partial);
            let skipped =
                matches!((self.next_record, observed), (Some(from), Some(to)) if from < to);
            if subscriber.mode == TopicMode::Ordered
                && self.next_record.is_some()
                && (discontinuous || skipped)
            {
                self.receiver = None;
                deliver(DataEvent::SourceFailed {
                    participant_id: subscriber.participant_id.clone(),
                    track_id: subscriber.topic.clone(),
                    publication_id: publication.into(),
                    delivery: subscriber.mode.into(),
                    error: ErrorInfo::new(
                        ErrorCode::ContinuityLost,
                        "Reliable RTP byte record was lost",
                    ),
                });
                break;
            }
            let end = record
                .as_ref()
                .map(|record| record.sequence)
                .or_else(|| expired.and_then(|sequence| sequence.checked_add(1)));
            if subscriber.mode == TopicMode::Lossy
                && let (Some(from), Some(to)) = (self.next_record, end)
                && from < to
            {
                deliver(DataEvent::Gap {
                    participant_id: subscriber.participant_id.clone(),
                    publication_id: publication.into(),
                    from,
                    to,
                });
            }
            if let Some(record) = record {
                self.next_record = record.sequence.checked_add(1);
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
            } else if let Some(end) = end {
                self.next_record = Some(end);
            } else if self.next_record.is_none() {
                self.next_record = partial;
            }
        }
    }
}
