use pulsebeam_rtc::{DataChannelConfig, DataChannelPriority, DataReliability};

use crate::media::ChannelId;

pub(crate) fn web_resource_config() -> Option<DataChannelConfig> {
    use pulsebeam_core::rtp_wire::resource::{SCTP_RESOURCE_CHANNEL, SCTP_RESOURCE_LABEL};

    Some(DataChannelConfig {
        id: Some(ChannelId::from_value(SCTP_RESOURCE_CHANNEL)),
        label: SCTP_RESOURCE_LABEL.into(),
        framing: pulsebeam_rtc::DataChannelFraming::Resource(pulsebeam_rtc::SctpResourceRtp::new(
            pulsebeam_rtc::ResourceSender::Client,
            pulsebeam_proto::state::datagram::MAX_CONTROL_BYTES,
        )?),
        protocol: "".into(),
        ordered: false,
        reliability: DataReliability::MaxRetransmits(0),
        priority: DataChannelPriority::LOW,
        negotiated: true,
    })
}

pub(super) fn matches_resource_channel(
    expected: &DataChannelConfig,
    actual: DataChannelConfig,
) -> bool {
    // Priority affects scheduling, not the identity or framing of the channel.
    *expected
        == DataChannelConfig {
            priority: expected.priority,
            ..actual
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_channel_requires_the_negotiated_framing_but_not_priority() {
        let expected = web_resource_config().unwrap();
        let other = ChannelId::from_value(0);
        assert!(matches_resource_channel(
            &expected,
            DataChannelConfig {
                priority: DataChannelPriority::HIGH,
                ..expected.clone()
            }
        ));
        for invalid in [
            DataChannelConfig {
                id: Some(other),
                ..expected.clone()
            },
            DataChannelConfig {
                id: None,
                ..expected.clone()
            },
            DataChannelConfig {
                negotiated: false,
                ..expected.clone()
            },
            DataChannelConfig {
                ordered: true,
                ..expected.clone()
            },
            DataChannelConfig {
                reliability: DataReliability::Reliable,
                ..expected.clone()
            },
            DataChannelConfig {
                label: "unrelated".into(),
                ..expected.clone()
            },
            DataChannelConfig {
                protocol: "other".into(),
                ..expected.clone()
            },
            DataChannelConfig {
                framing: pulsebeam_rtc::DataChannelFraming::Messages,
                ..expected.clone()
            },
        ] {
            assert!(!matches_resource_channel(&expected, invalid));
        }
    }
}
