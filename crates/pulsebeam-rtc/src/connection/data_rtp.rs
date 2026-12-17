use crate::{ChannelMessage, ChannelPacket, ChannelWire};
use bytes::Bytes;
use std::time::Instant;

use crate::{DataChannelInstallation, RtcConnection, RtpDirection, WriteError};

/// A primary RTP scope on one installed unordered, zero-retransmit channel.
/// It does not confer publication or subscription authority.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct RtpDataChannel {
    installation: DataChannelInstallation,
    wire: ChannelWire,
}

/// A single candidate picture, scoped to the exact open installation. Preparing
/// packets spends no association capacity and makes no submission visible.
pub struct RtpDataBatch {
    binding: RtpDataChannel,
    packets: Vec<Bytes>,
    bytes: usize,
}

impl RtpDataBatch {
    pub fn push(&mut self, packet: ChannelPacket<'_>) -> Result<(), WriteError> {
        if self.packets.len() == RtcConnection::MAX_RTP_ADMISSION_BATCH {
            return Err(WriteError::WouldBlock);
        }
        let bytes = self.binding.encode(packet)?;
        self.bytes = self
            .bytes
            .checked_add(bytes.len())
            .ok_or(WriteError::MessageTooLarge)?;
        self.packets.push(bytes);
        Ok(())
    }
}

impl RtpDataChannel {
    pub fn batch(self) -> RtpDataBatch {
        RtpDataBatch {
            binding: self,
            packets: Vec::new(),
            bytes: 0,
        }
    }

    fn encode(self, data: ChannelPacket<'_>) -> Result<Bytes, WriteError> {
        let bytes = self
            .wire
            .primary()
            .layout(data)
            .ok_or(WriteError::InvalidRtp)?
            .wire_bytes();
        if bytes > self.packet_budget() {
            return Err(WriteError::MessageTooLarge);
        }
        let mut packet = Vec::with_capacity(bytes);
        if !self.wire.primary().write(data, &mut packet) {
            return Err(WriteError::InvalidRtp);
        }
        Ok(Bytes::from(packet))
    }

    pub fn packet_budget(self) -> usize {
        self.wire.primary().wire_budget()
    }

    pub const fn installation(self) -> DataChannelInstallation {
        self.installation
    }
}

impl RtcConnection {
    pub fn bind_rtp_data_channel(
        &self,
        installation: DataChannelInstallation,
        wire: ChannelWire,
    ) -> Option<RtpDataChannel> {
        self.sctp
            .as_ref()
            .is_some_and(|sctp| {
                sctp.primary(installation)
                    .is_some_and(|(_, installed)| installed == wire)
            })
            .then_some(RtpDataChannel { installation, wire })
    }

    /// Consume RTP or a complete RTCP compound from an authenticated message for this exact installation.
    pub fn read_rtp_data<'a>(
        &self,
        binding: RtpDataChannel,
        installation: DataChannelInstallation,
        bytes: &'a [u8],
    ) -> Option<ChannelMessage<'a>> {
        if installation != binding.installation {
            return None;
        }
        let (direction, wire) = self.sctp.as_ref()?.primary(installation)?;
        if wire != binding.wire {
            return None;
        }
        wire.parse(direction.opposite(), bytes).ok()
    }

    /// Reserve a complete picture before submitting its first message. The
    /// exclusive borrow spans preflight and drain; grant revocation is external
    /// and must still be checked per message. On error the accepted prefix is
    /// irreversible, not a delivery receipt. Discard the suffix, never replay it.
    pub fn send_rtp_data_batch(
        &mut self,
        at: Instant,
        batch: RtpDataBatch,
        mut authorized: impl FnMut() -> bool,
    ) -> Result<(), (usize, WriteError)> {
        let result = self.try_send_rtp_data_batch(at, batch, &mut authorized);
        if matches!(result, Err((0, WriteError::WouldBlock)))
            && let Some(sctp) = self.sctp.as_mut()
        {
            sctp.await_batch_capacity();
        }
        result
    }

    fn try_send_rtp_data_batch(
        &mut self,
        at: Instant,
        batch: RtpDataBatch,
        authorized: &mut impl FnMut() -> bool,
    ) -> Result<(), (usize, WriteError)> {
        let binding = batch.binding;
        let Some(sctp) = self.sctp.as_ref() else {
            return Err((0, WriteError::InvalidState));
        };
        if batch.packets.is_empty()
            || sctp.primary(binding.installation) != Some((RtpDirection::Send, binding.wire))
        {
            return Err((0, WriteError::InvalidState));
        }
        if !sctp.can_buffer(batch.packets.len(), batch.bytes) {
            return Err((0, WriteError::WouldBlock));
        }
        for (accepted, packet) in batch.packets.into_iter().enumerate() {
            if !authorized() {
                return Err((accepted, WriteError::InvalidState));
            }
            self.send_installed_data(at, binding.installation, packet)
                .map_err(|rejected| (accepted, rejected.reason))?;
        }
        Ok(())
    }

    /// Admit one RTP packet to SCTP on this exact installation. Success does
    /// not establish delivery or writer retirement.
    pub fn send_rtp_data(
        &mut self,
        at: Instant,
        binding: RtpDataChannel,
        data: ChannelPacket<'_>,
    ) -> Result<(), WriteError> {
        if self
            .sctp
            .as_ref()
            .and_then(|sctp| sctp.primary(binding.installation))
            != Some((RtpDirection::Send, binding.wire))
        {
            return Err(WriteError::InvalidState);
        }
        let packet = binding.encode(data)?;
        self.send_installed_data(at, binding.installation, packet)
            .map_err(|rejected| rejected.reason)
    }
}
