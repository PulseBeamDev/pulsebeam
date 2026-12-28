//! PRODUCTION WIRE CONTRACT — EDIT WITH EXTREME CARE. Changes can break deployed clients, mixed-version nodes, and production traffic. Require compatibility review and wire-vector tests.
//!
//! [FabricPacket v1 §5.3 and Appendix A][rfc]: use authenticated RTP v2 only.
//! RTC checks CSRC bounds, RFC 8285 framing and trailing padding. RTX carries a
//! big-endian u16 OSN before the original codec bytes. Endpoint extension IDs
//! are translated by the installed receive extmap, never by numeric ID alone.
//! The v1 codec owns canonical packing, value validation and the 1152-byte cap.
//!
//! [rfc]: https://github.com/PulseBeamDev/pulsebeam/issues/275

use std::{num::NonZeroU16, time::Instant};

use arrayvec::ArrayVec;
use pulsebeam_core::fabric::{
    Extension, ExtensionKind, ExtensionWidth, Profile,
    media_source::{Anchors, Input, Limits, MediaCopy, MediaIdentity, Position, Rejected},
};
use pulsebeam_rtc::{AuthenticatedRtp, RtpHeader, RtpReceiveCodec, RtpReceiveExtension};

pub use pulsebeam_rtc::RtpExtensionForm as ExtensionForm;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RepairBinding {
    pub ssrc: u32,
    pub payload_type: u8,
}

/// Exact endpoint facts approved by the publication owner for one source
/// incarnation. Callers also qualify packetization, any codec limits and each
/// selected hint for that producer. A replacement has its own primary identity.
pub struct EndpointBinding {
    pub mid: Box<str>,
    pub rid: Option<Box<str>>,
    pub primary_ssrc: u32,
    pub codec: RtpReceiveCodec,
    pub repair: Option<RepairBinding>,
    pub receive_extensions: Box<[RtpReceiveExtension]>,
    pub extension_form: ExtensionForm,
    pub allow_mixed_extensions: bool,
    pub qualified_extensions: ArrayVec<ExtensionKind, 8>,
    /// ACT can only survive if the binding names its capture clock. The first
    /// CSRC takes precedence over the primary SSRC, including on RTX.
    pub capture_clock_ssrc: Option<u32>,
    /// False when stripping a contributing-source list would lose required attribution.
    pub allow_csrc_stripping: bool,
}

impl RepairBinding {
    fn negotiated(
        payload_type: Option<u8>,
        declared_ssrc: Option<u32>,
    ) -> Result<Option<Self>, BindError> {
        match (payload_type, declared_ssrc) {
            (Some(payload_type), Some(ssrc)) => Ok(Some(Self { ssrc, payload_type })),
            (None, None) => Ok(None),
            // The negotiated FID is a binding fact, not an optional packet extension.
            _ => Err(BindError::Encoding),
        }
    }
}

