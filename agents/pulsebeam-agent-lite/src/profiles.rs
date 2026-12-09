use pulsebeam_proto::{
    native_lite::{
        Direction, DirectionCapabilities, DirectionalCapabilities, ExtensionForm, InvalidProfile,
        PayloadFormat, ProfileTable, RtpProfile,
    },
    state::{self as wire, validation::formats_equivalent},
};
use pulsebeam_rtc::{
    MediaKind, PacketFeedbackKind, RtcpParameters, RtpBinding, RtpCapabilities, RtpCodec,
    RtpCodecCapability, RtpCodecParameters, RtpEncoding, RtpExtensionMapping,
};

/// The exact templates selected by HTTPS, checked against the client offer.
pub struct NegotiatedProfiles(ProfileTable);

impl NegotiatedProfiles {
    pub(super) fn check(
        table: ProfileTable,
        offered: &DirectionalCapabilities,
    ) -> Result<Self, InvalidProfile> {
        offered.validate()?;
        if table
            .iter()
            .any(|profile| !was_offered(profile, offered.get(profile.direction)))
        {
            return Err(InvalidProfile);
        }
        Ok(Self(table))
    }

    pub const fn table(&self) -> &ProfileTable {
        &self.0
    }

    pub(super) fn capabilities(&self) -> Result<RtpCapabilities, InvalidProfile> {
        let mut caps = RtpCapabilities {
            codecs: Vec::new(),
            extensions: Default::default(),
            feedback: PacketFeedbackKind::Rfc8888,
            limits: Default::default(),
        };
        for profile in self.0.iter() {
            let (_, codec) = codec(profile)?;
            caps.codecs.push(RtpCodecCapability {
                repair: codec.repair_payload_type.is_some(),
                parameters: codec.parameters,
            });
            caps.extensions.extend(
                profile
                    .header_extensions
                    .iter()
                    .map(|item| item.uri.clone()),
            );
        }
        Ok(caps)
    }

    pub fn binding(
        &self,
        direction: Direction,
        id: u32,
        instance: &wire::LiteRtpInstance,
    ) -> Result<RtpBinding, InvalidProfile> {
        let profile = self.0.get(id, direction).ok_or(InvalidProfile)?;
        let (kind, codec) = codec(profile)?;
        if codec.repair_payload_type.is_some() != instance.repair.is_some() {
            return Err(InvalidProfile);
        }
        Ok(RtpBinding {
            mid: instance.mid.clone(),
            kind,
            codec,
            encodings: vec![RtpEncoding {
                primary: instance.primary,
                repair: instance.repair,
                rid: None,
                active: true,
            }],
            rtcp: RtcpParameters {
                cname: instance.cname.clone(),
                reduced_size: profile.rtcp_mode == wire::RtcpMode::ReducedSize,
            },
            extensions: profile
                .header_extensions
                .iter()
                .map(|item| {
                    Ok(RtpExtensionMapping {
                        id: u8::try_from(item.id).map_err(|_| InvalidProfile)?,
                        uri: item.uri.clone(),
                    })
                })
                .collect::<Result<_, InvalidProfile>>()?,
            extmap_allow_mixed: Some(profile.extension_form == ExtensionForm::Mixed),
        })
    }
}

fn was_offered(profile: &RtpProfile, offer: &DirectionCapabilities) -> bool {
    let repair = profile.rtx_payload_type.is_some();
    let feedback_fits =
        |feedback: &[String]| profile.feedback.iter().all(|item| feedback.contains(item));
    offer.extension_forms.contains(&profile.extension_form)
        && offer
            .rtp
            .rtcp_modes
            .iter()
            .any(|item| item == profile.rtcp_mode.as_str())
        && profile
            .header_extensions
            .iter()
            .all(|item| offer.rtp.header_extensions.contains(&item.uri))
        && match &profile.format {
            PayloadFormat::Media { codec } => offer.rtp.codecs.iter().any(|offered| {
                offered
                    .format
                    .as_ref()
                    .is_some_and(|format| formats_equivalent(codec, format))
                    && (!repair || offered.rtx_supported)
                    && feedback_fits(&offered.feedback)
            }),
            PayloadFormat::ByteRecord { clock_rate } => {
                offer.byte_record.as_ref().is_some_and(|offered| {
                    offered.clock_rate == *clock_rate
                        && *clock_rate == RtpCodecParameters::byte_record(false).clock_rate
                        && (!repair || offered.rtx_supported)
                        && feedback_fits(&offered.feedback)
                })
            }
        }
}

fn codec(profile: &RtpProfile) -> Result<(MediaKind, RtpCodec), InvalidProfile> {
    let (kind, parameters) = match &profile.format {
        PayloadFormat::Media { codec } => {
            let format = wire::sdp::codec_parameters(codec).map_err(|_| InvalidProfile)?;
            let kind = if codec.mime_type.starts_with("audio/") {
                MediaKind::Audio
            } else {
                MediaKind::Video
            };
            (
                kind,
                RtpCodecParameters {
                    name: format.name,
                    clock_rate: format.clock_rate,
                    channels: format.channels,
                    fmtp: format.fmtp,
                    feedback: profile.feedback.iter().cloned().collect(),
                },
            )
        }
        PayloadFormat::ByteRecord { .. } => {
            let parameters = RtpCodecParameters::byte_record(profile.rtx_payload_type.is_some());
            if parameters.feedback.len() != profile.feedback.len()
                || !profile
                    .feedback
                    .iter()
                    .all(|item| parameters.feedback.contains(item))
            {
                return Err(InvalidProfile);
            }
            (MediaKind::Data, parameters)
        }
    };
    Ok((
        kind,
        RtpCodec {
            payload_type: profile.payload_type,
            repair_payload_type: profile.rtx_payload_type,
            parameters,
        },
    ))
}
