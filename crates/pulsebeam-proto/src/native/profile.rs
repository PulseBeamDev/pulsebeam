use std::{
    collections::{BTreeMap, btree_map::Entry},
    fmt,
    num::{NonZeroU16, NonZeroU64, NonZeroUsize},
};

use serde::{Deserialize, Deserializer, Serialize};

use crate::state::{
    CodecFormat, RtcpFeedback, RtcpMode, RtpCapabilities, RtpCodecCapability,
    RtpHeaderExtensionParameters, RtpHeaderExtensionType, sdp, validation,
};

pub const MAX_RTP_PROFILES: usize = 64;
pub const CCFB: &str = "ack ccfb";
pub(super) const MID_URI: &str = RtpHeaderExtensionType::RtpHeaderExtensionMid.as_str();

const TWCC_URIS: [&str; 2] = [
    RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01.as_str(),
    "http://www.webrtc.org/experiments/rtp-hdrext/transport-wide-cc-01",
];

/// Wire direction is relative to the Native client, never the local RTC instance.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    ClientToEdge,
    EdgeToClient,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionForm {
    OneByte,
    TwoByte,
    Mixed,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DirectionalCapabilities {
    pub client_to_edge: DirectionCapabilities,
    pub edge_to_client: DirectionCapabilities,
}

impl DirectionalCapabilities {
    pub const fn get(&self, direction: Direction) -> &DirectionCapabilities {
        match direction {
            Direction::ClientToEdge => &self.client_to_edge,
            Direction::EdgeToClient => &self.edge_to_client,
        }
    }

    pub fn validate(&self) -> Result<(), InvalidProfile> {
        self.client_to_edge.validate()?;
        self.edge_to_client.validate()
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DirectionCapabilities {
    /// Codec capabilities are for media. RTCP modes and extension URIs also
    /// apply to opaque payloads in this direction.
    pub rtp: RtpCapabilities,
    pub extension_forms: Vec<ExtensionForm>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub opaque: Vec<OpaqueCapability>,
}

impl DirectionCapabilities {
    pub fn validate(&self) -> Result<(), InvalidProfile> {
        validation::validate_capabilities(&self.rtp).map_err(|_| InvalidProfile)?;
        if self.extension_forms.len() > 3
            || !unique(&self.extension_forms)
            || self.opaque.len() > 2
            || matches!(self.opaque.as_slice(), [a, b] if a.clock_rate == b.clock_rate)
            || self
                .opaque
                .iter()
                .any(|data| !bounded_feedback(&data.feedback))
        {
            return Err(InvalidProfile);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "u32", into = "u32")]
pub enum OpaqueClock {
    Khz48,
    #[default]
    Khz90,
}

impl From<OpaqueClock> for u32 {
    fn from(clock: OpaqueClock) -> Self {
        match clock {
            OpaqueClock::Khz48 => 48_000,
            OpaqueClock::Khz90 => 90_000,
        }
    }
}
impl TryFrom<u32> for OpaqueClock {
    type Error = InvalidProfile;
    fn try_from(rate: u32) -> Result<Self, Self::Error> {
        match rate {
            48_000 => Ok(Self::Khz48),
            90_000 => Ok(Self::Khz90),
            _ => Err(InvalidProfile),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OpaqueService {
    #[default]
    Normal,
    LowDelay,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OpaqueForwarding {
    #[default]
    Whole,
    Described,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OpaqueRequirements {
    /// Bound the projected RTP message when subscribing across carriers. None keeps the native UDP ceiling.
    pub portable_bytes: Option<NonZeroU16>,
    pub service: OpaqueService,
    pub forwarding: OpaqueForwarding,
    pub capture_time: bool,
    pub refreshable: bool,
}

/// The encoding's directional packet facts, independent of application labels and grants.
pub struct OpaqueProfile<'a> {
    pub rtp: &'a RtpProfile,
    pub clock: OpaqueClock,
    pub packet_bytes: NonZeroUsize,
}

impl OpaqueProfile<'_> {
    pub fn permits(&self, requirements: OpaqueRequirements, service: OpaqueService) -> bool {
        crate::state::OpaqueOptions::from(requirements)
            .admit(
                self.clock,
                &self.rtp.header_extensions,
                &self.rtp.feedback,
                service,
            )
            .is_ok()
    }
}

impl From<OpaqueRequirements> for crate::state::OpaqueOptions {
    fn from(request: OpaqueRequirements) -> Self {
        Self {
            portable_bytes: request.portable_bytes.map(|size| size.get().into()),
            low_delay: request.service == OpaqueService::LowDelay,
            require_descriptor: request.forwarding == OpaqueForwarding::Described,
            require_capture_time: request.capture_time,
            refreshable: request.refreshable,
            topic_delivery: None,
        }
    }
}

impl crate::state::OpaqueOptions {
    pub fn admit_channel(
        self,
        binding: &crate::state::SctpRtpParameters,
    ) -> Result<crate::state::DataTrack, InvalidProfile> {
        let bytes = u32::from(binding.rtp_scope().ok_or(InvalidProfile)?.plaintext_bytes);
        let clock = binding.clock_rate.try_into().map_err(|_| InvalidProfile)?;
        let mut facts =
            self.admit_capabilities(clock, true, true, true, OpaqueService::LowDelay)?;
        facts.portable_bytes = Some(self.portable_bytes.unwrap_or(bytes).min(bytes));
        Ok(facts)
    }

    pub fn admit(
        self,
        clock: OpaqueClock,
        mappings: &[RtpHeaderExtensionParameters],
        feedback: &[String],
        service: OpaqueService,
    ) -> Result<crate::state::DataTrack, InvalidProfile> {
        let mapped =
            |kind: RtpHeaderExtensionType| mappings.iter().any(|ext| ext.uri == kind.as_str());
        let dependency_descriptor =
            mapped(RtpHeaderExtensionType::RtpHeaderExtensionWebRtcDependencyDescriptor);
        let capture_time = mapped(RtpHeaderExtensionType::RtpHeaderExtensionAbsoluteCaptureTime);
        self.admit_capabilities(
            clock,
            dependency_descriptor,
            capture_time,
            feedback
                .iter()
                .any(|item| item == RtcpFeedback::NackPli.as_str()),
            service,
        )
    }

    fn admit_capabilities(
        self,
        clock: OpaqueClock,
        dependency_descriptor: bool,
        capture_time: bool,
        pli: bool,
        service: OpaqueService,
    ) -> Result<crate::state::DataTrack, InvalidProfile> {
        if !self.valid()
            || self.topic_delivery.is_some() && clock != OpaqueClock::Khz90
            || self.low_delay && service != OpaqueService::LowDelay
            || self.require_descriptor && !dependency_descriptor
            || self.require_capture_time && !capture_time
            || self.refreshable && !pli
        {
            return Err(InvalidProfile);
        }
        Ok(crate::state::DataTrack {
            clock_rate: clock.into(),
            low_delay: self.low_delay,
            dependency_descriptor,
            capture_time,
            require_descriptor: self.require_descriptor,
            require_capture_time: self.require_capture_time,
            refreshable: self.refreshable,
            topic_delivery: self.topic_delivery,
            portable_bytes: self.portable_bytes,
        })
    }
}

/// Packet capabilities for one timebase, independent of topic semantics.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OpaqueCapability {
    pub clock_rate: OpaqueClock,
    pub feedback: Vec<String>,
    pub rtx_supported: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PayloadFormat {
    Media { codec: CodecFormat },
    Opaque { clock_rate: OpaqueClock },
}

/// Exact RTP/RTCP facts for one reusable slot template. This carries no MID,
/// SSRC, CNAME, or permission to send or receive.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RtpProfile {
    pub id: u32,
    pub direction: Direction,
    pub format: PayloadFormat,
    pub payload_type: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtx_payload_type: Option<u8>,
    #[serde(with = "extension_maps")]
    pub header_extensions: Vec<RtpHeaderExtensionParameters>,
    pub extension_form: ExtensionForm,
    #[serde(with = "RtcpModeJson")]
    pub rtcp_mode: RtcpMode,
    pub feedback: Vec<String>,
}

impl RtpProfile {
    pub fn opaque(
        &self,
        carrier: ResourceCarrier,
        packet_bytes: NonZeroUsize,
    ) -> Result<OpaqueProfile<'_>, InvalidProfile> {
        let PayloadFormat::Opaque { clock_rate } = self.format else {
            return Err(InvalidProfile);
        };
        self.validate_for(carrier)?;
        Self::validate_opaque_budget(carrier, packet_bytes)?;
        Ok(OpaqueProfile {
            rtp: self,
            clock: clock_rate,
            packet_bytes,
        })
    }

    fn validate_opaque_budget(
        carrier: ResourceCarrier,
        packet_bytes: NonZeroUsize,
    ) -> Result<(), InvalidProfile> {
        let ceiling = match carrier {
            ResourceCarrier::Native => 1216,
            ResourceCarrier::Web => usize::from(crate::data_endpoint::SCTP_RTP_PLAINTEXT_BYTES),
        };
        if !(13..=ceiling).contains(&packet_bytes.get()) {
            return Err(InvalidProfile);
        }
        Ok(())
    }

    pub fn sctp_opaque(id: u32, direction: Direction, clock_rate: OpaqueClock) -> Self {
        use RtpHeaderExtensionType::{
            RtpHeaderExtensionAbsoluteCaptureTime as Act,
            RtpHeaderExtensionWebRtcDependencyDescriptor as Dd,
        };
        Self {
            id,
            direction,
            format: PayloadFormat::Opaque { clock_rate },
            payload_type: crate::data_endpoint::SCTP_RTP_PAYLOAD_TYPE,
            rtx_payload_type: None,
            header_extensions: vec![
                RtpHeaderExtensionParameters {
                    id: crate::data_endpoint::SCTP_DD_ID.into(),
                    uri: Dd.as_str().into(),
                },
                RtpHeaderExtensionParameters {
                    id: crate::data_endpoint::SCTP_ACT_ID.into(),
                    uri: Act.as_str().into(),
                },
            ],
            extension_form: ExtensionForm::TwoByte,
            rtcp_mode: RtcpMode::Compound,
            feedback: vec![RtcpFeedback::NackPli.as_str().into()],
        }
    }

    /// Each negotiated channel owns its own RTP namespace, outside SDP.
    pub fn sctp_templates(after: usize) -> Result<Vec<Self>, InvalidProfile> {
        let mut profiles = Vec::with_capacity(4);
        for clock in [OpaqueClock::Khz90, OpaqueClock::Khz48] {
            for direction in [Direction::ClientToEdge, Direction::EdgeToClient] {
                let id = after
                    .checked_add(profiles.len())
                    .filter(|&i| i < MAX_RTP_PROFILES)
                    .ok_or(InvalidProfile)?;
                let id = u32::try_from(id.saturating_add(1)).map_err(|_| InvalidProfile)?;
                profiles.push(Self::sctp_opaque(id, direction, clock));
            }
        }
        Ok(profiles)
    }

    pub fn same_envelope(&self, other: &Self) -> bool {
        self.direction == other.direction
            && self.format == other.format
            && self.payload_type == other.payload_type
            && self.rtx_payload_type == other.rtx_payload_type
            && self.header_extensions.len() == other.header_extensions.len()
            && self
                .header_extensions
                .iter()
                .all(|ext| other.header_extensions.contains(ext))
            && self.extension_form == other.extension_form
            && self.rtcp_mode == other.rtcp_mode
            && self.feedback.len() == other.feedback.len()
            && self
                .feedback
                .iter()
                .all(|item| other.feedback.contains(item))
    }

    pub fn from_applied_media(
        id: u32,
        direction: Direction,
        carrier: ResourceCarrier,
        extension_form: ExtensionForm,
        applied: &crate::state::RtpParameters,
    ) -> Result<Self, InvalidProfile> {
        let codec = applied.codec.as_ref().ok_or(InvalidProfile)?;
        let rtcp = applied.rtcp.as_ref().ok_or(InvalidProfile)?;
        if applied.extmap_allow_mixed.unwrap_or(false) != (extension_form == ExtensionForm::Mixed) {
            return Err(InvalidProfile);
        }
        let mut format = codec.media_format().ok_or(InvalidProfile)?.clone();
        format
            .parameters
            .sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let profile = Self {
            id,
            direction,
            format: PayloadFormat::Media { codec: format },
            payload_type: u8::try_from(codec.payload_type.ok_or(InvalidProfile)?)
                .map_err(|_| InvalidProfile)?,
            rtx_payload_type: codec
                .rtx_payload_type
                .map(u8::try_from)
                .transpose()
                .map_err(|_| InvalidProfile)?,
            header_extensions: applied.header_extensions.clone(),
            extension_form,
            rtcp_mode: if rtcp.reduced_size {
                RtcpMode::ReducedSize
            } else {
                RtcpMode::Compound
            },
            feedback: codec.feedback.clone(),
        };
        profile.validate_for(carrier)?;
        Ok(profile)
    }

    pub fn attach_web_media(
        &self,
        instance: &crate::state::WebRtpInstance,
    ) -> Result<crate::state::RtpParameters, InvalidProfile> {
        use crate::state::{
            RtcpParameters, RtpCodecParameters, RtpEncodingParameters, RtpParameters, TrackKind,
        };

        self.validate_for(ResourceCarrier::Web)?;
        let PayloadFormat::Media { codec } = &self.format else {
            return Err(InvalidProfile);
        };
        if !(1..=4).contains(&instance.encodings.len())
            || instance
                .encodings
                .iter()
                .any(|e| e.primary == 0 || e.repair == Some(0))
        {
            return Err(InvalidProfile);
        }
        let kind = if validation::validate_format(codec).map_err(|_| InvalidProfile)? {
            TrackKind::Audio
        } else {
            TrackKind::Video
        };
        let parameters = RtpParameters {
            mid: instance.mid.clone(),
            codec: Some(RtpCodecParameters {
                payload_type: Some(u32::from(self.payload_type)),
                rtx_payload_type: self.rtx_payload_type.map(u32::from),
                feedback: self.feedback.clone(),
                format: Some(codec.clone().into()),
            }),
            header_extensions: self.header_extensions.clone(),
            encodings: instance
                .encodings
                .iter()
                .map(|encoding| RtpEncodingParameters {
                    ssrc: Some(encoding.primary),
                    rtx_ssrc: encoding.repair,
                    rid: encoding.rid.clone().unwrap_or_default(),
                    scalability_mode: encoding.scalability_mode.clone(),
                    require_descriptor: false,
                })
                .collect(),
            rtcp: Some(RtcpParameters {
                cname: instance.cname.clone(),
                reduced_size: self.rtcp_mode == RtcpMode::ReducedSize,
            }),
            extmap_allow_mixed: Some(self.extension_form == ExtensionForm::Mixed),
        };
        validation::validate_rtp(&parameters, kind, self.direction == Direction::ClientToEdge)
            .map_err(|_| InvalidProfile)?;
        Ok(parameters)
    }

    pub fn validate(&self) -> Result<(), InvalidProfile> {
        self.validate_for(ResourceCarrier::Native)
    }

    fn validate_for(&self, carrier: ResourceCarrier) -> Result<(), InvalidProfile> {
        let data = matches!(self.format, PayloadFormat::Opaque { .. });
        if carrier == ResourceCarrier::Web
            && let PayloadFormat::Opaque { clock_rate } = self.format
        {
            return (self.id != 0
                && Self::sctp_opaque(self.id, self.direction, clock_rate).same_envelope(self))
            .then_some(())
            .ok_or(InvalidProfile);
        }
        let video = match &self.format {
            PayloadFormat::Media { codec } => {
                !validation::validate_format(codec).map_err(|_| InvalidProfile)?
            }
            PayloadFormat::Opaque { .. } => {
                if self
                    .feedback
                    .iter()
                    .any(|f| f == RtcpFeedback::Nack.as_str())
                    != self.rtx_payload_type.is_some()
                {
                    return Err(InvalidProfile);
                }
                false
            }
        };
        let valid_pt = |pt: u8| match carrier {
            ResourceCarrier::Native => super::ControlBinding::MEDIA_TYPES.contains(&pt),
            ResourceCarrier::Web => validation::mux_payload_type(pt.into()),
        };
        if self.id == 0
            || !valid_pt(self.payload_type)
            || self
                .rtx_payload_type
                .is_some_and(|pt| !valid_pt(pt) || pt == self.payload_type)
            || !matches!(self.rtcp_mode, RtcpMode::Compound | RtcpMode::ReducedSize)
            || !bounded_feedback(&self.feedback)
            || carrier == ResourceCarrier::Native && !self.feedback.iter().any(|f| f == CCFB)
            || self
                .feedback
                .iter()
                .any(|f| match (carrier, data, f.as_str()) {
                    (ResourceCarrier::Web, _, _) => sdp::feedback_name(f).is_err(),
                    (ResourceCarrier::Native, _, CCFB) => false,
                    (ResourceCarrier::Native, _, name) => match RtcpFeedback::try_from(name) {
                        Ok(RtcpFeedback::Nack) => false,
                        Ok(RtcpFeedback::NackPli | RtcpFeedback::CcmFir) => !video && !data,
                        _ => true,
                    },
                })
        {
            return Err(InvalidProfile);
        }
        let webrtc_media = carrier == ResourceCarrier::Web && !data;
        self.validate_extensions(webrtc_media, carrier == ResourceCarrier::Native)
    }

    fn validate_extensions(&self, webrtc_media: bool, native: bool) -> Result<(), InvalidProfile> {
        if self.header_extensions.len() > 16 {
            return Err(InvalidProfile);
        }
        let mut maps = ExtensionNamespace::default();
        for extension in &self.header_extensions {
            if !(1..=255).contains(&extension.id)
                || (self.extension_form == ExtensionForm::OneByte && extension.id > 14)
                || sdp::extension_uri(&extension.uri).is_err()
                || !webrtc_media && TWCC_URIS.contains(&extension.uri.as_str())
                || matches!(self.format, PayloadFormat::Opaque { .. })
                    && !validation::opaque_extension(&extension.uri)
                || maps.by_id.contains_key(&extension.id)
                || maps.by_uri.contains_key(extension.uri.as_str())
            {
                return Err(InvalidProfile);
            }
            maps.insert(extension.id, &extension.uri)?;
        }
        if native && !maps.by_uri.contains_key(MID_URI) {
            return Err(InvalidProfile);
        }
        Ok(())
    }

    pub fn accepts_native_instance(&self, instance: &crate::state::NativeRtpInstance) -> bool {
        self.rtx_payload_type.is_some() == instance.repair.is_some()
            && (!instance.require_descriptor
                || self.direction == Direction::ClientToEdge
                    && matches!(&self.format, PayloadFormat::Media { codec } if matches!(validation::validate_format(codec), Ok(false)))
                    && self.header_extensions.iter().any(|ext| {
                        ext.uri
                            == RtpHeaderExtensionType::RtpHeaderExtensionWebRtcDependencyDescriptor
                                .as_str()
                    }))
    }

    /// Format-scoped constraints for the media RTC adapter; attach live binding
    /// facts and apply the RTC owner's limits and supported-codec checks there.
    pub fn media_capability(&self) -> Option<RtpCodecCapability> {
        let PayloadFormat::Media { codec } = &self.format else {
            return None;
        };
        Some(RtpCodecCapability {
            format: Some(codec.clone()),
            feedback: self.feedback.clone(),
            rtx_supported: self.rtx_payload_type.is_some(),
            scalability_modes: Vec::new(),
        })
    }
}

/// Validated, immutable table, serialized as an array sorted by profile ID.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(transparent)]
pub struct ProfileTable(Vec<RtpProfile>);

impl ProfileTable {
    pub fn new(profiles: Vec<RtpProfile>) -> Result<Self, InvalidProfile> {
        Self::for_carrier(profiles, ResourceCarrier::Native)
    }

    fn for_carrier(
        mut profiles: Vec<RtpProfile>,
        carrier: ResourceCarrier,
    ) -> Result<Self, InvalidProfile> {
        if profiles.len() > MAX_RTP_PROFILES {
            return Err(InvalidProfile);
        }
        profiles.sort_unstable_by_key(|profile| profile.id);
        if profiles
            .windows(2)
            .any(|pair| matches!(pair, [a, b] if a.id == b.id))
        {
            return Err(InvalidProfile);
        }
        let mut channels = Vec::new();
        let mut client_to_edge = Namespace::default();
        let mut edge_to_client = Namespace::default();
        for profile in &profiles {
            profile.validate_for(carrier)?;
            if carrier == ResourceCarrier::Web
                && let PayloadFormat::Opaque { clock_rate } = profile.format
            {
                let key = (profile.direction, clock_rate);
                if channels.contains(&key) {
                    return Err(InvalidProfile);
                }
                channels.push(key);
                continue;
            }
            let namespace = match profile.direction {
                Direction::ClientToEdge => &mut client_to_edge,
                Direction::EdgeToClient => &mut edge_to_client,
            };
            namespace.insert(profile)?;
        }
        Ok(Self(profiles))
    }

    pub fn get(&self, id: u32, direction: Direction) -> Option<&RtpProfile> {
        let index = self
            .0
            .binary_search_by_key(&id, |profile| profile.id)
            .ok()?;
        self.0
            .get(index)
            .filter(|profile| profile.direction == direction)
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &RtpProfile> {
        self.0.iter()
    }

    pub fn for_direction(&self, direction: Direction) -> impl Iterator<Item = &RtpProfile> {
        self.iter()
            .filter(move |profile| profile.direction == direction)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResourceCarrier {
    Native,
    Web,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebResourceBootstrap {
    pub generation: NonZeroU64,
    pub media_packet_bytes: NonZeroU16,
    pub sctp_packet_bytes: NonZeroU16,
    pub profiles: Vec<RtpProfile>,
}

impl WebResourceBootstrap {
    pub fn select_media(
        &self,
        direction: Direction,
        parameters: &crate::state::RtpParameters,
    ) -> Result<&RtpProfile, InvalidProfile> {
        let form = if parameters.extmap_allow_mixed == Some(true) {
            ExtensionForm::Mixed
        } else if parameters.header_extensions.iter().any(|ext| ext.id > 14) {
            ExtensionForm::TwoByte
        } else {
            ExtensionForm::OneByte
        };
        let applied =
            RtpProfile::from_applied_media(1, direction, ResourceCarrier::Web, form, parameters)?;
        self.profiles
            .iter()
            .find(|profile| profile.same_envelope(&applied))
            .ok_or(InvalidProfile)
    }

    pub fn select_sctp(
        &self,
        direction: Direction,
        clock: OpaqueClock,
    ) -> Result<&RtpProfile, InvalidProfile> {
        let expected = RtpProfile::sctp_opaque(1, direction, clock);
        self.profiles
            .iter()
            .find(|profile| expected.same_envelope(profile))
            .ok_or(InvalidProfile)
    }

    pub fn applied_profiles(&self) -> Result<AppliedProfiles, InvalidProfile> {
        if self.media_packet_bytes.get() <= 12 || self.profiles.len() > MAX_RTP_PROFILES {
            return Err(InvalidProfile);
        }
        let budget = NonZeroUsize::from(self.media_packet_bytes);
        let byte_budget = NonZeroUsize::from(self.sctp_packet_bytes);
        AppliedProfiles::new(
            ResourceCarrier::Web,
            self.profiles
                .iter()
                .cloned()
                .map(|profile| {
                    let budget = if matches!(profile.format, PayloadFormat::Opaque { .. }) {
                        byte_budget
                    } else {
                        budget
                    };
                    (profile, budget)
                })
                .collect(),
        )
    }
}

/// Immutable templates from this connection's applied bootstrap, with the
/// plaintext packet budgets after carrier protection and framing overhead.
/// The bootstrap compiler supplies the applied profiles, not capabilities.
pub struct AppliedProfiles {
    carrier: ResourceCarrier,
    table: ProfileTable,
    budgets: BTreeMap<u32, NonZeroUsize>,
}

impl AppliedProfiles {
    pub fn carrier(&self) -> ResourceCarrier {
        self.carrier
    }

    pub fn new(
        carrier: ResourceCarrier,
        templates: Vec<(RtpProfile, NonZeroUsize)>,
    ) -> Result<Self, InvalidProfile> {
        for (profile, budget) in &templates {
            if matches!(profile.format, PayloadFormat::Opaque { .. }) {
                RtpProfile::validate_opaque_budget(carrier, *budget)?;
            }
        }
        let (profiles, budgets): (Vec<_>, BTreeMap<_, _>) = templates
            .into_iter()
            .map(|(profile, budget)| {
                let id = profile.id;
                (profile, (id, budget))
            })
            .unzip();
        Ok(Self {
            carrier,
            table: ProfileTable::for_carrier(profiles, carrier)?,
            budgets,
        })
    }

    pub fn resolve(
        &self,
        request: &crate::state::ResourceRequest,
    ) -> Result<(&RtpProfile, NonZeroUsize), InvalidProfile> {
        use crate::state::{
            control_intent::Action, resource_request::Attachment, resource_settings::Receive,
        };

        if !crate::state::datagram::valid_resource_request(request) {
            return Err(InvalidProfile);
        }
        let action = request
            .intent
            .as_ref()
            .and_then(|intent| intent.action.as_ref())
            .ok_or(InvalidProfile)?;
        let (profile, receive, data_publication) = match action {
            Action::Publication(value) => (
                self.table.get(value.profile_id, Direction::ClientToEdge),
                None,
                Some(value.opaque.is_some()),
            ),
            Action::Subscription(value) => (
                self.table.get(value.profile_id, Direction::EdgeToClient),
                value
                    .settings
                    .as_ref()
                    .and_then(|settings| settings.receive.as_ref()),
                None,
            ),
            Action::Retire(_) | Action::Selector(_) => return Err(InvalidProfile),
        };
        let profile = profile.ok_or(InvalidProfile)?;
        let is_data = match &profile.format {
            PayloadFormat::Opaque { .. } if matches!(receive, None | Some(Receive::Video(_))) => {
                true
            }
            PayloadFormat::Media { codec } => {
                let audio = validation::validate_format(codec).map_err(|_| InvalidProfile)?;
                if data_publication.is_none()
                    && !matches!(
                        (audio, receive),
                        (true, Some(Receive::Audio(_))) | (false, Some(Receive::Video(_)))
                    )
                {
                    return Err(InvalidProfile);
                }
                false
            }
            _ => return Err(InvalidProfile),
        };
        if let Action::Publication(value) = action
            && let Some(options) = value.opaque
            && let PayloadFormat::Opaque { clock_rate } = profile.format
        {
            options.admit(
                clock_rate,
                &profile.header_extensions,
                &profile.feedback,
                match self.carrier {
                    ResourceCarrier::Native => OpaqueService::LowDelay,
                    ResourceCarrier::Web => OpaqueService::Normal,
                },
            )?;
        }
        let repair = profile.rtx_payload_type.is_some();
        let attachment_matches = match (self.carrier, &request.attachment) {
            (_, None) => true,
            (ResourceCarrier::Native, Some(Attachment::Native(instance))) => {
                profile.accepts_native_instance(instance)
            }
            (ResourceCarrier::Web, Some(Attachment::Sctp(_))) => is_data,
            (ResourceCarrier::Web, Some(Attachment::Web(instance))) if !is_data => instance
                .encodings
                .iter()
                .all(|encoding| encoding.repair.is_some() == repair),
            _ => false,
        };
        if !attachment_matches || data_publication.is_some_and(|data| data != is_data) {
            return Err(InvalidProfile);
        }
        let budget = self
            .budgets
            .get(&profile.id)
            .copied()
            .ok_or(InvalidProfile)?;
        Ok((profile, budget))
    }
}

impl<'de> Deserialize<'de> for ProfileTable {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(Vec::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidProfile;

impl fmt::Display for InvalidProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid Native RTP capability or profile")
    }
}

impl std::error::Error for InvalidProfile {}

#[derive(Default)]
struct Namespace<'a> {
    payloads: BTreeMap<u8, (&'a PayloadFormat, Option<u8>)>,
    extensions: ExtensionNamespace<'a>,
}

impl<'a> Namespace<'a> {
    fn insert(&mut self, profile: &'a RtpProfile) -> Result<(), InvalidProfile> {
        for (pt, repair_of) in [
            (Some(profile.payload_type), None),
            (profile.rtx_payload_type, Some(profile.payload_type)),
        ] {
            if let Some(pt) = pt {
                consistent(&mut self.payloads, pt, (&profile.format, repair_of))?;
            }
        }
        for extension in &profile.header_extensions {
            self.extensions.insert(extension.id, &extension.uri)?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct ExtensionNamespace<'a> {
    by_id: BTreeMap<u32, &'a str>,
    by_uri: BTreeMap<&'a str, u32>,
}

impl<'a> ExtensionNamespace<'a> {
    fn insert(&mut self, id: u32, uri: &'a str) -> Result<(), InvalidProfile> {
        consistent(&mut self.by_id, id, uri)?;
        consistent(&mut self.by_uri, uri, id)
    }
}

fn consistent<K: Ord, V: PartialEq>(
    map: &mut BTreeMap<K, V>,
    key: K,
    value: V,
) -> Result<(), InvalidProfile> {
    match map.entry(key) {
        Entry::Vacant(entry) => {
            entry.insert(value);
            Ok(())
        }
        Entry::Occupied(entry) if entry.get() == &value => Ok(()),
        Entry::Occupied(_) => Err(InvalidProfile),
    }
}

fn bounded_feedback(values: &[String]) -> bool {
    values.len() <= 16
        && values
            .iter()
            .all(|f| !f.is_empty() && f.len() <= 128 && !f.chars().any(char::is_control))
        && unique(values)
}

fn unique<T: PartialEq>(values: &[T]) -> bool {
    values
        .iter()
        .enumerate()
        .all(|(i, next)| !values.iter().take(i).any(|prior| prior == next))
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "RtcpMode", rename_all = "kebab-case")]
enum RtcpModeJson {
    Unspecified,
    Compound,
    ReducedSize,
}

// This message has no generated ProtoJSON support. Use its wire value directly
// in the public API; this adapter only supplies its Serde implementation here.
mod extension_maps {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeSeq};

    use crate::state::RtpHeaderExtensionParameters;

    #[derive(Deserialize, Serialize)]
    #[serde(remote = "RtpHeaderExtensionParameters", deny_unknown_fields)]
    struct Wire {
        uri: String,
        id: u32,
    }

    #[derive(Deserialize)]
    #[serde(transparent)]
    struct Owned(#[serde(with = "Wire")] RtpHeaderExtensionParameters);

    #[derive(Serialize)]
    #[serde(transparent)]
    struct Ref<'a>(#[serde(with = "Wire")] &'a RtpHeaderExtensionParameters);

    pub fn serialize<S: Serializer>(
        values: &[RtpHeaderExtensionParameters],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(values.len()))?;
        for value in values {
            seq.serialize_element(&Ref(value))?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<RtpHeaderExtensionParameters>, D::Error> {
        Vec::<Owned>::deserialize(deserializer)
            .map(|values| values.into_iter().map(|value| value.0).collect())
    }
}