impl EndpointBinding {
    fn matches_repair(&self, payload_type: Option<u8>, declared_ssrc: Option<u32>) -> bool {
        RepairBinding::negotiated(payload_type, declared_ssrc) == Ok(self.repair)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindError {
    Encoding,
    Codec,
    Extensions,
    Limits,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DropReason {
    Binding,
    ExtensionForm,
    DuplicateExtension,
    MissingDependencyDescriptor,
    MissingCaptureTime,
    ProjectionTooLarge,
    InvalidDependencyDescriptor(pulsebeam_core::dd::DdReadError),
    MixerAttribution,
    EmptyMedia,
    PaddingWithDependencyDescriptor,
    RepairPayload,
    InvalidH264Packet,
    Admission(Rejected),
}

pub struct RtpIngress {
    binding: EndpointBinding,
    selected: ArrayVec<(u8, ExtensionKind), 8>,
    profile: Profile,
    identity: MediaIdentity<crate::fabric::SharedPacket>,
    requires_descriptor: bool,
    pub(crate) datagram: bool,
    read_sps_height: bool,
    refreshable: bool,
    emission: crate::fabric::Emission,
}

impl RtpIngress {
    pub(crate) fn bind_local_endpoint(
        profile: Profile,
        binding: pulsebeam_rtc::RtpReceiveBinding<'_>,
    ) -> Option<Self> {
        let mut extensions = ArrayVec::<_, 2>::new();
        if ExtensionKind::AudioLevel.is_permitted_on(profile)
            && binding.receive_extensions.iter().any(|mapping| {
                mapping.uri.as_ref() == AUDIO_LEVEL_URI
                    && matches!(mapping.attributes.as_deref(), None | Some("vad=on"))
            })
        {
            extensions.push(ExtensionKind::AudioLevel);
        }
        if binding.receive_extensions.iter().any(|mapping| {
            pulsebeam_core::dd::URIS.contains(&mapping.uri.as_ref()) && mapping.attributes.is_none()
        }) {
            extensions.push(ExtensionKind::DependencyDescriptor);
        }
        Self::bind_whole(
            profile,
            binding,
            binding.extension_form(),
            &extensions,
            Anchors::default(),
            Self::local_limits()?,
        )
        .ok()
    }

    pub(crate) fn bind_opaque(
        binding: pulsebeam_rtc::RtpReceiveBinding<'_>,
        facts: pulsebeam_proto::state::DataTrack,
    ) -> Option<Self> {
        if binding.primary_codec.clock_rate != facts.clock_rate
            || facts.refreshable && !binding.primary_codec.feedback.pli
        {
            return None;
        }
        let emission = crate::fabric::Emission::opaque(facts)?;
        let permitted: ArrayVec<_, 2> = [
            ExtensionKind::DependencyDescriptor,
            ExtensionKind::AbsoluteCaptureTime,
        ]
        .into_iter()
        .filter(|&kind| emission.includes(kind))
        .collect();
        let mut ingress = Self::bind_whole(
            Profile::Opaque,
            binding,
            binding.extension_form(),
            &permitted,
            Anchors::default(),
            Self::local_limits()?,
        )
        .ok()?;
        if ingress.emission.wire_profile() != emission.wire_profile() {
            return None;
        }
        ingress.binding.capture_clock_ssrc = Some(binding.primary_ssrc);
        ingress.refreshable = facts.refreshable;
        ingress.requires_descriptor = facts.require_descriptor;
        ingress.datagram = super::publisher_clock::DatagramClock::applies(facts);
        ingress.emission = emission;
        Some(ingress)
    }

    /// Bind an encoding that must not deliver media without negotiated DD.
    pub(crate) fn bind_dd_encoding(binding: pulsebeam_rtc::RtpReceiveBinding<'_>) -> Option<Self> {
        let form = binding.extension_form();
        let profile =
            pulsebeam_endpoint::client::rtp::packet_profile(binding.primary_codec.profile?)?;
        if !profile.is_video() {
            return None;
        }
        let mut ingress = Self::bind_whole(
            profile,
            binding,
            form,
            &[ExtensionKind::DependencyDescriptor],
            Anchors::default(),
            Self::local_limits()?,
        )
        .ok()?;
        ingress.require_descriptor().then_some(ingress)
    }

    fn require_descriptor(&mut self) -> bool {
        if !self.emission.includes(ExtensionKind::DependencyDescriptor) {
            return false;
        }
        if self.profile == Profile::Av1 {
            let Some(emission) = self.emission.with_required_av1_dd() else {
                return false;
            };
            self.emission = emission;
        }
        self.requires_descriptor = true;
        true
    }

    pub(crate) fn local_limits() -> Option<Limits> {
        Some(Limits {
            positions: std::num::NonZeroU16::new(crate::fabric::LOCAL_POSITIONS)?,
            max_age: crate::fabric::MAX_AGE,
            max_idle: std::time::Duration::from_secs(2),
        })
    }

    /// Bind an approved core-only whole source to RTC's negotiated facts. The
    /// owner chooses the profile and allowed extension form before forwarding
    /// and must separately authorize the publication for this MID and SSRC.
    pub(crate) fn bind_whole(
        profile: Profile,
        binding: pulsebeam_rtc::RtpReceiveBinding<'_>,
        extension_form: ExtensionForm,
        qualified_extensions: &[ExtensionKind],
        anchors: Anchors,
        limits: Limits,
    ) -> Result<Self, BindError> {
        let repair =
            RepairBinding::negotiated(binding.repair_payload_type, binding.declared_repair_ssrc)?;
        let mut selected = ArrayVec::new();
        for &kind in qualified_extensions {
            selected.try_push(kind).map_err(|_| BindError::Extensions)?;
        }
        let ingress = Self::new(
            EndpointBinding {
                mid: binding.mid.into(),
                rid: binding.rid.map(Into::into),
                primary_ssrc: binding.primary_ssrc,
                codec: binding.primary_codec.clone(),
                repair,
                receive_extensions: binding.receive_extensions.into(),
                extension_form,
                allow_mixed_extensions: binding.allow_mixed_extensions,
                qualified_extensions: selected,
                capture_clock_ssrc: None,
                allow_csrc_stripping: false,
            },
            anchors,
            limits,
        )?;
        if ingress.profile != profile {
            return Err(BindError::Codec);
        }
        Ok(ingress)
    }

    pub fn new(
        binding: EndpointBinding,
        anchors: Anchors,
        limits: Limits,
    ) -> Result<Self, BindError> {
        if binding.mid.is_empty()
            || binding.primary_ssrc == 0
            || binding.codec.payload_type > 127
            || binding.repair.is_some_and(|repair| {
                repair.ssrc == 0
                    || repair.ssrc == binding.primary_ssrc
                    || repair.payload_type > 127
                    || repair.payload_type == binding.codec.payload_type
            })
        {
            return Err(BindError::Encoding);
        }
        let codec = &binding.codec;
        let profile = codec
            .profile
            .and_then(pulsebeam_endpoint::client::rtp::packet_profile)
            .ok_or(BindError::Codec)?;
        if codec.channels != (profile == Profile::Opus).then_some(2)
            || if profile == Profile::Opaque {
                !matches!(codec.clock_rate, 48_000 | 90_000)
            } else {
                codec.clock_rate != profile.clock_rate()
            }
        {
            return Err(BindError::Codec);
        }
        if binding.extension_form == ExtensionForm::Mixed && !binding.allow_mixed_extensions {
            return Err(BindError::Extensions);
        }
        let mut ids = [false; 256];
        let mut selected = ArrayVec::<_, 8>::new();
        for extension in &binding.receive_extensions {
            let id = extension.id;
            let used = ids.get_mut(usize::from(id)).ok_or(BindError::Extensions)?;
            if *used || id == 0 || (binding.extension_form == ExtensionForm::OneByte && id > 14) {
                return Err(BindError::Extensions);
            }
            *used = true;
            let Some(kind) = (!extension.is_encrypted())
                .then(|| extension_kind(extension.uri.as_ref()))
                .flatten()
                .filter(|kind| {
                    kind.is_permitted_on(profile) && binding.qualified_extensions.contains(kind)
                })
            else {
                continue;
            };
            if selected.iter().any(|(_, old)| *old == kind)
                || (kind == ExtensionKind::AudioLevel
                    && !matches!(
                        extension.attributes.as_deref(),
                        None | Some("vad=on" | "vad=off")
                    ))
            {
                return Err(BindError::Extensions);
            }
            selected
                .try_push((id, kind))
                .map_err(|_| BindError::Extensions)?;
        }
        let extensions: ArrayVec<_, 8> = selected.iter().map(|(_, kind)| *kind).collect();
        let emission =
            crate::fabric::Emission::new(profile, &extensions).ok_or(BindError::Extensions)?;
        let identity = MediaIdentity::new(profile, anchors, limits).ok_or(BindError::Limits)?;
        Ok(Self {
            read_sps_height: profile == Profile::H264
                && !binding
                    .receive_extensions
                    .iter()
                    .any(|ext| ext.uri.as_ref() == pulsebeam_core::vla::URI),
            refreshable: binding.codec.feedback.pli,
            binding,
            selected,
            profile,
            identity,
            requires_descriptor: false,
            datagram: false,
            emission,
        })
    }

    pub(crate) fn declared_height(&self, payload: &[u8]) -> Option<u32> {
        self.read_sps_height
            .then(|| pulsebeam_core::h264::declared_height(payload))
            .flatten()
    }

    pub(crate) fn emission(&self) -> crate::fabric::Emission {
        self.emission
    }

    pub(crate) fn shares_ssrc(&self, other: &Self) -> bool {
        let owns = |ssrc| {
            other.binding.primary_ssrc == ssrc
                || other
                    .binding
                    .repair
                    .is_some_and(|repair| repair.ssrc == ssrc)
        };
        owns(self.binding.primary_ssrc)
            || self.binding.repair.is_some_and(|repair| owns(repair.ssrc))
    }

    pub(crate) fn compatible_sibling(&self, other: &Self) -> bool {
        self.binding.mid == other.binding.mid
            && self.binding.codec == other.binding.codec
            && !self.shares_ssrc(other)
            && !matches!((&self.binding.rid, &other.binding.rid), (Some(a), Some(b)) if a == b)
    }

    pub(crate) fn source_encoding(&self) -> Option<crate::fabric::RtpSourceEncoding> {
        Some(crate::fabric::RtpSourceEncoding {
            primary: self.binding.primary_ssrc.into(),
            rid: self
                .binding
                .rid
                .as_deref()
                .map(crate::media::Rid::new)
                .transpose()
                .ok()?,
            payload_type: self.binding.codec.payload_type.into(),
        })
    }

    pub(crate) fn mid(&self) -> Option<crate::media::Mid> {
        crate::media::Mid::new(&self.binding.mid).ok()
    }

    pub(crate) fn repairable(&self) -> bool {
        self.binding.repair.is_some() && self.binding.codec.feedback.nack
    }

    pub(crate) fn refreshable(&self) -> bool {
        self.refreshable
    }

    pub(crate) fn permits_fir(&self) -> bool {
        self.profile.is_video() && self.binding.codec.feedback.fir
    }

    pub(crate) const fn primary_ssrc(&self) -> u32 {
        self.binding.primary_ssrc
    }

    pub(crate) fn is_fenced(&self) -> bool {
        self.identity.is_fenced()
    }

    pub(crate) fn can_replay(&self, position: u64, now: Instant) -> bool {
        self.identity.can_replay(position, now)
    }

    pub(crate) fn admit(
        &mut self,
        input: &MediaIngress<'_>,
        now: pulsebeam_runtime::time::Instant,
        assign_timestamp: impl FnOnce(pulsebeam_runtime::time::Instant, u32) -> u32,
    ) -> Result<
        pulsebeam_core::fabric::media_source::Admission<crate::fabric::SharedPacket>,
        Rejected,
    > {
        input.admit(&mut self.identity, now, |arrival, sample| {
            // Optional DD frames carry one publisher sample, even when
            // fragments are admitted in different turns or recovered by RTX.
            if self.datagram && input.media.has_descriptor() {
                sample
            } else {
                assign_timestamp(arrival, sample)
            }
        })
    }

    pub(crate) fn prepare<'a>(
        &self,
        packet: AuthenticatedRtp<'a>,
    ) -> Result<Option<MediaIngress<'a>>, DropReason> {
        // The receiver may omit all extensions and use a full SRTP tag even
        // when the unseen source primary is reconstructed from RTX.
        if self.profile == Profile::Av1 && !packet.has_current_full_tag_protection() {
            return Err(DropReason::Binding);
        }
        let arrival = packet.arrival;
        let primary_index = if packet.is_repair {
            None
        } else {
            Some(
                packet
                    .authenticated_primary_index()
                    .ok_or(DropReason::Binding)?,
            )
        };
        let protected_bytes = (!packet.is_repair)
            .then(|| packet.protected_bytes())
            .flatten()
            .and_then(|bytes| u16::try_from(bytes).ok())
            .and_then(NonZeroU16::new);
        Ok(self
            .normalize_packet(packet)?
            .map(|(sequence, media)| MediaIngress {
                arrival,
                position: primary_index.map_or(
                    Position::LowSequence(sequence),
                    Position::AuthenticatedPrimary,
                ),
                protected_bytes,
                media,
            }))
    }

    fn normalize_packet<'a>(
        &self,
        packet: AuthenticatedRtp<'a>,
    ) -> Result<Option<(u16, Normalized<'a>)>, DropReason> {
        if packet.mid != self.binding.mid.as_ref()
            || packet
                .rid
                .is_some_and(|rid| Some(rid) != self.binding.rid.as_deref())
            || packet.primary_ssrc != self.binding.primary_ssrc
            || packet.primary_codec != &self.binding.codec
            || !self
                .binding
                .matches_repair(packet.repair_payload_type, packet.declared_repair_ssrc)
            || packet.receive_extensions != self.binding.receive_extensions.as_ref()
            || packet.allow_mixed_extensions != self.binding.allow_mixed_extensions
        {
            return Err(DropReason::Binding);
        }
        self.normalize_encoding(
            Wire {
                header: packet.wire_header(),
                padding: packet.padding_len(),
                first_csrc: packet.first_csrc(),
                extension_profile: packet.extension_profile(),
                is_repair: packet.is_repair,
                payload: packet.wire_payload(),
            },
            packet.wire_extensions(),
        )
    }

