use super::*;
use crate::participant::policy::{ReceiverRtpConfiguration, VideoPolicy};
use pulsebeam_rtc::{
    CompiledRtpBinding, CompiledRtpConfigurationPatch, MediaKind, RtpConfigurationError,
};

pub(super) struct RtpReceiver {
    pub(super) video_options: Option<VideoPolicy>,
    pub(super) kind: MediaKind,
    pub(super) fabric_profile: Option<pulsebeam_core::fabric::Profile>,
    pending: Option<CompiledRtpBinding>,
    require_exact_fid: bool,
    mid: Mid,
    rid: Option<crate::media::Rid>,
    ssrc: Ssrc,
    fid: Option<[u32; 2]>,
    payload_type: Pt,
}

impl RtpReceiver {
    pub(super) fn new(configuration: ReceiverRtpConfiguration) -> Self {
        let codec = &configuration.binding.description().codec.parameters;
        let fabric_profile = crate::control::rtp::fabric_profile(codec)
            .filter(|profile| profile.is_video() == (configuration.kind == MediaKind::Video));
        let fid = match configuration.binding.description().encodings.as_slice() {
            [encoding] if encoding.rid.is_none() => {
                encoding.repair.map(|repair| [encoding.primary, repair])
            }
            _ => None,
        };
        Self {
            fabric_profile,
            video_options: configuration.video,
            kind: configuration.kind,
            pending: Some(configuration.binding),
            require_exact_fid: configuration.require_exact_fid,
            mid: configuration.mid,
            rid: configuration.rid,
            ssrc: configuration.primary,
            fid,
            payload_type: configuration.payload_type,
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

    pub(super) fn payload_type(&self) -> Pt {
        self.payload_type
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
        if self.require_exact_fid {
            let pair = self.fid.ok_or(RtpConfigurationError::Unsupported)?;
            // Only a newly prepared MID can use a pair absent from the answer.
            if bootstrap_mid && transport.fabric_rtp_answer_fid(self.mid, pair[0]) != Some(pair) {
                return Err(RtpConfigurationError::Unsupported);
            }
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
