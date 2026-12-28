use super::*;
use crate::participant::policy::ReceiverRtpConfiguration;
use pulsebeam_rtc::{
    CompiledRtpBinding, CompiledRtpConfigurationPatch, MediaKind, RtpConfigurationError,
};

pub(super) struct RtpReceiver {
    pub(super) kind: MediaKind,
    pending: Option<CompiledRtpBinding>,
    require_exact_fid: bool,
    mid: Mid,
    rid: Option<crate::media::Rid>,
    ssrc: Ssrc,
    fid: Option<[u32; 2]>,
}

impl RtpReceiver {
    pub(super) fn new(configuration: ReceiverRtpConfiguration) -> Self {
        let fid = match configuration.binding.description().encodings.as_slice() {
            [encoding] if configuration.kind == MediaKind::Video && encoding.rid.is_none() => {
                encoding.repair.map(|repair| [encoding.primary, repair])
            }
            _ => None,
        };
        Self {
            kind: configuration.kind,
            pending: Some(configuration.binding),
            require_exact_fid: configuration.require_exact_fid,
            mid: configuration.mid,
            rid: configuration.rid,
            ssrc: configuration.primary,
            fid,
        }
    }

    pub(super) fn mid(&self) -> Mid {
        self.mid
    }

    pub(super) fn rid(&self) -> Option<crate::media::Rid> {
        self.rid
    }

    pub(super) fn ssrc(&self) -> Ssrc {
        self.ssrc
    }

    pub(super) fn fid(&self) -> Option<[u32; 2]> {
        self.fid
    }

    pub(super) fn install(
        &mut self,
        transport: &mut RtcDriver,
        bootstrap_mid: bool,
    ) -> Result<(), RtpConfigurationError> {
        let binding = self
            .pending
            .take()
            .ok_or(RtpConfigurationError::ConnectionState)?;
        // Only a newly prepared MID can use a pair absent from the answer.
        if bootstrap_mid {
            self.fid = self
                .fid
                .filter(|pair| transport.fabric_rtp_answer_fid(self.mid, pair[0]) == Some(*pair));
        }
        if self.require_exact_fid && self.fid.is_none() {
            return Err(RtpConfigurationError::Unsupported);
        }
        transport.update_compiled_rtp(CompiledRtpConfigurationPatch {
            outbound: vec![binding],
            ..Default::default()
        })
    }

    pub(super) fn set_active(
        &self,
        transport: &mut RtcDriver,
        active: bool,
    ) -> Result<(), RtpConfigurationError> {
        transport.set_rtp_encoding_active(u32::from(self.ssrc), active)
    }

    pub(super) fn remove(&self, transport: &mut RtcDriver) -> Result<(), RtpConfigurationError> {
        transport.update_compiled_rtp(CompiledRtpConfigurationPatch {
            remove_encodings: [u32::from(self.ssrc)].into_iter().collect(),
            ..Default::default()
        })
    }
}