    fn normalize_encoding<'a>(
        &self,
        wire: Wire<'a>,
        extensions: impl Iterator<Item = (u8, &'a [u8])>,
    ) -> Result<Option<(u16, Normalized<'a>)>, DropReason> {
        let mut packet = normalize(
            PacketBinding {
                primary: RepairBinding {
                    ssrc: self.binding.primary_ssrc,
                    payload_type: self.binding.codec.payload_type,
                },
                repair: self.binding.repair,
                extension_form: Some(self.binding.extension_form),
                capture_clock_ssrc: self.binding.capture_clock_ssrc,
                allow_csrc_stripping: self.binding.allow_csrc_stripping,
            },
            self.profile,
            &self.selected,
            wire,
            extensions,
        )?;
        if let Some((_, media)) = &mut packet {
            let dd = media.has_descriptor();
            if self.datagram && !dd {
                media.marker = true;
            }
            let capture = media
                .extensions
                .iter()
                .find(|ext| ext.kind == ExtensionKind::AbsoluteCaptureTime)
                .map(|ext| ext.value.len());
            self.emission.check_packet(
                self.requires_descriptor,
                media.payload.len(),
                dd,
                capture,
            )?;
        }
        Ok(packet)
    }
}

impl crate::fabric::Emission {
    pub(crate) fn check_packet(
        self,
        required_dd: bool,
        payload: usize,
        descriptor: bool,
        capture: Option<usize>,
    ) -> Result<(), DropReason> {
        if payload != 0 && required_dd && !descriptor {
            return Err(DropReason::MissingDependencyDescriptor);
        }
        if payload != 0 && self.require_capture_time && capture.is_none() {
            return Err(DropReason::MissingCaptureTime);
        }
        if let Some(limit) = self.portable_bytes
            && pulsebeam_core::rtp_wire::channel::projected_payload_budget(
                limit, descriptor, capture,
            )
            .is_none_or(|n| payload > n)
        {
            return Err(DropReason::ProjectionTooLarge);
        }
        Ok(())
    }
}

