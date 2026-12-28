//! Stateless resource and capability validation. The connection owns authority and lifetime.

use alloc::collections::BTreeSet;

use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValidationError {
    Confirmed,
    Identity,
    Settings,
    Binding,
    Format,
    Capability,
}

type Result<T = ()> = core::result::Result<T, ValidationError>;

pub const MAX_SELECTOR_DECLARATIONS: usize = 8;
pub const MAX_SELECTOR_MATCHES: usize = 100;
pub const MAX_SELECTOR_SLICE_MATCHES: usize = 16;

pub(super) fn valid_successor_receipt(receipt: &SuccessorReceipt) -> bool {
    receipt.expires_at_unix_seconds != 0
        && (1..=MAX_SUCCESSOR_RECEIPT_BYTES).contains(&receipt.proof.len())
}

pub fn validate_spec(spec: &ResourceSpec) -> Result {
    let settings = spec.settings.as_ref().ok_or(ValidationError::Settings)?;
    if settings.enabled.is_none() {
        return Err(ValidationError::Settings);
    }
    match spec.declaration.as_ref().ok_or(ValidationError::Binding)? {
        resource_spec::Declaration::Publication(publication) => {
            if !is_application_name(&publication.track_id) || settings.receive.is_some() {
                return Err(ValidationError::Settings);
            }
            match publication.kind.as_ref().ok_or(ValidationError::Binding)? {
                publication_spec::Kind::Audio(audio) => {
                    validate_binding(audio.binding.as_ref(), TrackKind::Audio, true)
                }
                publication_spec::Kind::Video(video) => {
                    validate_binding(video.binding.as_ref(), TrackKind::Video, true)
                }
                publication_spec::Kind::Data(data) => {
                    if !data.opaque.is_some_and(OpaqueOptions::valid) {
                        return Err(ValidationError::Binding);
                    }
                    validate_binding(data.binding.as_ref(), TrackKind::Data, true)
                }
            }
        }
        resource_spec::Declaration::LogicalSubscription(subscription) => {
            let source = subscription
                .source
                .as_ref()
                .ok_or(ValidationError::Identity)?;
            crate::catalog::validate_address(source).map_err(|_| ValidationError::Identity)?;
            let kind = TrackKind::try_from(source.kind).map_err(|_| ValidationError::Binding)?;
            validate_receive_settings(settings, kind)
        }
        resource_spec::Declaration::SubscriptionSelector(selector) => {
            if settings.receive.is_some() {
                return Err(ValidationError::Settings);
            }
            validate_selector(selector)
        }
        resource_spec::Declaration::Subscription(subscription) => {
            if !text(&subscription.publication_id, 128)
                || !is_application_name(&subscription.source_room)
            {
                return Err(ValidationError::Identity);
            }
            let kind =
                TrackKind::try_from(subscription.kind).map_err(|_| ValidationError::Binding)?;
            validate_receive_settings(settings, kind)?;
            validate_binding(subscription.binding.as_ref(), kind, false)
        }
    }
}

fn validate_receive_settings(settings: &ResourceSettings, kind: TrackKind) -> Result {
    match (kind, &settings.receive) {
        (TrackKind::Video | TrackKind::Data, Some(resource_settings::Receive::Video(options))) => {
            validate_video(options)
        }
        (TrackKind::Audio, Some(resource_settings::Receive::Audio(_)))
        | (TrackKind::Data, None) => Ok(()),
        _ => Err(ValidationError::Settings),
    }
}

