use bytes::Bytes;
pub use pulsebeam_core::packet::RtpPacket as RtpDataPacket;
use pulsebeam_core::rtp_wire::{BareRtp, RTP_HEADER_BYTES};
use std::time::Instant;

use crate::{DataChannelInstallation, DataMessage, RtcConnection, RtpDirection, WriteError};

/// A primary RTP scope on one installed unordered, zero-retransmit channel.
/// It does not confer publication or subscription authority.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct RtpDataChannel {
    installation: DataChannelInstallation,
    wire: BareRtp,
}

impl RtpDataChannel {
    pub fn packet_budget(self) -> usize {
        self.wire.wire_budget()
    }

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
        self.sctp
            .as_ref()
            .is_some_and(|sctp| {
                sctp.primary(installation)
                    .is_some_and(|(_, installed)| installed == wire)
            })
            .then_some(RtpDataChannel { installation, wire })
    }

    /// Consume a primary packet from an authenticated message for this exact installation.
    pub fn read_rtp_data<'a>(
        &self,
        binding: RtpDataChannel,
        installation: DataChannelInstallation,
        message: &'a DataMessage,
    ) -> Option<RtpDataPacket<'a>> {
        if installation != binding.installation
            || self.sctp.as_ref()?.primary(installation)
                != Some((RtpDirection::Receive, binding.wire))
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
        if self
            .sctp
            .as_ref()
            .and_then(|sctp| sctp.primary(binding.installation))
            != Some((RtpDirection::Send, binding.wire))
        {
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