pub(crate) struct MediaIngress<'a> {
    arrival: Instant,
    position: Position,
    protected_bytes: Option<NonZeroU16>,
    media: Normalized<'a>,
}

impl MediaIngress<'_> {
    pub(crate) fn is_repair(&self) -> bool {
        self.media.is_repair
    }

    pub(crate) fn input(&self) -> Input<'_> {
        self.media.as_input()
    }

    fn admit(
        &self,
        identity: &mut MediaIdentity<crate::fabric::SharedPacket>,
        now: pulsebeam_runtime::time::Instant,
        assign_timestamp: impl FnOnce(pulsebeam_runtime::time::Instant, u32) -> u32,
    ) -> Result<
        pulsebeam_core::fabric::media_source::Admission<crate::fabric::SharedPacket>,
        Rejected,
    > {
        identity.admit_with(
            now.into(),
            self.arrival,
            self.position,
            self.input(),
            |sequence, packet| {
                let arrival = pulsebeam_runtime::time::Instant::from_std(self.arrival);
                let timestamp = assign_timestamp(arrival, packet.header().timestamp);
                let packet = packet.with_admitted_media_timestamp(timestamp);
                let packet = match self.protected_bytes {
                    Some(bytes) => packet.with_source_protected_bytes(bytes),
                    None => packet,
                };
                crate::fabric::Packet::local(packet, sequence, arrival).into()
            },
            |packet| &packet.image,
        )
    }
}

