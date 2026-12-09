use bytes::Bytes;
use pulsebeam_core::{
    packet::RtpPacket,
    rtp_wire::{BareRtp, RTP_HEADER_BYTES},
};
use std::time::Instant;

use crate::{DataChannelId, DataChannelInstallation, DataMessage, RtcConnection, WriteError};

/// A primary RTP scope on one installed unordered, zero-retransmit channel.
/// It does not confer publication or subscription authority.
#[derive(Clone, Copy)]
pub struct RtpDataChannel {
    installation: DataChannelInstallation,
    wire: BareRtp,
}

impl RtpDataChannel {
    pub const fn installation(self) -> DataChannelInstallation {
        self.installation
    }
}

impl RtcConnection {
    pub fn bind_rtp_data_channel(
        &self,
        installation: DataChannelInstallation,
        wire: BareRtp,
    ) -> Option<RtpDataChannel> {
        self.supports_unordered_data(installation, wire.wire_budget())
            .then_some(RtpDataChannel { installation, wire })
    }

    /// Consume a primary packet from the current authenticated channel callback.
    /// SCTP filters stale channel generations before exposing the callback.
    pub fn read_rtp_data<'a>(
        &self,
        binding: RtpDataChannel,
        channel: DataChannelId,
        message: &'a DataMessage,
    ) -> Option<RtpPacket<'a>> {
        if channel != binding.installation.channel()
            || !self.supports_unordered_data(binding.installation, binding.wire.wire_budget())
        {
            return None;
        }
        let DataMessage::Binary(bytes) = message else {
            return None;
        };
        binding.wire.parse(bytes).ok()
    }

    /// Admit one RTP packet to SCTP on this exact installation. Success does
    /// not establish delivery or writer retirement.
    pub fn send_rtp_data(
        &mut self,
        at: Instant,
        binding: RtpDataChannel,
        sequence: u16,
        timestamp: u32,
        marker: bool,
        payload: &[u8],
    ) -> Result<(), WriteError> {
        if !self.supports_unordered_data(binding.installation, binding.wire.wire_budget()) {
            return Err(WriteError::InvalidState);
        }
        if payload.len() > binding.wire.payload_budget() {
            return Err(WriteError::MessageTooLarge);
        }
        let mut packet = Vec::with_capacity(RTP_HEADER_BYTES.saturating_add(payload.len()));
        if !binding
            .wire
            .write(sequence, timestamp, marker, payload, &mut packet)
        {
            return Err(WriteError::InvalidRtp);
        }
        self.send_installed_data(
            at,
            binding.installation,
            DataMessage::Binary(Bytes::from(packet)),
        )
        .map_err(|rejected| rejected.reason)
    }
}