pub fn is_application_name(value: &str) -> bool {
    (1..=36).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub fn validate_participant(participant: &Participant) -> Result {
    if !is_application_name(&participant.room_id)
        || !is_application_name(&participant.participant_id)
    {
        return Err(ValidationError::Identity);
    }
    Ok(())
}

pub fn validate_track(track: &Track) -> Result {
    if !text(&track.publication_id, 128)
        || !is_application_name(&track.room_id)
        || !is_application_name(&track.participant_id)
        || !is_application_name(&track.track_id)
    {
        return Err(ValidationError::Identity);
    }
    match track.kind.as_ref().ok_or(ValidationError::Format)? {
        track::Kind::Audio(audio) => validate_discovery_format(audio.format.as_ref(), true),
        track::Kind::Video(video) => {
            let format = video.format.as_ref().ok_or(ValidationError::Format)?;
            validate_discovery_format(Some(format), false)?;
            if video.av1_whole_source {
                if format.mime_type != "video/av1" || video.guarantees_video_dd {
                    return Err(ValidationError::Format);
                }
                super::VideoMode::for_format(format, "L1T1")?;
            }
            Ok(())
        }
        track::Kind::Data(data)
            if matches!(data.clock_rate, 48_000 | 90_000)
                && data
                    .portable_bytes
                    .is_none_or(|bytes| super::channel_limit(bytes).is_some())
                && (!data.require_descriptor || data.dependency_descriptor)
                && (!data.require_capture_time || data.capture_time)
                && data.topic_delivery.is_none_or(|hint| {
                    known::<DataDelivery>(hint)
                        && data.clock_rate == 90_000
                        && !data.require_descriptor
                }) =>
        {
            Ok(())
        }
        _ => Err(ValidationError::Format),
    }
}

fn validate_discovery_format(format: Option<&CodecFormat>, audio: bool) -> Result {
    let format = format.ok_or(ValidationError::Format)?;
    if validate_format(format)? != audio {
        return Err(ValidationError::Format);
    }
    Ok(())
}

pub(super) fn validate_selector(selector: &SubscriptionSelectorSpec) -> Result {
    if selector
        .project_id
        .as_deref()
        .is_some_and(|project| !project.starts_with("p_") || !is_application_name(project))
        || [&selector.room, &selector.participant_id, &selector.track_id]
            .into_iter()
            .any(|component| {
                component
                    .as_deref()
                    .is_some_and(|value| !is_application_name(value))
            })
        || selector.kind.is_some_and(|kind| !known::<TrackKind>(kind))
    {
        return Err(ValidationError::Identity);
    }
    Ok(())
}

impl SubscriptionSelectorSpec {
    pub fn matches_address(&self, address: &LogicalSourceAddress) -> bool {
        self.room.as_ref().is_none_or(|room| room == &address.room)
            && self
                .participant_id
                .as_ref()
                .is_none_or(|id| id == &address.participant_id)
            && self.kind.is_none_or(|kind| kind == address.kind)
            && self
                .track_id
                .as_ref()
                .is_none_or(|id| id == &address.track_id)
    }
}

pub(super) fn validate_selector_page(page: &ControlSelectorPage) -> Result {
    let total = page.total as usize;
    if page.cut == 0
        || total > MAX_SELECTOR_MATCHES
        || !(page.status() == SelectorMatchStatus::Complete
            || (page.status() == SelectorMatchStatus::Overflow && total == MAX_SELECTOR_MATCHES))
        || page.matches.len() > MAX_SELECTOR_SLICE_MATCHES
        || (page.offset as usize).saturating_add(page.matches.len()) > total
        || (total != 0 && page.matches.is_empty())
    {
        return Err(ValidationError::Confirmed);
    }
    let mut previous = None;
    for source in &page.matches {
        crate::catalog::validate_address(source).map_err(|_| ValidationError::Identity)?;
        if previous.is_some_and(|last| !precedes(last, source)) {
            return Err(ValidationError::Identity);
        }
        previous = Some(source);
    }
    Ok(())
}

fn precedes(a: &LogicalSourceAddress, b: &LogicalSourceAddress) -> bool {
    fn key(source: &LogicalSourceAddress) -> (&str, &str, i32, &str) {
        (
            &source.room,
            &source.participant_id,
            source.kind,
            &source.track_id,
        )
    }
    key(a) < key(b)
}

pub fn selector_page_matches(
    spec: &ResourceSpec,
    previous: Option<&LogicalSourceAddress>,
    page: &ControlSelectorPage,
) -> bool {
    let Some(resource_spec::Declaration::SubscriptionSelector(selector)) =
        spec.declaration.as_ref()
    else {
        return false;
    };
    (page.total == 0 || spec.settings.as_ref().and_then(|settings| settings.enabled) == Some(true))
        && previous
            .zip(page.matches.first())
            .is_none_or(|(last, first)| precedes(last, first))
        && page
            .matches
            .iter()
            .all(|source| selector.matches_address(source))
}

pub fn matches_source_address(track: &Track, source: &LogicalSourceAddress) -> bool {
    track.room_id == source.room
        && track.participant_id == source.participant_id
        && track.track_id == source.track_id
        && track.kind.as_ref().map(track_kind) == Some(source.kind)
}

fn track_kind(kind: &track::Kind) -> i32 {
    match kind {
        track::Kind::Audio(_) => TrackKind::Audio as i32,
        track::Kind::Video(_) => TrackKind::Video as i32,
        track::Kind::Data(_) => TrackKind::Data as i32,
    }
}

fn validate_video(options: &VideoReceiveOptions) -> Result {
    if !range(options.max_height, 1, 16384)
        || !range(options.min_height, 1, 16384)
        || !range(options.min_fps, 1, 240)
        || !range(options.priority, 1, 255)
        || !range(options.decode_target, 0, 31)
        || matches!((options.min_height, options.max_height), (Some(min), Some(max)) if min > max)
    {
        return Err(ValidationError::Settings);
    }
    Ok(())
}

fn validate_binding(binding: Option<&TrackBinding>, kind: TrackKind, publication: bool) -> Result {
    match binding.and_then(|b| b.transport.as_ref()) {
        Some(track_binding::Transport::Sctp(sctp))
            if kind == TrackKind::Data && sctp.rtp_scope().is_some() =>
        {
            Ok(())
        }
        Some(track_binding::Transport::Rtp(rtp)) => validate_rtp(rtp, kind, publication),
        _ => Err(ValidationError::Binding),
    }
}

/// Checks a complete wire binding, not backend capabilities or congestion-control policy.
pub fn validate_rtp(rtp: &RtpParameters, kind: TrackKind, publication: bool) -> Result {
    validate_rtp_envelope(rtp, kind, publication)?;
    let repair = rtp
        .codec
        .as_ref()
        .is_some_and(|codec| codec.rtx_payload_type.is_some());
    if rtp
        .encodings
        .iter()
        .any(|encoding| encoding.ssrc.is_none() || encoding.rtx_ssrc.is_some() != repair)
        || rtp
            .rtcp
            .as_ref()
            .is_none_or(|rtcp| !transport_text(&rtcp.cname, 256))
    {
        return Err(ValidationError::Binding);
    }
    Ok(())
}

pub fn opaque_extension(uri: &str) -> bool {
    [
        RtpHeaderExtensionType::RtpHeaderExtensionMid,
        RtpHeaderExtensionType::RtpHeaderExtensionWebRtcDependencyDescriptor,
        RtpHeaderExtensionType::RtpHeaderExtensionAbsoluteCaptureTime,
    ]
    .iter()
    .any(|kind| kind.as_str() == uri)
}

pub fn is_opaque_rtp(binding: Option<&TrackBinding>) -> bool {
    let Some(track_binding::Transport::Rtp(rtp)) =
        binding.and_then(|binding| binding.transport.as_ref())
    else {
        return false;
    };
    matches!(
        rtp.codec.as_ref().and_then(|codec| codec.format.as_ref()),
        Some(rtp_codec_parameters::Format::OpaqueClockRate(_))
    )
}

/// Checks known RTP fields without granting admission for missing SSRCs or CNAME.
/// Use `validate_rtp` before admitting a wire binding.
pub fn validate_rtp_envelope(rtp: &RtpParameters, kind: TrackKind, publication: bool) -> Result {
    if !mid(&rtp.mid)
        || rtp.encodings.is_empty()
        || rtp.encodings.len() > if publication { 4 } else { 1 }
        || rtp.header_extensions.len() > 16
    {
        return Err(ValidationError::Binding);
    }
    let codec = rtp.codec.as_ref().ok_or(ValidationError::Binding)?;
    if !codec.payload_type.is_some_and(mux_payload_type)
        || codec
            .rtx_payload_type
            .is_some_and(|rtx| !mux_payload_type(rtx) || Some(rtx) == codec.payload_type)
        || !unique_text(&codec.feedback, 32, 128)
    {
        return Err(ValidationError::Binding);
    }
    let format = codec.format.as_ref().ok_or(ValidationError::Format)?;
    let audio = kind == TrackKind::Audio;
    if kind == TrackKind::Data {
        let repair = codec.rtx_payload_type.is_some();
        if !matches!(
            format,
            rtp_codec_parameters::Format::OpaqueClockRate(48_000 | 90_000)
        ) || !codec.feedback.iter().any(|item| item == "ack ccfb")
            || repair
                != codec
                    .feedback
                    .iter()
                    .any(|item| item == RtcpFeedback::Nack.as_str())
            || codec.feedback.iter().any(|item| {
                item != "ack ccfb"
                    && item != RtcpFeedback::Nack.as_str()
                    && item != RtcpFeedback::NackPli.as_str()
            })
            || rtp.encodings.len() != 1
            || rtp
                .header_extensions
                .iter()
                .any(|mapping| !opaque_extension(&mapping.uri))
            || rtp
                .encodings
                .iter()
                .any(|encoding| !encoding.rid.is_empty() || encoding.scalability_mode.is_some())
        {
            return Err(ValidationError::Format);
        }
    } else if !matches!(kind, TrackKind::Audio | TrackKind::Video)
        || validate_format(codec.media_format().ok_or(ValidationError::Format)?)? != audio
        || audio && video_feedback(&codec.feedback)
    {
        return Err(ValidationError::Format);
    }
    let mut ids = BTreeSet::new();
    let mut types = BTreeSet::new();
    for extension in &rtp.header_extensions {
        if !(1..=255).contains(&extension.id)
            || super::sdp::extension_uri(&extension.uri).is_err()
            || !ids.insert(extension.id)
            || !types.insert(extension.uri.as_str())
        {
            return Err(ValidationError::Binding);
        }
    }
    if !types.contains(RtpHeaderExtensionType::RtpHeaderExtensionMid.as_str()) {
        return Err(ValidationError::Binding);
    }
    let mut ssrcs = BTreeSet::new();
    let mut rids = BTreeSet::new();
    for encoding in &rtp.encodings {
        if encoding.require_descriptor
            && (!publication
                || kind != TrackKind::Video
                || encoding.scalability_mode.is_some()
                || !types.contains(
                    RtpHeaderExtensionType::RtpHeaderExtensionWebRtcDependencyDescriptor.as_str(),
                ))
            || encoding.ssrc.is_some_and(|ssrc| !ssrcs.insert(ssrc))
            || encoding.rtx_ssrc.is_some() && codec.rtx_payload_type.is_none()
            || encoding.rtx_ssrc.is_some_and(|ssrc| !ssrcs.insert(ssrc))
            || encoding
                .scalability_mode
                .as_ref()
                .is_some_and(|v| audio || !text(v, 64))
            || !encoding.rid.is_empty()
                && (!rid(&encoding.rid)
                    || !rids.insert(&encoding.rid)
                    || !types.contains(RtpHeaderExtensionType::RtpHeaderExtensionRid.as_str())
                    || codec.rtx_payload_type.is_some()
                        && !types.contains(
                            RtpHeaderExtensionType::RtpHeaderExtensionRepairedRid.as_str(),
                        ))
        {
            return Err(ValidationError::Binding);
        }
    }
    let rtcp = rtp.rtcp.as_ref().ok_or(ValidationError::Binding)?;
    if !rtcp.cname.is_empty() && !transport_text(&rtcp.cname, 256) {
        return Err(ValidationError::Binding);
    }
    Ok(())
}

/// Compare immutable declarations of validated specs, independently of settings.
/// This is identity equality, never source/receiver codec compatibility.
pub fn declarations_equivalent(left: &ResourceSpec, right: &ResourceSpec) -> bool {
    use publication_spec::Kind;
    use resource_spec::Declaration;
    match (&left.declaration, &right.declaration) {
        (Some(Declaration::Publication(left)), Some(Declaration::Publication(right))) => {
            left.track_id == right.track_id
                && match (&left.kind, &right.kind) {
                    (Some(Kind::Audio(left)), Some(Kind::Audio(right))) => {
                        bindings_equivalent(left.binding.as_ref(), right.binding.as_ref())
                    }
                    (Some(Kind::Video(left)), Some(Kind::Video(right))) => {
                        bindings_equivalent(left.binding.as_ref(), right.binding.as_ref())
                    }
                    (Some(Kind::Data(left)), Some(Kind::Data(right))) => {
                        left.opaque == right.opaque
                            && bindings_equivalent(left.binding.as_ref(), right.binding.as_ref())
                    }
                    _ => false,
                }
        }
        (Some(Declaration::Subscription(left)), Some(Declaration::Subscription(right))) => {
            left.publication_id == right.publication_id
                && left.kind == right.kind
                && left.source_room == right.source_room
                && bindings_equivalent(left.binding.as_ref(), right.binding.as_ref())
        }
        (
            Some(Declaration::LogicalSubscription(left)),
            Some(Declaration::LogicalSubscription(right)),
        ) => left == right,
        (
            Some(Declaration::SubscriptionSelector(left)),
            Some(Declaration::SubscriptionSelector(right)),
        ) => left == right,
        _ => false,
    }
}

/// Full mutable equality for validated settings, including documented defaults.
pub fn settings_equivalent(left: &ResourceSettings, right: &ResourceSettings) -> bool {
    use resource_settings::Receive;
    left.enabled == right.enabled
        && match (&left.receive, &right.receive) {
            (Some(Receive::Video(left)), Some(Receive::Video(right))) => {
                left.max_height == right.max_height
                    && left.min_height == right.min_height
                    && left.min_fps == right.min_fps
                    && left.priority.unwrap_or(1) == right.priority.unwrap_or(1)
                    && left.decode_target == right.decode_target
            }
            _ => left.receive == right.receive,
        }
}

/// Identity equality of validated bindings, independently of mutable settings.
pub fn bindings_equivalent(left: Option<&TrackBinding>, right: Option<&TrackBinding>) -> bool {
    use track_binding::Transport;
    match (
        left.and_then(|v| v.transport.as_ref()),
        right.and_then(|v| v.transport.as_ref()),
    ) {
        (Some(Transport::Sctp(left)), Some(Transport::Sctp(right))) => left == right,
        (Some(Transport::Rtp(left)), Some(Transport::Rtp(right))) => {
            left.mid == right.mid
                && left.rtcp == right.rtcp
                && left.encodings == right.encodings
                && same_members(&left.header_extensions, &right.header_extensions)
                && match (&left.codec, &right.codec) {
                    (Some(left), Some(right)) => {
                        left.payload_type == right.payload_type
                            && left.rtx_payload_type == right.rtx_payload_type
                            && same_members(&left.feedback, &right.feedback)
                            && match (&left.format, &right.format) {
                                (
                                    Some(rtp_codec_parameters::Format::Media(left)),
                                    Some(rtp_codec_parameters::Format::Media(right)),
                                ) => formats_equivalent(left, right),
                                (
                                    Some(rtp_codec_parameters::Format::OpaqueClockRate(left)),
                                    Some(rtp_codec_parameters::Format::OpaqueClockRate(right)),
                                ) => left == right,
                                _ => false,
                            }
                    }
                    _ => false,
                }
        }
        _ => false,
    }
}

fn same_members<T: PartialEq>(left: &[T], right: &[T]) -> bool {
    left.len() == right.len() && left.iter().all(|value| right.contains(value))
}

/// Default-normalized transport equality, not directional codec compatibility.
pub fn formats_equivalent(left: &CodecFormat, right: &CodecFormat) -> bool {
    left.mime_type == right.mime_type
        && left.clock_rate == right.clock_rate
        && left.channels == right.channels
        && super::format::normalized_parameters(left) == super::format::normalized_parameters(right)
}

/// Compare an announced source with an independently negotiated RTP receiver.
/// This does not prove binding identity or support for an unnegotiated local format.
pub fn rtp_receiver_compatible(source: &CodecFormat, receiver: &CodecFormat) -> bool {
    if formats_equivalent(source, receiver) {
        return true;
    }
    // RFC 7587 §6.1: stereo is a preference, not a different payload format.
    // Limit this to the two supported Opus envelopes, including their packet-time settings.
    if source.mime_type != "audio/opus" || receiver.mime_type != "audio/opus" {
        return false;
    }
    let matches = |actual: &CodecFormat, expected: &CodecFormat| {
        actual.clock_rate == expected.clock_rate
            && actual.channels == expected.channels
            && same_members(&expected.parameters, &actual.parameters)
    };
    let stock = CodecFormat::stock_opus();
    let stereo = CodecFormat::stereo_opus();
    (matches(source, &stock) && matches(receiver, &stereo))
        || (matches(source, &stereo) && matches(receiver, &stock))
}

/// Check an explicit video request against the negotiated format and its advertised modes.
pub fn negotiated_video_mode(
    format: &CodecFormat,
    capability: &RtpCodecCapability,
    requested: &str,
) -> core::result::Result<VideoMode, ValidationError> {
    if !capability
        .format
        .as_ref()
        .is_some_and(|supported| formats_equivalent(format, supported))
        || !capability
            .scalability_modes
            .iter()
            .any(|mode| mode == requested)
    {
        return Err(ValidationError::Capability);
    }
    VideoMode::for_format(format, requested)
}

/// Validates a description without granting codec support. True means audio.
pub fn validate_format(format: &CodecFormat) -> Result<bool> {
    let (media, name) = format
        .mime_type
        .split_once('/')
        .ok_or(ValidationError::Format)?;
    let audio = match media {
        "audio" => true,
        "video" => false,
        _ => return Err(ValidationError::Format),
    };
    if !parameter_name(name)
        || format.clock_rate == 0
        || format
            .channels
            .is_some_and(|channels| !audio || channels == 0)
        || format.parameters.len() > 32
    {
        return Err(ValidationError::Format);
    }
    let mut names = BTreeSet::new();
    for parameter in &format.parameters {
        if !parameter_name(&parameter.name)
            || !names.insert(&parameter.name)
            || parameter.value.len() > 1024
            || parameter.value.chars().any(|c| c.is_control() || c == ';')
        {
            return Err(ValidationError::Format);
        }
    }
    match format.parse_known_codec()? {
        Some(codec_format::Codec::Opus(opus))
            if !range(opus.max_average_bitrate_bps, 6000, 510000)
                || !range(opus.max_playback_rate_hz, 8000, 48000)
                || !range(opus.max_capture_rate_hz, 8000, 48000)
                || !range(opus.min_packet_time_ms, 3, 120) =>
        {
            Err(ValidationError::Format)
        }
        _ => Ok(audio),
    }
}

fn parameter_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_+.".contains(&byte)
        })
}

