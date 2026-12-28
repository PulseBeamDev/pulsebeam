//! Typed post-bootstrap media admission on an existing transport.

mod storage;
#[cfg(test)]
mod tests;
mod usage;
use std::collections::{BTreeMap, BTreeSet};
use usage::{Usage, UsageChanges};

use crate::{MediaKind, PacketFeedbackKind};

pub(crate) const CONTROL_CODEC: &str = "pulsebeam-control";
pub const MID_EXTENSION: &str = "urn:ietf:params:rtp-hdrext:sdes:mid";
pub const RID_EXTENSION: &str = "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id";
pub const REPAIRED_RID_EXTENSION: &str = "urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id";
pub const TWCC_EXTENSION: &str =
    "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RtpCodecParameters {
    /// None for an explicitly opaque payload. Stock codecs always have a name.
    pub name: Option<String>,
    pub clock_rate: u32,
    pub channels: Option<u16>,
    pub fmtp: BTreeMap<String, String>,
    pub feedback: BTreeSet<String>,
}

impl RtpCodecParameters {
    pub fn opaque(clock_rate: u32, feedback: BTreeSet<String>) -> Self {
        Self {
            name: None,
            clock_rate,
            channels: None,
            fmtp: BTreeMap::new(),
            feedback,
        }
    }
    /// Format facts after validating the clock, channels and codec parameters.
    pub fn profile(&self) -> Option<crate::CodecProfile> {
        validate_codec(self).ok()?;
        self.validated_profile()
    }

