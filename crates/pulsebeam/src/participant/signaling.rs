use pulsebeam_rtc::DataChannelConfig;

use crate::media::ChannelId;

pub(crate) fn web_resource_config() -> Option<DataChannelConfig> {
    use pulsebeam_core::rtp_wire::resource::SCTP_RESOURCE_CHANNEL;

    Some(DataChannelConfig {
        id: ChannelId::from_value(SCTP_RESOURCE_CHANNEL),
        framing: pulsebeam_rtc::DataChannelFraming::Resource(pulsebeam_rtc::SctpResourceRtp::new(
            pulsebeam_rtc::ResourceSender::Client,
            pulsebeam_proto::state::datagram::MAX_CONTROL_BYTES,
        )?),
    })
}