pub fn validate_capabilities(caps: &RtpCapabilities) -> Result {
    if caps.codecs.len() > 32
        || !unique_text(&caps.header_extensions, 64, 256)
        || caps
            .header_extensions
            .iter()
            .any(|uri| super::sdp::extension_uri(uri).is_err())
        || !unique_text(&caps.rtcp_modes, 16, 64)
    {
        return Err(ValidationError::Capability);
    }
    for (index, codec) in caps.codecs.iter().enumerate() {
        let format = codec.format.as_ref().ok_or(ValidationError::Capability)?;
        let audio = validate_format(format)?;
        if !unique_text(&codec.feedback, 32, 128)
            || !unique_text(&codec.scalability_modes, 40, 64)
            || audio && !codec.scalability_modes.is_empty()
            || audio && video_feedback(&codec.feedback)
            || caps
                .codecs
                .iter()
                .take(index)
                .filter_map(|prior| prior.format.as_ref())
                .any(|prior| formats_equivalent(prior, format))
        {
            return Err(ValidationError::Capability);
        }
    }
    Ok(())
}

fn unique_text(values: &[alloc::string::String], max: usize, bytes: usize) -> bool {
    values.len() <= max
        && values.iter().enumerate().all(|(index, value)| {
            text(value, bytes)
                && !value.chars().any(char::is_control)
                && !values.iter().take(index).any(|prior| prior == value)
        })
}