    fn validated_profile(&self) -> Option<crate::CodecProfile> {
        use crate::CodecProfile;
        let Some(name) = self.name.as_deref() else {
            return Some(CodecProfile::Opaque);
        };
        if name.eq_ignore_ascii_case(CONTROL_CODEC) {
            Some(CodecProfile::Control)
        } else if name.eq_ignore_ascii_case("opus") {
            Some(CodecProfile::Opus)
        } else if name.eq_ignore_ascii_case("vp8") {
            Some(CodecProfile::Vp8)
        } else if name.eq_ignore_ascii_case("vp9") {
            let profile_id = self.fmtp.get("profile-id").map_or("0", String::as_str);
            Some(CodecProfile::Vp9 {
                profile_id: profile_id.parse().ok()?,
            })
        } else if name.eq_ignore_ascii_case("h264") {
            Some(CodecProfile::H264 {
                profile_level_id: self
                    .fmtp
                    .get("profile-level-id")
                    .and_then(|value| u32::from_str_radix(value, 16).ok()),
                packetization_mode: 1,
                level_asymmetry_allowed: self
                    .fmtp
                    .get("level-asymmetry-allowed")
                    .is_some_and(|value| value == "1"),
            })
        } else {
            av1_profile(&self.fmtp)
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RtpCodec {
    pub payload_type: u8,
    pub parameters: RtpCodecParameters,
    pub repair_payload_type: Option<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RtpExtensionMapping {
    pub id: u8,
    pub uri: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RtpEncoding {
    pub primary: u32,
    pub repair: Option<u32>,
    pub rid: Option<String>,
    /// False pauses admission without retiring this physical lifetime.
    pub active: bool,
}

impl RtpEncoding {
    fn same_source(&self, other: &Self) -> bool {
        self.primary == other.primary && self.repair == other.repair && self.rid == other.rid
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RtcpParameters {
    pub cname: String,
    pub reduced_size: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RtpBinding {
    /// Actual negotiated form. Omission inherits existing SDP facts where present.
    pub extmap_allow_mixed: Option<bool>,
    pub mid: String,
    pub kind: MediaKind,
    pub codec: RtpCodec,
    pub rtcp: RtcpParameters,
    pub extensions: Vec<RtpExtensionMapping>,
    pub encodings: Vec<RtpEncoding>,
}

/// Complete desired set, from the RTC connection's perspective. Omission
/// permanently retires physical encodings; use `active = false` to pause them.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RtpConfiguration {
    pub inbound: Vec<RtpBinding>,
    pub outbound: Vec<RtpBinding>,
}

/// Addressed changes, including initial typed admission. Each supplied binding
/// replaces its direction/MID group, including all of that group's encodings.
/// The first patch pauses unmatched bootstrap candidates for later adoption;
/// subsequent unlisted groups are unchanged.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RtpConfigurationPatch {
    pub inbound: Vec<RtpBinding>,
    pub outbound: Vec<RtpBinding>,
    /// Permanently retire these primary SSRCs in either direction. Unknown or
    /// already removed primaries are no-ops; repair SSRCs are not selectors.
    /// A primary cannot also appear in a supplied binding.
    pub remove_encodings: BTreeSet<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(
    clippy::disallowed_types,
    reason = "immutable capability backing is shared only at configuration rate"
)]
pub(crate) struct CapabilityContext(std::sync::Arc<RtpCapabilities>);

#[allow(
    clippy::disallowed_types,
    reason = "immutable capability backing is shared only at configuration rate"
)]
impl CapabilityContext {
    fn new(capabilities: RtpCapabilities) -> Result<(Self, usize), RtpConfigurationError> {
        let bytes = capabilities.validate()?;
        Ok((Self(std::sync::Arc::new(capabilities)), bytes))
    }

    fn matches(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0) || self == other
    }
}

impl std::ops::Deref for CapabilityContext {
    type Target = RtpCapabilities;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Validated immutable capability context, reusable outside the runtime owner.
#[derive(Clone, Debug)]
pub struct RtpBindingCompiler {
    capabilities: CapabilityContext,
}

/// Static validation only. Admission, physical identity and capacity checks run
/// against the installed connection when this description is applied.
#[derive(Clone, Debug)]
pub struct CompiledRtpBinding {
    capabilities: CapabilityContext,
    binding: RtpBinding,
    extension_order: Box<[usize]>,
}

impl CompiledRtpBinding {
    pub fn description(&self) -> &RtpBinding {
        &self.binding
    }

    /// Set initial activity for every encoding without repeating static validation.
    /// This only changes the description; applying it still requires live admission.
    pub fn set_active(&mut self, active: bool) {
        for encoding in &mut self.binding.encodings {
            encoding.active = active;
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CompiledRtpConfiguration {
    pub inbound: Vec<CompiledRtpBinding>,
    pub outbound: Vec<CompiledRtpBinding>,
}

#[derive(Clone, Debug, Default)]
pub struct CompiledRtpConfigurationPatch {
    pub inbound: Vec<CompiledRtpBinding>,
    pub outbound: Vec<CompiledRtpBinding>,
    pub remove_encodings: BTreeSet<u32>,
}

impl RtpBindingCompiler {
    pub fn new(capabilities: RtpCapabilities) -> Result<Self, RtpConfigurationError> {
        let (capabilities, _) = CapabilityContext::new(capabilities)?;
        Ok(Self { capabilities })
    }

    pub fn compile(
        &self,
        binding: RtpBinding,
    ) -> Result<CompiledRtpBinding, RtpConfigurationError> {
        validate_binding(&self.capabilities, &binding)?;
        Ok(CompiledRtpBinding {
            capabilities: self.capabilities.clone(),
            extension_order: extension_order(&binding),
            binding,
        })
    }

    pub fn compile_configuration(
        &self,
        configuration: RtpConfiguration,
    ) -> Result<CompiledRtpConfiguration, RtpConfigurationError> {
        Ok(CompiledRtpConfiguration {
            inbound: self.compile_bindings(configuration.inbound)?,
            outbound: self.compile_bindings(configuration.outbound)?,
        })
    }

    pub fn compile_patch(
        &self,
        patch: RtpConfigurationPatch,
    ) -> Result<CompiledRtpConfigurationPatch, RtpConfigurationError> {
        Ok(CompiledRtpConfigurationPatch {
            inbound: self.compile_bindings(patch.inbound)?,
            outbound: self.compile_bindings(patch.outbound)?,
            remove_encodings: patch.remove_encodings,
        })
    }

    fn compile_bindings(
        &self,
        bindings: Vec<RtpBinding>,
    ) -> Result<Vec<CompiledRtpBinding>, RtpConfigurationError> {
        bindings
            .into_iter()
            .map(|binding| self.compile(binding))
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RtpConfigurationLimits {
    /// Retained capability backing/payloads, live typed declaration backing
    /// storage, and MID/encoding index payloads.
    /// Excludes allocator/tree-node overhead, shared format indexes, staging
    /// copies, and media runtime storage; not a process-RSS bound.
    pub max_live_metadata_bytes: usize,
    /// Issued typed SSRC/direction tuple payloads. Retirement never frees these
    /// guards under the same connection/key lifetime.
    pub max_identity_guard_bytes: usize,
}

impl Default for RtpConfigurationLimits {
    fn default() -> Self {
        Self {
            max_live_metadata_bytes: 8 * 1024 * 1024,
            max_identity_guard_bytes: 1024 * 1024,
        }
    }
}

/// One exact format envelope, including format-scoped repair support.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RtpCodecCapability {
    pub parameters: RtpCodecParameters,
    pub repair: bool,
}

/// Set once, independent of the bootstrap SDP's media sections. Values are
/// supported exact format envelopes, not an instruction to run a negotiator.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RtpCapabilities {
    pub codecs: Vec<RtpCodecCapability>,
    pub extensions: BTreeSet<String>,
    pub feedback: PacketFeedbackKind,
    pub limits: RtpConfigurationLimits,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RtpConfigurationError {
    #[error("typed RTP capability envelope is not initialized or cannot change")]
    CapabilityState,
    #[error("unsupported RTP codec, feedback or extension envelope")]
    Unsupported,
    #[error("invalid or ambiguous RTP binding")]
    Invalid,
    #[error("RTP physical identity collides with an issued identity")]
    Collision,
    #[error("RTP connection capacity exhausted")]
    Capacity,
    #[error("connection cannot accept media updates in its current state")]
    ConnectionState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PhysicalBinding {
    pub(crate) outbound: bool,
    pub(crate) binding: RtpBinding,
}

impl PhysicalBinding {
    #[allow(
        clippy::indexing_slicing,
        reason = "physical bindings are constructed with exactly one encoding by stage"
    )]
    pub(crate) fn encoding(&self) -> &RtpEncoding {
        &self.binding.encodings[0]
    }
    pub(crate) fn extension_id(&self, uri: &str) -> Option<u8> {
        self.binding
            .extensions
            .iter()
            .find(|e| e.uri == uri)
            .map(|e| e.id)
    }
    pub(crate) fn ingress_facts(&self) -> crate::negotiation::IngressMediaFacts {
        let binding = &self.binding;
        let codec = &binding.codec;
        let encoding = self.encoding();
        let profile = codec.parameters.profile();
        crate::negotiation::IngressMediaFacts {
            kind: binding.kind,
            rtcp_cname: Some(binding.rtcp.cname.clone()),
            rtcp_reduced_size: binding.rtcp.reduced_size,
            mid: binding.mid.clone().into_boxed_str(),
            payloads: vec![crate::RtpReceiveCodec {
                feedback: crate::RtpReceiveFeedback {
                    congestion: true,
                    nack: codec.parameters.feedback.contains("nack"),
                    pli: codec.parameters.feedback.contains("nack pli"),
                    fir: codec.parameters.feedback.contains("ccm fir"),
                },
                payload_type: codec.payload_type,
                clock_rate: codec.parameters.clock_rate,
                channels: codec.parameters.channels,
                profile,
            }]
            .into_boxed_slice(),
            repairs: codec
                .repair_payload_type
                .map(|pt| (pt, codec.payload_type))
                .into_iter()
                .collect(),
            ssrc_repairs: encoding
                .repair
                .map(|repair| (repair, encoding.primary))
                .into_iter()
                .collect(),
            ssrcs: vec![encoding.primary].into_boxed_slice(),
            rids: encoding
                .rid
                .iter()
                .map(|r| r.clone().into_boxed_str())
                .collect(),
            extensions: binding
                .extensions
                .iter()
                .map(|e| crate::RtpReceiveExtension::without_attributes(e.id, e.uri.as_str()))
                .collect(),
            allow_mixed_extensions: binding.extmap_allow_mixed.unwrap_or(false),
        }
    }
    pub(crate) fn egress_facts(
        &self,
        id: crate::id::SenderId,
    ) -> Result<crate::negotiation::EgressSenderFacts, RtpConfigurationError> {
        let codec = &self.binding.codec;
        let profile = codec
            .parameters
            .validated_profile()
            .ok_or(RtpConfigurationError::Unsupported)?;
        Ok(crate::negotiation::EgressSenderFacts {
            id,
            profile,
            rtcp: Some(self.binding.rtcp.clone()),
            mid: self.binding.mid.clone().into_boxed_str(),
            payload_type: codec.payload_type,
            retransmission_payload_type: codec.repair_payload_type,
            nack: codec.parameters.feedback.contains("nack"),
            pli: codec.parameters.feedback.contains("nack pli"),
            fir: codec.parameters.feedback.contains("ccm fir"),
            clock_rate: codec.parameters.clock_rate,
            mid_extension_id: self.extension_id(MID_EXTENSION),
            twcc_extension_id: crate::negotiation::TWCC_URIS
                .iter()
                .find_map(|uri| self.extension_id(uri)),

            allow_mixed_extensions: self.binding.extmap_allow_mixed.unwrap_or(false),
            forwarded_extensions: self
                .binding
                .extensions
                .iter()
                .filter(|e| crate::negotiation::forward_extension(&e.uri))
                .map(|e| (e.id, e.uri.clone().into_boxed_str()))
                .collect(),
        })
    }
}

#[derive(Default)]
pub(crate) struct RtpConfigurationState {
    pub(crate) capabilities: Option<CapabilityContext>,
    initialized: bool,
    records: BTreeMap<u64, CurrentBinding>,
    by_mid: BTreeMap<(bool, String), u64>,
    live: BTreeMap<u32, CurrentEncodingLocation>,
    issued: BTreeMap<u32, bool>,
    audio_template_mid: Option<Box<str>>,
    live_metadata_bytes: usize,
    inbound_reserved: usize,
    next_record: Option<u64>,
    payloads: BTreeMap<(bool, u8), Usage<PayloadFormat>>,
    active_payloads: BTreeMap<(bool, u8), Usage<()>>,
    extension_ids: BTreeMap<(bool, u8), Usage<String>>,
    extension_uris: BTreeMap<(bool, String), Usage<u8>>,
}

#[derive(Clone, Eq, PartialEq)]
struct PayloadFormat {
    codec: RtpCodecParameters,
    repair_of: Option<u8>,
}

#[derive(Clone)]
struct CurrentBinding {
    outbound: bool,
    order: u64,
    binding: RtpBinding,
    extension_order: Box<[usize]>,
}

impl CurrentBinding {
    fn matches_media(&self, other: &RtpBinding, order: &[usize]) -> bool {
        let installed = &self.binding;
        installed.mid == other.mid
            && installed.kind == other.kind
            && installed.codec == other.codec
            && installed.rtcp == other.rtcp
            && installed.extmap_allow_mixed == other.extmap_allow_mixed
            && self
                .extension_order
                .iter()
                .map(|&i| installed.extensions.get(i))
                .eq(order.iter().map(|&i| other.extensions.get(i)))
    }
}

// Record identities are monotonic; encoding locations never identify media runtime.
struct CurrentEncodingLocation {
    record: u64,
    encoding_index: usize,
}

pub(crate) struct RtpConfigurationUpdate {
    pub(crate) bindings: Vec<(PhysicalBinding, bool)>,
    pub(crate) scope: ConfigurationScope,
    pub(crate) removed_inbound: BTreeSet<u32>,
    pub(crate) removed_outbound: BTreeSet<u32>,
    pub(crate) inbound_membership: BTreeMap<u32, bool>,
    inbound_reserved: usize,
    changes: BTreeMap<u64, Option<CurrentBinding>>,
    next_record: Option<u64>,
    new_ssrcs: BTreeMap<u32, bool>,
    live_metadata_bytes: usize,
    payloads: UsageChanges<(bool, u8), PayloadFormat>,
    active_payloads: UsageChanges<(bool, u8), ()>,
    extension_ids: UsageChanges<(bool, u8), String>,
    extension_uris: UsageChanges<(bool, String), u8>,
}

pub(crate) struct RtpActivityUpdate {
    pub(crate) primary: u32,
    pub(crate) repair: Option<u32>,
    pub(crate) outbound: bool,
    pub(crate) active: bool,
    record: u64,
    encoding_index: usize,
    payloads: UsageChanges<(bool, u8), ()>,
}

impl RtpCapabilities {
    /// Check whether a single-encoding stock video offer opts into this RFC 8888
    /// profile. This is a capability selection check, not full SDP admission.
    pub fn matches_single_video_rfc8888_offer(&self, offer: &crate::ValidatedOffer) -> bool {
        self.feedback == PacketFeedbackKind::Rfc8888
            && crate::negotiation::matches_single_video_rfc8888_offer(offer, self)
    }

    pub(crate) fn contains_opaque(&self) -> bool {
        self.codecs
            .iter()
            .any(|codec| codec.parameters.name.is_none())
    }

    pub(crate) fn validate(&self) -> Result<usize, RtpConfigurationError> {
        let bytes = storage::capability_bytes(self)
            .filter(|bytes| *bytes <= self.limits.max_live_metadata_bytes)
            .ok_or(RtpConfigurationError::Capacity)?;
        for codec in &self.codecs {
            validate_codec(&codec.parameters)?;
            if codec.parameters.name.is_none()
                && (self.feedback != PacketFeedbackKind::Rfc8888
                    || codec.parameters.feedback.contains("nack") != codec.repair)
            {
                return Err(RtpConfigurationError::Unsupported);
            }
        }
        if self.extensions.iter().any(|s| !attribute_value(s)) {
            return Err(RtpConfigurationError::Invalid);
        }
        Ok(bytes)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigurationScope {
    Complete,
    Bootstrap,
    Scoped,
}

#[cfg(test)]
impl From<bool> for ConfigurationScope {
    fn from(complete: bool) -> Self {
        if complete {
            Self::Complete
        } else {
            Self::Scoped
        }
    }
}

impl RtpConfigurationState {
    pub(crate) fn with_capabilities(
        capabilities: RtpCapabilities,
    ) -> Result<Self, RtpConfigurationError> {
        let (capabilities, live_metadata_bytes) = CapabilityContext::new(capabilities)?;
        Ok(Self {
            capabilities: Some(capabilities),
            live_metadata_bytes,
            ..Self::default()
        })
    }

    pub(crate) fn reserve_audio_template(
        &mut self,
        mid: Box<str>,
        ssrc: Option<u32>,
    ) -> Result<(), RtpConfigurationError> {
        let limits = &self
            .capabilities
            .as_ref()
            .ok_or(RtpConfigurationError::CapabilityState)?
            .limits;
        let bytes = storage::reserve_replacement(
            self.live_metadata_bytes,
            0,
            mid.len(),
            limits.max_live_metadata_bytes,
        )
        .ok_or(RtpConfigurationError::Capacity)?;
        if let Some(ssrc) = ssrc {
            if self.issued.len() >= storage::guard_capacity(limits.max_identity_guard_bytes) {
                return Err(RtpConfigurationError::Capacity);
            }
            self.issued.insert(ssrc, false);
        }
        self.live_metadata_bytes = bytes;
        self.audio_template_mid = Some(mid);
        Ok(())
    }

    pub(crate) fn stage(
        &self,
        configuration: RtpConfiguration,
    ) -> Result<RtpConfigurationUpdate, RtpConfigurationError> {
        self.stage_compiled(self.compiler()?.compile_configuration(configuration)?)
    }

    pub(crate) fn compiler(&self) -> Result<RtpBindingCompiler, RtpConfigurationError> {
        Ok(RtpBindingCompiler {
            capabilities: self
                .capabilities
                .as_ref()
                .ok_or(RtpConfigurationError::CapabilityState)?
                .clone(),
        })
    }

    fn unpack(
        &self,
        bindings: Vec<CompiledRtpBinding>,
    ) -> Result<Vec<CompiledRtpBinding>, RtpConfigurationError> {
        let capabilities = self
            .capabilities
            .as_ref()
            .ok_or(RtpConfigurationError::CapabilityState)?;
        bindings
            .into_iter()
            .map(|compiled| {
                if capabilities.matches(&compiled.capabilities) {
                    Ok(compiled)
                } else {
                    Err(RtpConfigurationError::CapabilityState)
                }
            })
            .collect()
    }

    pub(crate) fn stage_compiled(
        &self,
        configuration: CompiledRtpConfiguration,
    ) -> Result<RtpConfigurationUpdate, RtpConfigurationError> {
        let configuration = CompiledRtpConfiguration {
            inbound: self.unpack(configuration.inbound)?,
            outbound: self.unpack(configuration.outbound)?,
        };
        let changes = self.records.keys().map(|&key| (key, None)).collect();
        self.stage_bindings(configuration, changes, true)
    }

    pub(crate) fn stage_patch(
        &self,
        patch: RtpConfigurationPatch,
    ) -> Result<RtpConfigurationUpdate, RtpConfigurationError> {
        self.stage_compiled_patch(self.compiler()?.compile_patch(patch)?)
    }

    pub(crate) fn stage_compiled_patch(
        &self,
        patch: CompiledRtpConfigurationPatch,
    ) -> Result<RtpConfigurationUpdate, RtpConfigurationError> {
        let inbound = self.unpack(patch.inbound)?;
        let outbound = self.unpack(patch.outbound)?;
        let remove_encodings = patch.remove_encodings;
        if inbound
            .iter()
            .chain(&outbound)
            .flat_map(|compiled| &compiled.binding.encodings)
            .any(|encoding| remove_encodings.contains(&encoding.primary))
        {
            return Err(RtpConfigurationError::Invalid);
        }
        let mut changes: BTreeMap<_, _> = remove_encodings
            .iter()
            .filter_map(|ssrc| self.live.get(ssrc))
            .map(|location| (location.record, None))
            .collect();
        for (&key, value) in &mut changes {
            let mut record = self
                .records
                .get(&key)
                .ok_or(RtpConfigurationError::Invalid)?
                .clone();
            record
                .binding
                .encodings
                .retain(|encoding| !remove_encodings.contains(&encoding.primary));
            *value = (!record.binding.encodings.is_empty()).then_some(record);
        }
        self.stage_bindings(
            CompiledRtpConfiguration { inbound, outbound },
            changes,
            false,
        )
    }

    fn stage_bindings(
        &self,
        configuration: CompiledRtpConfiguration,
        mut changes: BTreeMap<u64, Option<CurrentBinding>>,
        reorder: bool,
    ) -> Result<RtpConfigurationUpdate, RtpConfigurationError> {
        let mut next = if self.initialized {
            self.next_record
        } else {
            Some(0)
        };
        let mut mids = BTreeSet::new();
        for (outbound, bindings) in [
            (false, configuration.inbound),
            (true, configuration.outbound),
        ] {
            for (order, compiled) in bindings.into_iter().enumerate() {
                let binding = compiled.binding;
                let mid = (outbound, binding.mid.clone());
                if !mids.insert(mid.clone()) {
                    return Err(RtpConfigurationError::Invalid);
                }
                let key = if let Some(&key) = self.by_mid.get(&mid) {
                    key
                } else {
                    let key = next.ok_or(RtpConfigurationError::Capacity)?;
                    next = key.checked_add(1);
                    key
                };
                changes.insert(
                    key,
                    Some(CurrentBinding {
                        outbound,
                        order: if reorder {
                            order as u64
                        } else {
                            self.records.get(&key).map_or(key, |record| record.order)
                        },
                        binding,
                        extension_order: compiled.extension_order,
                    }),
                );
            }
        }
        let mut update = self.stage_changes(changes, next)?;
        update.scope = if reorder {
            ConfigurationScope::Complete
        } else if self.initialized {
            ConfigurationScope::Scoped
        } else {
            ConfigurationScope::Bootstrap
        };
        Ok(update)
    }

    fn stage_changes(
        &self,
        changes: BTreeMap<u64, Option<CurrentBinding>>,
        next_record: Option<u64>,
    ) -> Result<RtpConfigurationUpdate, RtpConfigurationError> {
        use RtpConfigurationError as Error;
        let caps = self.capabilities.as_ref().ok_or(Error::CapabilityState)?;
        if self.initialized
            && changes.iter().any(|(key, record)| {
                [self.records.get(key), record.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(|record| record.binding.kind == MediaKind::Control)
            })
        {
            return Err(Error::Invalid);
        }
        let removed = changes.keys().filter_map(|key| self.records.get(key));
        let removed_bytes = removed
            .clone()
            .try_fold(0usize, |bytes, record| {
                bytes.checked_add(storage::live_bytes(record)?)
            })
            .ok_or(Error::Capacity)?;
        let added_bytes = changes
            .values()
            .flatten()
            .try_fold(0usize, |bytes, record| {
                bytes.checked_add(storage::live_bytes(record)?)
            })
            .ok_or(Error::Capacity)?;
        let live_metadata_bytes = storage::reserve_replacement(
            self.live_metadata_bytes,
            removed_bytes,
            added_bytes,
            caps.limits.max_live_metadata_bytes,
        )
        .ok_or(if removed_bytes > self.live_metadata_bytes {
            Error::ConnectionState
        } else {
            Error::Capacity
        })?;
        let mut update = RtpConfigurationUpdate {
            bindings: Vec::new(),
            scope: ConfigurationScope::Scoped,
            removed_inbound: BTreeSet::new(),
            removed_outbound: BTreeSet::new(),
            inbound_membership: BTreeMap::new(),
            inbound_reserved: self.inbound_reserved,
            changes,
            next_record,
            new_ssrcs: BTreeMap::new(),
            live_metadata_bytes,
            payloads: UsageChanges::default(),
            active_payloads: UsageChanges::default(),
            extension_ids: UsageChanges::default(),
            extension_uris: UsageChanges::default(),
        };
        for old in update
            .changes
            .keys()
            .filter_map(|key| self.records.get(key))
        {
            for pt in std::iter::once(old.binding.codec.payload_type)
                .chain(old.binding.codec.repair_payload_type)
            {
                update
                    .payloads
                    .release(&self.payloads, &(old.outbound, pt))?;
                if old.binding.encodings.iter().any(|encoding| encoding.active) {
                    update
                        .active_payloads
                        .release(&self.active_payloads, &(old.outbound, pt))?;
                }
            }
            for encoding in &old.binding.encodings {
                if old.outbound {
                    update.removed_outbound.insert(encoding.primary);
                } else {
                    update.removed_inbound.insert(encoding.primary);
                    update.inbound_reserved = update.inbound_reserved.saturating_sub(
                        1usize.saturating_add(usize::from(encoding.repair.is_some())),
                    );
                    update.inbound_membership.extend(
                        std::iter::once(encoding.primary)
                            .chain(encoding.repair)
                            .map(|ssrc| (ssrc, false)),
                    );
                }
            }
            for extension in &old.binding.extensions {
                update
                    .extension_ids
                    .release(&self.extension_ids, &(old.outbound, extension.id))?;
                update
                    .extension_uris
                    .release(&self.extension_uris, &(old.outbound, extension.uri.clone()))?;
            }
        }
        let mut mids = BTreeMap::new();
        for (&key, record) in update
            .changes
            .iter()
            .filter_map(|(key, record)| record.as_ref().map(|record| (key, record)))
        {
            let mid = (record.outbound, record.binding.mid.clone());
            if mids.insert(mid.clone(), key).is_some()
                || self
                    .by_mid
                    .get(&mid)
                    .is_some_and(|old| !update.changes.contains_key(old))
            {
                return Err(Error::Invalid);
            }
            for (pt, repair) in [
                (Some(record.binding.codec.payload_type), false),
                (record.binding.codec.repair_payload_type, true),
            ] {
                if let Some(pt) = pt {
                    update.payloads.claim(
                        &self.payloads,
                        (record.outbound, pt),
                        PayloadFormat {
                            codec: record.binding.codec.parameters.clone(),
                            repair_of: repair.then_some(record.binding.codec.payload_type),
                        },
                    )?;
                    if record
                        .binding
                        .encodings
                        .iter()
                        .any(|encoding| encoding.active)
                    {
                        update.active_payloads.claim(
                            &self.active_payloads,
                            (record.outbound, pt),
                            (),
                        )?;
                    }
                }
            }
            for extension in &record.binding.extensions {
                update.extension_ids.claim(
                    &self.extension_ids,
                    (record.outbound, extension.id),
                    extension.uri.clone(),
                )?;
                update.extension_uris.claim(
                    &self.extension_uris,
                    (record.outbound, extension.uri.clone()),
                    extension.id,
                )?;
            }
        }
        let mut identities = BTreeSet::new();
        for record in update.changes.values().flatten() {
            if self.audio_template_mid.as_deref() == Some(record.binding.mid.as_str()) {
                return Err(Error::Collision);
            }
            let opposite = (!record.outbound, record.binding.mid.clone());
            let other = mids.get(&opposite).or_else(|| {
                self.by_mid
                    .get(&opposite)
                    .filter(|key| !update.changes.contains_key(key))
            });
            let other = other.and_then(|key| {
                update
                    .changes
                    .get(key)
                    .and_then(Option::as_ref)
                    .or_else(|| self.records.get(key))
            });
            if other.is_some_and(|other| {
                other.binding.kind != record.binding.kind
                    || other.binding.codec.parameters != record.binding.codec.parameters
            }) {
                return Err(Error::Invalid);
            }
            for encoding in &record.binding.encodings {
                for ssrc in std::iter::once(encoding.primary).chain(encoding.repair) {
                    if !identities.insert(ssrc) {
                        return Err(Error::Collision);
                    }
                }
                let mut identity = encoding.clone();
                identity.active = true;
                let physical = RtpBinding {
                    extmap_allow_mixed: record.binding.extmap_allow_mixed,
                    mid: record.binding.mid.clone(),
                    kind: record.binding.kind,
                    codec: record.binding.codec.clone(),
                    rtcp: record.binding.rtcp.clone(),
                    extensions: record
                        .extension_order
                        .iter()
                        .filter_map(|&index| record.binding.extensions.get(index).cloned())
                        .collect(),
                    encodings: vec![identity],
                };
                let physical = PhysicalBinding {
                    outbound: record.outbound,
                    binding: physical,
                };
                if !self.matches_current(record, encoding) {
                    if std::iter::once(encoding.primary)
                        .chain(encoding.repair)
                        .any(|ssrc| self.issued.contains_key(&ssrc))
                    {
                        return Err(Error::Collision);
                    }
                    update.new_ssrcs.extend(
                        std::iter::once(encoding.primary)
                            .chain(encoding.repair)
                            .map(|ssrc| (ssrc, record.outbound)),
                    );
                }
                if record.outbound {
                    update.removed_outbound.remove(&encoding.primary);
                } else {
                    update.removed_inbound.remove(&encoding.primary);
                    update.inbound_reserved = update.inbound_reserved.saturating_add(
                        1usize.saturating_add(usize::from(encoding.repair.is_some())),
                    );
                    update.inbound_membership.extend(
                        std::iter::once(encoding.primary)
                            .chain(encoding.repair)
                            .map(|ssrc| (ssrc, encoding.active)),
                    );
                }
                update.bindings.push((physical, encoding.active));
            }
        }
        if storage::reserve_replacement(
            self.issued.len(),
            0,
            update.new_ssrcs.len(),
            storage::guard_capacity(caps.limits.max_identity_guard_bytes),
        )
        .is_none()
        {
            return Err(Error::Capacity);
        }
        Ok(update)
    }

    fn matches_current(&self, incoming: &CurrentBinding, encoding: &RtpEncoding) -> bool {
        let Some(location) = self.live.get(&encoding.primary) else {
            return false;
        };
        let Some(record) = self.records.get(&location.record) else {
            return false;
        };
        record.outbound == incoming.outbound
            && record.matches_media(&incoming.binding, &incoming.extension_order)
            && record
                .binding
                .encodings
                .get(location.encoding_index)
                .is_some_and(|old| old.same_source(encoding))
    }

    pub(crate) fn inbound_primary_at(
        &self,
        expected: &CompiledRtpBinding,
        rank: usize,
    ) -> Option<u32> {
        let group = expected.description();
        let primary = group.encodings.get(rank)?.primary;
        let record = self.record_by_primary(primary)?;
        let installed = &record.binding.encodings;
        // RTC can retain a physical stream while changing its group. That
        // does not preserve the meaning of a publication's configured slots.
        (!record.outbound
            && self.capabilities.as_ref()?.matches(&expected.capabilities)
            && record.matches_media(group, &expected.extension_order)
            && installed.len() == group.encodings.len()
            && installed
                .iter()
                .zip(&group.encodings)
                .all(|(a, b)| a.same_source(b)))
        .then_some(primary)
    }

    pub(crate) fn stage_activity(
        &self,
        primary: u32,
        active: bool,
    ) -> Result<Option<RtpActivityUpdate>, RtpConfigurationError> {
        use RtpConfigurationError as Error;
        let location = self.live.get(&primary).ok_or(Error::Invalid)?;
        let record = self
            .records
            .get(&location.record)
            .ok_or(Error::ConnectionState)?;
        let encoding = record
            .binding
            .encodings
            .get(location.encoding_index)
            .ok_or(Error::ConnectionState)?;
        if encoding.active == active {
            return Ok(None);
        }
        if record.binding.kind == MediaKind::Control {
            return Err(Error::Invalid);
        }
        let was_active = record
            .binding
            .encodings
            .iter()
            .any(|encoding| encoding.active);
        let will_be_active = active
            || record
                .binding
                .encodings
                .iter()
                .enumerate()
                .any(|(index, encoding)| index != location.encoding_index && encoding.active);
        let mut payloads = UsageChanges::default();
        if was_active != will_be_active {
            for pt in std::iter::once(record.binding.codec.payload_type)
                .chain(record.binding.codec.repair_payload_type)
            {
                if will_be_active {
                    payloads.claim(&self.active_payloads, (record.outbound, pt), ())?;
                } else {
                    payloads.release(&self.active_payloads, &(record.outbound, pt))?;
                }
            }
        }
        Ok(Some(RtpActivityUpdate {
            primary,
            repair: encoding.repair,
            outbound: record.outbound,
            active,
            record: location.record,
            encoding_index: location.encoding_index,
            payloads,
        }))
    }

    pub(crate) fn activity_payload_types(
        &self,
        update: &RtpActivityUpdate,
        outbound: bool,
    ) -> Box<[u8]> {
        update
            .payloads
            .keys(&self.active_payloads)
            .filter_map(|&(direction, pt)| (direction == outbound).then_some(pt))
            .collect()
    }

    pub(crate) fn commit_activity(&mut self, update: RtpActivityUpdate) {
        if let Some(encoding) = self
            .records
            .get_mut(&update.record)
            .and_then(|record| record.binding.encodings.get_mut(update.encoding_index))
        {
            encoding.active = update.active;
        }
        update.payloads.commit(&mut self.active_payloads);
    }

    pub(crate) fn payload_types(
        &self,
        update: &RtpConfigurationUpdate,
        outbound: bool,
    ) -> Box<[u8]> {
        update
            .active_payloads
            .keys(&self.active_payloads)
            .filter_map(|&(direction, pt)| (direction == outbound).then_some(pt))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(crate) fn inbound_reservation(
        &self,
        update: &RtpConfigurationUpdate,
    ) -> (usize, BTreeSet<u32>) {
        let new = update
            .new_ssrcs
            .iter()
            .filter_map(|(&ssrc, &outbound)| (!outbound).then_some(ssrc))
            .collect::<BTreeSet<_>>();
        (update.inbound_reserved, new)
    }

    pub(crate) fn commit(&mut self, update: RtpConfigurationUpdate) {
        for key in update.changes.keys() {
            if let Some(old) = self.records.remove(key) {
                self.by_mid.remove(&(old.outbound, old.binding.mid));
                for encoding in old.binding.encodings {
                    self.live.remove(&encoding.primary);
                }
            }
        }
        for (key, record) in update
            .changes
            .into_iter()
            .filter_map(|(key, record)| record.map(|record| (key, record)))
        {
            self.by_mid
                .insert((record.outbound, record.binding.mid.clone()), key);
            for (encoding_index, encoding) in record.binding.encodings.iter().enumerate() {
                self.live.insert(
                    encoding.primary,
                    CurrentEncodingLocation {
                        record: key,
                        encoding_index,
                    },
                );
            }
            self.records.insert(key, record);
        }
        self.inbound_reserved = update.inbound_reserved;
        self.live_metadata_bytes = update.live_metadata_bytes;
        self.issued.extend(update.new_ssrcs);
        self.next_record = update.next_record;
        update.payloads.commit(&mut self.payloads);
        update.active_payloads.commit(&mut self.active_payloads);
        update.extension_ids.commit(&mut self.extension_ids);
        update.extension_uris.commit(&mut self.extension_uris);
        self.initialized = true;
    }

    fn record_by_primary(&self, primary: u32) -> Option<&CurrentBinding> {
        self.live
            .get(&primary)
            .and_then(|location| self.records.get(&location.record))
    }

    pub(crate) fn is_control_primary(&self, primary: u32) -> bool {
        self.record_by_primary(primary)
            .is_some_and(|record| record.binding.kind == MediaKind::Control)
    }

    pub(crate) fn is_typed_inbound_primary(&self, primary: u32) -> bool {
        self.record_by_primary(primary)
            .is_some_and(|record| !record.outbound)
    }

    pub(crate) fn snapshot(&self) -> Option<RtpConfiguration> {
        if !self.initialized {
            return None;
        }
        let bindings = |outbound| {
            let mut records: Vec<_> = self
                .records
                .values()
                .filter(|record| record.outbound == outbound)
                .collect();
            records.sort_unstable_by_key(|record| record.order);
            records
                .into_iter()
                .map(|record| record.binding.clone())
                .collect()
        };
        Some(RtpConfiguration {
            inbound: bindings(false),
            outbound: bindings(true),
        })
    }
}

fn extension_order(binding: &RtpBinding) -> Box<[usize]> {
    let mut order: Vec<_> = (0..binding.extensions.len()).collect();
    order
        .sort_unstable_by_key(|&index| binding.extensions.get(index).map(|extension| extension.id));
    order.into_boxed_slice()
}

fn validate_binding(
    caps: &RtpCapabilities,
    binding: &RtpBinding,
) -> Result<(), RtpConfigurationError> {
    use RtpConfigurationError as Error;
    if !identifier(&binding.mid)
        || binding.encodings.is_empty()
        || binding.extensions.len() > 64
        || binding.rtcp.cname.is_empty()
        || binding.rtcp.cname.len() > usize::from(u8::MAX)
        || binding
            .rtcp
            .cname
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(Error::Invalid);
    }
    validate_codec(&binding.codec.parameters)?;
    let profile = binding
        .codec
        .parameters
        .validated_profile()
        .ok_or(Error::Unsupported)?;
    if profile.kind() != binding.kind {
        return Err(Error::Invalid);
    }
    if profile == crate::CodecProfile::Opaque {
        let codec = &binding.codec;
        if !matches!(binding.encodings.as_slice(), [encoding] if encoding.rid.is_none())
            || codec.parameters.feedback.contains("nack") != codec.repair_payload_type.is_some()
            || !(96..=125).contains(&codec.payload_type)
            || codec
                .repair_payload_type
                .is_some_and(|pt| !(96..=125).contains(&pt))
        {
            return Err(Error::Invalid);
        }
    }
    if !caps.codecs.iter().any(|supported| {
        let admitted = &supported.parameters;
        let requested = &binding.codec.parameters;
        same_codec_format(admitted, requested)
            && requested.feedback.is_subset(&admitted.feedback)
            && (binding.codec.repair_payload_type.is_none() || supported.repair)
    }) {
        return Err(Error::Unsupported);
    }
    let primary = binding.codec.payload_type;
    if !crate::packet::mux_payload_type(primary)
        || binding
            .codec
            .repair_payload_type
            .is_some_and(|repair| repair == primary || !crate::packet::mux_payload_type(repair))
    {
        return Err(Error::Invalid);
    }
    let mut uris = BTreeSet::new();
    let mut ids = BTreeSet::new();
    for extension in &binding.extensions {
        if extension.id == 0
            || !ids.insert(extension.id)
            || !uris.insert(extension.uri.as_str())
            || !caps.extensions.contains(&extension.uri)
        {
            return Err(Error::Unsupported);
        }
    }
    let has_twcc = crate::negotiation::TWCC_URIS
        .iter()
        .any(|uri| uris.contains(uri));
    let feedback = &binding.codec.parameters.feedback;
    let matches_feedback = match caps.feedback {
        PacketFeedbackKind::TransportWide => has_twcc && feedback.contains("transport-cc"),
        PacketFeedbackKind::Rfc8888 => {
            !has_twcc && !feedback.contains("transport-cc") && feedback.contains("ack ccfb")
        }
    };
    if !uris.contains(MID_EXTENSION) || !matches_feedback {
        return Err(Error::Unsupported);
    }
    let mut rids = BTreeSet::new();
    for encoding in &binding.encodings {
        if encoding.repair.is_some() != binding.codec.repair_payload_type.is_some()
            || encoding
                .rid
                .as_ref()
                .is_some_and(|rid| !identifier(rid) || rid.len() > 32 || !rids.insert(rid))
        {
            return Err(Error::Invalid);
        }
        if encoding.rid.is_some()
            && (!uris.contains(RID_EXTENSION)
                || encoding.repair.is_some() && !uris.contains(REPAIRED_RID_EXTENSION))
        {
            return Err(Error::Unsupported);
        }
    }
    Ok(())
}

fn same_codec_format(left: &RtpCodecParameters, right: &RtpCodecParameters) -> bool {
    (match (&left.name, &right.name) {
        (None, None) => true,
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }) && left.clock_rate == right.clock_rate
        && left.channels == right.channels
        && left.fmtp == right.fmtp
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.+".contains(&b))
}
fn attribute_value(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024 && !value.chars().any(char::is_whitespace)
}
pub(crate) fn av1_profile(fmtp: &BTreeMap<String, String>) -> Option<crate::CodecProfile> {
    fn field(value: &str) -> Option<u8> {
        value
            .bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| value.parse().ok())
            .flatten()
    }

    // AOMedia RTP v1.0.0 §7.2 defaults and AV1 Annex A.3 level indices.
    let mut profile = 0;
    let mut level_idx = 5;
    let mut tier = 0;
    for (key, value) in fmtp {
        match key.as_str() {
            "profile" => profile = field(value).filter(|value| *value <= 2)?,
            "level-idx" => level_idx = field(value).filter(|value| matches!(value, 0..=23 | 31))?,
            "tier" => tier = field(value).filter(|value| *value <= 1)?,
            _ => return None,
        }
    }
    Some(crate::CodecProfile::Av1 {
        profile,
        level_idx,
        tier,
    })
}

fn validate_codec(codec: &RtpCodecParameters) -> Result<(), RtpConfigurationError> {
    let name = codec.name.as_deref().map(str::to_ascii_lowercase);
    if codec.fmtp.len() > 64
        || codec.feedback.len() > 16
        || codec
            .fmtp
            .iter()
            .any(|(k, v)| !identifier(k) || v.len() > 1024 || v.contains(['\r', '\n', ';', '\0']))
        || codec.feedback.iter().any(|f| {
            !matches!(
                f.as_str(),
                "transport-cc" | "ack ccfb" | "nack" | "nack pli" | "ccm fir"
            )
        })
    {
        return Err(RtpConfigurationError::Invalid);
    }
    let supported = match name.as_deref() {
        Some(CONTROL_CODEC) => {
            codec.clock_rate == 90_000
                && codec.channels.is_none()
                && codec.fmtp.is_empty()
                && !codec.feedback.contains("nack pli")
                && !codec.feedback.contains("ccm fir")
        }
        None => {
            matches!(codec.clock_rate, 48_000 | 90_000)
                && codec.channels.is_none()
                && codec.fmtp.is_empty()
                && codec.feedback.contains("ack ccfb")
                && codec.feedback.iter().all(|f| f != "transport-cc")
        }
        Some("opus") => {
            codec.clock_rate == 48000
                && codec.channels == Some(2)
                && !codec.feedback.contains("nack pli")
                && !codec.feedback.contains("ccm fir")
        }
        Some("vp8") => {
            codec.clock_rate == 90000 && codec.channels.is_none() && codec.fmtp.is_empty()
        }
        Some("vp9") => {
            codec.clock_rate == 90000
                && codec.channels.is_none()
                && codec.fmtp.keys().all(|k| k == "profile-id")
                && codec
                    .fmtp
                    .get("profile-id")
                    .is_none_or(|v| matches!(v.as_str(), "0" | "2"))
        }
        Some("av1") => {
            codec.clock_rate == 90000
                && codec.channels.is_none()
                && av1_profile(&codec.fmtp).is_some()
        }
        Some("h264") => {
            codec.clock_rate == 90000
                && codec.channels.is_none()
                && codec
                    .fmtp
                    .get("packetization-mode")
                    .is_some_and(|v| v == "1")
                && codec.fmtp.keys().all(|k| {
                    matches!(
                        k.as_str(),
                        "packetization-mode" | "profile-level-id" | "level-asymmetry-allowed"
                    )
                })
                && codec
                    .fmtp
                    .get("profile-level-id")
                    .is_none_or(|v| v.len() == 6 && v.bytes().all(|b| b.is_ascii_hexdigit()))
                && codec
                    .fmtp
                    .get("level-asymmetry-allowed")
                    .is_none_or(|v| matches!(v.as_str(), "0" | "1"))
        }
        _ => false,
    };
    if !supported {
        return Err(RtpConfigurationError::Unsupported);
    }
    Ok(())
}
