use std::{
    collections::{BTreeMap, btree_map::Entry},
    fmt,
    num::NonZeroUsize,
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

/// Wire direction is relative to the Lite client, never the local RTC instance.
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
    /// apply to byte records in this direction.
    pub rtp: RtpCapabilities,
    pub extension_forms: Vec<ExtensionForm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_record: Option<ByteRecordCapability>,
}

impl DirectionCapabilities {
    pub fn validate(&self) -> Result<(), InvalidProfile> {
        validation::validate_capabilities(&self.rtp).map_err(|_| InvalidProfile)?;
        if self.extension_forms.len() > 3
            || !unique(&self.extension_forms)
            || self
                .byte_record
                .as_ref()
                .is_some_and(|data| data.clock_rate == 0 || !bounded_feedback(&data.feedback))
        {
            return Err(InvalidProfile);
        }
        Ok(())
    }
}

/// Support for the RFC 307 byte-record RTP payload, not a delivery guarantee.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ByteRecordCapability {
    pub clock_rate: u32,
    pub feedback: Vec<String>,
    pub rtx_supported: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PayloadFormat {
    Media { codec: CodecFormat },
    ByteRecord { clock_rate: u32 },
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
        let profile = Self {
            id,
            direction,
            format: PayloadFormat::Media {
                codec: codec.format.clone().ok_or(InvalidProfile)?,
            },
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

    pub fn validate(&self) -> Result<(), InvalidProfile> {
        self.validate_for(ResourceCarrier::Lite)
    }

    fn validate_for(&self, carrier: ResourceCarrier) -> Result<(), InvalidProfile> {
        let data = matches!(self.format, PayloadFormat::ByteRecord { .. });
        let video = match &self.format {
            PayloadFormat::Media { codec } => {
                !validation::validate_format(codec).map_err(|_| InvalidProfile)?
            }
            PayloadFormat::ByteRecord { clock_rate: 0 } => return Err(InvalidProfile),
            PayloadFormat::ByteRecord { .. } => false,
        };
        if self.id == 0
            || !valid_payload_type(self.payload_type)
            || self
                .rtx_payload_type
                .is_some_and(|pt| !(96..=127).contains(&pt) || pt == self.payload_type)
            || !matches!(self.rtcp_mode, RtcpMode::Compound | RtcpMode::ReducedSize)
            || !bounded_feedback(&self.feedback)
            || carrier == ResourceCarrier::Lite && !self.feedback.iter().any(|f| f == CCFB)
            || self
                .feedback
                .iter()
                .any(|f| match (carrier, data, f.as_str()) {
                    (ResourceCarrier::Web, true, name) => name != "nack",
                    (ResourceCarrier::Web, false, _) => sdp::feedback_name(f).is_err(),
                    (ResourceCarrier::Lite, _, CCFB) => false,
                    (ResourceCarrier::Lite, _, name) => match RtcpFeedback::try_from(name) {
                        Ok(RtcpFeedback::Nack) => false,
                        Ok(RtcpFeedback::NackPli | RtcpFeedback::CcmFir) => !video,
                        _ => true,
                    },
                })
        {
            return Err(InvalidProfile);
        }
        let webrtc_media = carrier == ResourceCarrier::Web && !data;
        self.validate_extensions(webrtc_media, carrier == ResourceCarrier::Lite)
    }

    fn validate_extensions(&self, webrtc_media: bool, lite: bool) -> Result<(), InvalidProfile> {
        if self.header_extensions.len() > 16 {
            return Err(InvalidProfile);
        }
        let mut maps = ExtensionNamespace::default();
        for extension in &self.header_extensions {
            if !(1..=255).contains(&extension.id)
                || (self.extension_form == ExtensionForm::OneByte && extension.id > 14)
                || sdp::extension_uri(&extension.uri).is_err()
                || !webrtc_media && TWCC_URIS.contains(&extension.uri.as_str())
                || maps.by_id.contains_key(&extension.id)
                || maps.by_uri.contains_key(extension.uri.as_str())
            {
                return Err(InvalidProfile);
            }
            maps.insert(extension.id, &extension.uri)?;
        }
        if lite && !maps.by_uri.contains_key(MID_URI) {
            return Err(InvalidProfile);
        }
        Ok(())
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
        Self::for_carrier(profiles, ResourceCarrier::Lite)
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
        let mut client_to_edge = Namespace::default();
        let mut edge_to_client = Namespace::default();
        for profile in &profiles {
            profile.validate_for(carrier)?;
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
    Lite,
    Web,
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
    pub fn new(
        carrier: ResourceCarrier,
        templates: Vec<(RtpProfile, NonZeroUsize)>,
    ) -> Result<Self, InvalidProfile> {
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
                Some(value.data_delivery.is_some()),
            ),
            Action::Subscription(value) => (
                self.table.get(value.profile_id, Direction::EdgeToClient),
                value
                    .settings
                    .as_ref()
                    .and_then(|settings| settings.receive.as_ref()),
                None,
            ),
            Action::Retire(_) => return Err(InvalidProfile),
        };
        let profile = profile.ok_or(InvalidProfile)?;
        let is_data = match &profile.format {
            PayloadFormat::ByteRecord { .. } if receive.is_none() => true,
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
        let repair = profile.rtx_payload_type.is_some();
        let attachment_matches = match (self.carrier, &request.attachment) {
            (_, None) => true,
            (ResourceCarrier::Lite, Some(Attachment::Lite(instance))) => {
                instance.repair.is_some() == repair
            }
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
        f.write_str("invalid Native Lite RTP capability or profile")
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

fn valid_payload_type(pt: u8) -> bool {
    pt <= 127 && !(64..=95).contains(&pt)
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