fn video_feedback(feedback: &[alloc::string::String]) -> bool {
    feedback.iter().any(|value| {
        matches!(
            RtcpFeedback::try_from(value.as_str()),
            Ok(RtcpFeedback::NackPli | RtcpFeedback::CcmFir)
        )
    })
}

fn known<E: TryFrom<i32>>(value: i32) -> bool {
    value != 0 && E::try_from(value).is_ok()
}
fn range(value: Option<u32>, min: u32, max: u32) -> bool {
    value.is_none_or(|v| (min..=max).contains(&v))
}
pub(crate) const fn mux_payload_type(pt: u32) -> bool {
    matches!(pt, 0..=63 | 96..=127)
}
fn text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max
}
fn transport_text(value: &str, max: usize) -> bool {
    text(value, max) && value.chars().all(|c| !c.is_whitespace() && !c.is_control())
}

fn mid(value: &str) -> bool {
    text(value, 32)
        && value.bytes().all(|b| {
            matches!(b,
        0x21 | 0x23..=0x27 | 0x2a..=0x2b | 0x2d..=0x2e
        | 0x30..=0x39 | 0x41..=0x5a | 0x5e..=0x7e)
        })
}

fn rid(value: &str) -> bool {
    text(value, 16)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[cfg(test)]
mod tests;
