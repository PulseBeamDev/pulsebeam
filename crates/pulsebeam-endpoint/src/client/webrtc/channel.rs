use super::super::DisconnectReason;
use pulsebeam_core::rtp_wire::resource::{ResourceSender, SctpResourceRtp};
use pulsebeam_rtc::{DataChannelConfig, DataChannelInstallation, DataChannelInstallationState};

#[derive(Default)]
pub(in crate::client) struct ResourceChannel {
    active: Option<DataChannelInstallation>,
    sequence: u16,
}
impl ResourceChannel {
    pub(in crate::client) fn active(&self) -> Option<DataChannelInstallation> {
        self.active
    }
    pub(in crate::client) fn open(
        &mut self,
        pending: &mut Option<DataChannelInstallation>,
        installation: DataChannelInstallation,
        config: DataChannelConfig,
        state: impl FnOnce() -> Option<DataChannelInstallationState>,
    ) -> Result<bool, DisconnectReason> {
        if *pending != Some(installation) {
            return Ok(self.active == Some(installation));
        }
        if !matches!(state(), Some(DataChannelInstallationState::Open { .. }))
            || super::web_resource_config() != Some(config)
        {
            return Err(DisconnectReason::SignalingInput);
        }
        self.active = pending.take();
        Ok(true)
    }
    pub(in crate::client) fn frame(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        self.active?;
        let sequence = self.sequence;
        self.sequence = sequence.wrapping_add(1);
        SctpResourceRtp::new(
            ResourceSender::Edge,
            pulsebeam_proto::state::datagram::MAX_CONTROL_BYTES,
        )?
        .packet(sequence, 0, payload)
    }
}
pub fn payload(message: &[u8]) -> Option<&[u8]> {
    SctpResourceRtp::new(
        ResourceSender::Client,
        pulsebeam_proto::state::datagram::MAX_CONTROL_BYTES,
    )?
    .payload(message)
}