struct Wire<'a> {
    header: RtpHeader,
    padding: usize,
    first_csrc: Option<u32>,
    extension_profile: Option<u16>,
    is_repair: bool,
    payload: &'a [u8],
}

struct Normalized<'a> {
    target_count: Option<u8>,
    payload: &'a [u8],
    is_repair: bool,
    marker: bool,
    timestamp: u32,
    extensions: ArrayVec<Extension<'a>, 8>,
    extension_width: Option<ExtensionWidth>,
}

impl Normalized<'_> {
    fn has_descriptor(&self) -> bool {
        self.extensions
            .iter()
            .any(|ext| ext.kind == ExtensionKind::DependencyDescriptor)
    }

    fn as_input(&self) -> Input<'_> {
        if self.payload.is_empty() {
            Input::PrimaryPadding
        } else {
            Input::Media(MediaCopy {
                target_count: self.target_count,
                is_repair: self.is_repair,
                marker: self.marker,
                timestamp: self.timestamp,
                payload: self.payload,
                extensions: &self.extensions,
                extension_width: self.extension_width,
            })
        }
    }
}

struct PacketBinding {
    primary: RepairBinding,
    repair: Option<RepairBinding>,
    extension_form: Option<ExtensionForm>,
    capture_clock_ssrc: Option<u32>,
    allow_csrc_stripping: bool,
}

