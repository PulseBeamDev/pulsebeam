//! One unidirectional RTP stream and its bidirectional compound RTCP lane.
use super::{ChannelPacket, PrimaryRtp};
use crate::{
    packet::{PacketError, RtcpCompound},
    rtcp::{self, ReportBlock, SenderReport},
};

/// An output can attach a full DD structure even when this packet only used a template ID.
/// Both channel metadata fields use RFC 8285 two-byte elements, independent of UDP IDs.
pub fn projected_payload_budget(
    packet_bytes: u16,
    descriptor: bool,
    capture_time: Option<usize>,
) -> Option<usize> {
    if capture_time.is_some_and(|len| !matches!(len, 8 | 16)) {
        return None;
    }
    let extensions = descriptor
        .then_some((1, crate::dd::MAX_DD_LEN))
        .into_iter()
        .chain(capture_time.map(|len| (2, len)));
    let header = super::PacketLayout::new(0, extensions, super::RtpExtensionForm::TwoByte)?;
    usize::from(packet_bytes).checked_sub(header.wire_bytes())
}

/// Primary direction relative to one end of the association.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RtpDirection {
    Send,
    Receive,
}

impl RtpDirection {
    pub const fn opposite(self) -> Self {
        match self {
            Self::Send => Self::Receive,
            Self::Receive => Self::Send,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChannelWire {
    primary: PrimaryRtp,
    receiver: u32,
    pli: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelMessage<'a> {
    Primary(ChannelPacket<'a>),
    Control(Control<'a>),
}

/// Only the facts permitted on this channel, after validating the entire compound.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Control<'a> {
    pub cname: &'a str,
    pub sender: Option<SenderReport<'a>>,
    pub receipt: Option<ReportBlock>,
    pub refresh: bool,
    pub bye: bool,
}

impl ChannelWire {
    pub fn new(primary: PrimaryRtp, receiver: u32, pli: bool) -> Option<Self> {
        (receiver != 0 && receiver != primary.ssrc).then_some(Self {
            primary,
            receiver,
            pli,
        })
    }

    pub const fn primary(self) -> PrimaryRtp {
        self.primary
    }

    /// `from` is the primary direction at the end that wrote the message.
    pub fn parse(
        self,
        from: RtpDirection,
        bytes: &[u8],
    ) -> Result<ChannelMessage<'_>, PacketError> {
        if bytes.len() > self.primary.wire_budget() {
            return Err(PacketError::InvalidLength);
        }
        match bytes.get(1) {
            Some(192..=223) => self.control(from, bytes).map(ChannelMessage::Control),
            Some(_) if from == RtpDirection::Send => self
                .primary
                .parse(bytes)
                .map(ChannelMessage::Primary)
                .map_err(|_| PacketError::InvalidValue),
            _ => Err(PacketError::InvalidValue),
        }
    }

    fn control(self, from: RtpDirection, bytes: &[u8]) -> Result<Control<'_>, PacketError> {
        let sender = match from {
            RtpDirection::Send => self.primary.ssrc,
            RtpDirection::Receive => self.receiver,
        };
        let mut result = Control {
            cname: "",
            sender: None,
            receipt: None,
            refresh: false,
            bye: false,
        };
        for (index, packet) in RtcpCompound::parse(bytes)?.enumerate() {
            let packet = packet?;
            if result.bye || (index == 0 && !matches!(packet.packet_type(), 200 | 201)) {
                return Err(PacketError::InvalidValue);
            }
            match packet.packet_type() {
                200 if from == RtpDirection::Send
                    && result.sender.is_none()
                    && packet.count() == 0 =>
                {
                    if packet.sender_ssrc()? != sender {
                        return Err(PacketError::InvalidValue);
                    }
                    result.sender = packet.sender_report()?;
                }
                201 if packet.count() <= 1 && packet.sender_ssrc()? == sender => {
                    let rr = packet.receiver_report()?.ok_or(PacketError::InvalidValue)?;
                    if let Some(block) = rr.reports().next() {
                        if from != RtpDirection::Receive
                            || block.ssrc != self.primary.ssrc
                            || result.receipt.is_some()
                        {
                            return Err(PacketError::InvalidValue);
                        }
                        result.receipt = Some(block);
                    }
                }
                202 => {
                    let sdes = packet.sdes()?.ok_or(PacketError::InvalidValue)?;
                    for chunk in sdes.chunks() {
                        if chunk.ssrc() != sender {
                            return Err(PacketError::InvalidValue);
                        }
                        for item in chunk.items().filter(|item| item.kind() == 1) {
                            if !result.cname.is_empty() || item.value().is_empty() {
                                return Err(PacketError::InvalidValue);
                            }
                            result.cname = std::str::from_utf8(item.value())
                                .map_err(|_| PacketError::InvalidValue)?;
                        }
                    }
                }
                203 => {
                    let bye = packet.bye()?.ok_or(PacketError::InvalidValue)?;
                    if !bye.ssrcs().eq([sender]) {
                        return Err(PacketError::InvalidValue);
                    }
                    result.bye = true;
                }
                205 | 206 if packet.sender_ssrc()? == sender => {
                    if let Some(rtcp::FeedbackPacket::Pli(pli)) = packet.feedback()? {
                        if from != RtpDirection::Receive || pli.media_ssrc() != self.primary.ssrc {
                            return Err(PacketError::InvalidValue);
                        }
                        result.refresh = self.pli;
                    }
                }
                _ => return Err(PacketError::InvalidValue),
            }
        }
        if result.cname.is_empty() {
            return Err(PacketError::InvalidValue);
        }
        Ok(result)
    }

    /// A report and optional refresh share one full compound and one SCTP message.
    pub fn receiver_report(
        self,
        cname: &str,
        receipt: Option<ReportBlock>,
        refresh: bool,
    ) -> Option<Vec<u8>> {
        if (refresh && !self.pli) || receipt.is_some_and(|block| block.ssrc != self.primary.ssrc) {
            return None;
        }
        let mut packet = if let Some(block) = receipt {
            block.receiver_report(self.receiver)
        } else {
            let mut rr = vec![0x80, 201, 0, 1];
            rr.extend_from_slice(&self.receiver.to_be_bytes());
            rr
        };
        rtcp::append_cname(&mut packet, self.receiver, cname.as_bytes())?;
        if refresh {
            packet.extend_from_slice(&rtcp::pli(self.receiver, self.primary.ssrc));
        }
        (packet.len() <= self.primary.wire_budget()).then_some(packet)
    }
}
