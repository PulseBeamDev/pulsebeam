mod bootstrap;
mod congestion;
mod connection;
mod egress;
mod event_buffer;
mod id;
mod ingress;
mod io;
mod negotiation;
mod receive_feedback;
mod receive_stream;
mod rtcp;
mod rtp;
mod rtp_config;
mod scheduler;
mod sctp;
mod sent_history;
mod session;
pub use egress::{PreparedRtp, RepairMiss};
pub use rtp_config::{
    CompiledRtpBinding, CompiledRtpConfiguration, CompiledRtpConfigurationPatch, MID_EXTENSION,
    REPAIRED_RID_EXTENSION, RID_EXTENSION, RtcpParameters, RtpBinding, RtpBindingCompiler,
    RtpCapabilities, RtpCodec, RtpCodecCapability, RtpCodecParameters, RtpConfiguration,
    RtpConfigurationError, RtpConfigurationLimits, RtpConfigurationPatch, RtpEncoding,
    RtpExtensionMapping, TWCC_EXTENSION,
};
mod time;
mod transport;

use pulsebeam_core::packet;

#[cfg(all(test, feature = "interop"))]
extern crate self as pulsebeam_rtc;
#[cfg(test)]
mod feedback_trace;
#[cfg(all(test, feature = "interop"))]
mod network_tests;
#[cfg(all(test, feature = "interop"))]
#[path = "../tests/support/mod.rs"]
mod test_support;

pub use bootstrap::{
    CONTROL_MID, UdpRtpBootstrap, UdpRtpControl, UdpRtpControlStream, UdpRtpParameters, UdpRtpRole,
};
pub use connection::{
    AcceptedConnection, IndependentVideoConfig, IndependentVideoPolicy, IndependentVideoSender,
    IndependentVideoSource, RtcConnection, RtpDataBatch, RtpDataChannel, VideoAdmission,
    VideoInputError,
};
pub use id::{DataChannelId, SenderId};
pub use io::{
    AcceptError, AuthenticatedPath, CloseReason, ConnectionState, ConnectionStats,
    ConnectionWarning, DataChannelEvent, EcnCodepoint, EncodingInfo, EncodingRetireReason,
    EncodingStats, Event, NetworkInput, NetworkProtocol, Output, PictureRequest, ReceiveError,
    ReceiverReport, RejectedData, RejectedRtp, RtpPayloadInfo, SenderStats, StatsSnapshot,
    Transmit, TransmitKind, TransmitTarget, WriteError,
};
pub use negotiation::ValidatedOffer;
pub use packet::RtpPacket as ParsedRtpPacket;
pub use pulsebeam_core::rtp_wire::{
    ChannelPacket, PrimaryRtp,
    channel::{ChannelMessage, ChannelWire, RtpDirection},
    resource::{ResourceSender, SctpResourceRtp},
};
pub use pulsebeam_transport::dtls_srtp::init_ice_entropy;
pub use rtp::{
    AuthenticatedRtp, BoundedRtp, MediaScope, RtpClockAnchor, RtpEgressProgress, RtpExtension,
    RtpExtensionForm, RtpHeader, RtpPacket, RtpPayload, RtpReceiveBinding, RtpReceiveCodec,
    RtpReceiveExtension, RtpReceiveFeedback, RtpWrite, SenderReport, SenderReportTime,
};
pub use sctp::{DataChannelInstallation, DataChannelInstallationState};
pub use session::{
    CodecInfo, CodecProfile, ConnectionConfig, ConnectionLimits, DataChannelConfig,
    DataChannelFraming, InboundMediaInfo, LocalCandidate, LocalIceCredentials, MediaDirection,
    MediaKind, MediaPayloadBitrate, MediaSectionKind, OfferedMediaSection, PacketFeedbackKind,
    PlayoutDelay, PlayoutDelayError, RtpExtensionInfo, RtpTemplate, SdpAnswer, SdpOffer,
    SenderInfo, SessionInfo,
};
pub use time::ConnectionEntropy;