fn normalize<'a>(
    binding: PacketBinding,
    profile: Profile,
    selected: &[(u8, ExtensionKind)],
    wire: Wire<'a>,
    elements: impl Iterator<Item = (u8, &'a [u8])>,
) -> Result<Option<(u16, Normalized<'a>)>, DropReason> {
    if !binding.extension_form.map_or_else(
        || wire.extension_profile.is_none(),
        |form| form.accepts(wire.extension_profile),
    ) {
        return Err(DropReason::ExtensionForm);
    }
    let expected = if wire.is_repair {
        binding.repair.ok_or(DropReason::Binding)?
    } else {
        binding.primary
    };
    if wire.header.ssrc != expected.ssrc || wire.header.payload_type != expected.payload_type {
        return Err(DropReason::Binding);
    }
    if wire.first_csrc.is_some() && !binding.allow_csrc_stripping {
        return Err(DropReason::MixerAttribution);
    }
    let mut target_count = None;
    let mut seen = 0_u16;
    let mut extensions = ArrayVec::<_, 8>::new();
    for (id, value) in elements {
        let Some(&(_, kind)) = selected.iter().find(|(selected, _)| *selected == id) else {
            continue;
        };
        let bit = 1 << kind as u8;
        if seen & bit != 0 {
            return Err(DropReason::DuplicateExtension);
        }
        seen |= bit;
        if kind == ExtensionKind::AbsoluteCaptureTime
            && binding.capture_clock_ssrc != Some(wire.first_csrc.unwrap_or(binding.primary.ssrc))
        {
            continue;
        }
        if kind == ExtensionKind::DependencyDescriptor {
            kind.validate(profile, value)
                .map_err(|error| DropReason::Admission(Rejected::Wire(error)))?;
            target_count = pulsebeam_core::dd::evidence::parse_independent(value)
                .map_err(DropReason::InvalidDependencyDescriptor)?
                .and_then(|dd| dd.attached_structure)
                .map(|structure| structure.decode_target_count);
        }
        extensions
            .try_push(Extension { kind, value })
            .map_err(|_| DropReason::DuplicateExtension)?;
    }
    if wire.payload.is_empty() {
        if wire.padding == 0 {
            return Err(DropReason::EmptyMedia);
        }
        if !wire.is_repair
            && extensions
                .iter()
                .any(|extension| extension.kind == ExtensionKind::DependencyDescriptor)
        {
            return Err(DropReason::PaddingWithDependencyDescriptor);
        }
        for ext in extensions {
            ext.kind
                .validate(profile, ext.value)
                .map_err(|error| DropReason::Admission(Rejected::Wire(error)))?;
        }
        return if wire.is_repair {
            Ok(None)
        } else {
            Ok(Some((
                wire.header.sequence,
                Normalized {
                    target_count: None,
                    payload: &[],
                    is_repair: false,
                    marker: wire.header.marker,
                    timestamp: wire.header.timestamp,
                    extensions: ArrayVec::new(),
                    extension_width: None,
                },
            )))
        };
    }
    let (sequence, payload) = if wire.is_repair {
        pulsebeam_core::packet::split_rtx(wire.payload).ok_or(DropReason::RepairPayload)?
    } else {
        (wire.header.sequence, wire.payload)
    };
    if profile == Profile::H264
        && !pulsebeam_core::h264::valid_mode_one_packet(payload, wire.header.marker)
    {
        return Err(DropReason::InvalidH264Packet);
    }
    Ok(Some((
        sequence,
        Normalized {
            target_count,
            is_repair: wire.is_repair,
            marker: wire.header.marker,
            timestamp: wire.header.timestamp,
            payload,
            extensions,
            extension_width: wire.extension_profile.map(|profile| {
                if profile == 0xbede {
                    ExtensionWidth::One
                } else {
                    ExtensionWidth::Two
                }
            }),
        },
    )))
}

pub(crate) const AUDIO_LEVEL_URI: &str = "urn:ietf:params:rtp-hdrext:ssrc-audio-level";

pub(super) fn extension_kind(uri: &str) -> Option<ExtensionKind> {
    if pulsebeam_core::dd::URIS.contains(&uri) {
        return Some(ExtensionKind::DependencyDescriptor);
    }
    match uri {
        AUDIO_LEVEL_URI => Some(ExtensionKind::AudioLevel),
        pulsebeam_core::rtp_wire::ABS_CAPTURE_TIME_URI => Some(ExtensionKind::AbsoluteCaptureTime),
        "urn:3gpp:video-orientation" => Some(ExtensionKind::VideoOrientation),
        _ => match uri.strip_prefix("http://www.webrtc.org/experiments/rtp-hdrext/")? {
            "video-layers-allocation00" => Some(ExtensionKind::VideoLayersAllocation),
            "video-content-type" => Some(ExtensionKind::VideoContentType),
            "color-space" => Some(ExtensionKind::ColorSpace),
            _ => None,
        },
    }
}

#[cfg(test)]
mod tests;
