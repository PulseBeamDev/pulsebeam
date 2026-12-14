use crate::{ChannelMessage, ChannelPacket, ChannelWire};
use bytes::Bytes;
use std::time::Instant;

use crate::{DataChannelInstallation, DataMessage, RtcConnection, RtpDirection, WriteError};

/// A primary RTP scope on one installed unordered, zero-retransmit channel.
/// It does not confer publication or subscription authority.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct RtpDataChannel {
    installation: DataChannelInstallation,
    wire: ChannelWire,
}

impl RtpDataChannel {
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
        message: &'a DataMessage,
    ) -> Option<ChannelMessage<'a>> {
        if installation != binding.installation {
            return None;
        }
        let (direction, wire) = self.sctp.as_ref()?.primary(installation)?;
        let DataMessage::Binary(bytes) = message else {
            return None;
        };
        if wire != binding.wire {
            return None;
        }
        wire.parse(direction.opposite(), bytes).ok()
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
        let bytes = binding
            .wire
            .primary()
            .layout(data)
            .ok_or(WriteError::InvalidRtp)?
            .wire_bytes();
        if bytes > binding.packet_budget() {
            return Err(WriteError::MessageTooLarge);
        }
        let mut packet = Vec::with_capacity(bytes);
        if !binding.wire.primary().write(data, &mut packet) {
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
