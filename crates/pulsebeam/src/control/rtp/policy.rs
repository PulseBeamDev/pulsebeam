use super::{Admission, fabric_profile, publication_binding, receiving_binding};
use crate::entity::TrackId;
use crate::media::{Mid, Rid};
use crate::participant::policy::{ReceiverRtpConfiguration, VideoPolicy};
use crate::track::Track;
use pulsebeam_proto::state::{self as wire, resource_spec};
use pulsebeam_rtc::MediaKind;

pub(crate) fn publication(
    spec: &wire::ResourceSpec,
    rtp: Admission<'_>,
    enabled: bool,
) -> Result<crate::control::native::RtpPublication, wire::FailureCode> {
    use crate::control::native::{RtpPublication, data_lane, track_kind};
    use wire::FailureCode::Unsupported;
    let Some(resource_spec::Declaration::Publication(publication)) = &spec.declaration else {
        return Err(Unsupported);
    };
    let (kind, binding, byte_record_lane) = match publication.kind.as_ref().ok_or(Unsupported)? {
        wire::publication_spec::Kind::Audio(audio) => {
            (wire::TrackKind::Audio, &audio.binding, None)
        }
        wire::publication_spec::Kind::Video(video) => {
            (wire::TrackKind::Video, &video.binding, None)
        }
        wire::publication_spec::Kind::Data(data) => (
            wire::TrackKind::Data,
            &data.binding,
            Some(data_lane(data.delivery)?),
        ),
    };
    let Some(wire::track_binding::Transport::Rtp(parameters)) = binding
        .as_ref()
        .and_then(|binding| binding.transport.as_ref())
    else {
        return Err(Unsupported);
    };
    let track_id =
        TrackId::new(&publication.track_id).map_err(|_| wire::FailureCode::InvalidConfiguration)?;
    let binding = publication_binding(parameters, kind, rtp.capabilities)?;
    // Layered RTC publication requires negotiated dependency metadata.
    let dependency_descriptor = parameters
        .header_extensions
        .iter()
        .any(|extension| pulsebeam_core::dd::URIS.contains(&extension.uri.as_str()));
    use pulsebeam_core::fabric::Profile;
    let profile =
        fabric_profile(&binding.codec.parameters).ok_or(wire::FailureCode::Unsupported)?;
    if binding.encodings.len() != 1
        || kind == wire::TrackKind::Audio
            && binding
                .encodings
                .first()
                .is_some_and(|encoding| encoding.rid.is_some())
        || parameters.encodings.iter().any(|encoding| {
            let mode = encoding.scalability_mode.as_deref();
            if profile == Profile::Vp9 && mode.is_some() {
                return !dependency_descriptor || !spatial_dd_mode(mode);
            }
            mode.is_some_and(|mode| {
                mode != wire::RtpScalabilityMode::L1t1.as_str()
                    && !(dependency_descriptor
                        && (profile == Profile::H264
                            && mode == wire::RtpScalabilityMode::L1t3.as_str()
                            || profile == Profile::Av1 && spatial_dd_mode(Some(mode))))
            })
        })
    {
        return Err(wire::FailureCode::Unsupported);
    }
    let fabric_dd_video = kind == wire::TrackKind::Video
        && parameters.encodings.iter().any(|encoding| {
            encoding.require_descriptor
                || encoding
                    .scalability_mode
                    .as_deref()
                    .is_some_and(|mode| mode != wire::RtpScalabilityMode::L1t1.as_str())
        });
    Ok(RtpPublication {
        track_id,
        kind: track_kind(kind as i32).ok_or(Unsupported)?,
        profile,
        binding: rtp.compile(binding)?,
        format: parameters
            .codec
            .as_ref()
            .and_then(|codec| codec.media_format().cloned()),
        byte_record_lane,
        fabric_dd_video,
        enabled,
    })
}

fn spatial_dd_mode(mode: Option<&str>) -> bool {
    mode.is_some_and(|mode| super::spatial_dd_modes().any(|spatial| mode == spatial.as_str()))
}

pub(crate) fn receiver(
    spec: &wire::ResourceSpec,
    source: &Track,
    rtp: Admission<'_>,
) -> Result<ReceiverRtpConfiguration, wire::FailureCode> {
    let Some(resource_spec::Declaration::Subscription(subscription)) = &spec.declaration else {
        return Err(wire::FailureCode::InvalidConfiguration);
    };
    let Some(wire::track_binding::Transport::Rtp(parameters)) = subscription
        .binding
        .as_ref()
        .and_then(|binding| binding.transport.as_ref())
    else {
        return Err(wire::FailureCode::Incompatible);
    };
    let kind = wire::TrackKind::try_from(subscription.kind)
        .map_err(|_| wire::FailureCode::InvalidConfiguration)?;
    let binding = receiving_binding(parameters, kind, rtp.capabilities)?;
    let profile =
        fabric_profile(&binding.codec.parameters).ok_or(wire::FailureCode::Unsupported)?;
    let [encoding] = binding.encodings.as_slice() else {
        return Err(wire::FailureCode::InvalidConfiguration);
    };
    let primary = encoding.primary.into();
    let rid = encoding
        .rid
        .as_deref()
        .map(Rid::new)
        .transpose()
        .map_err(|_| wire::FailureCode::Unsupported)?;
    if matches!(source, Track::Audio(_))
        && (profile != pulsebeam_core::fabric::Profile::Opus || encoding.rid.is_some())
    {
        return Err(wire::FailureCode::Unsupported);
    }
    let format = parameters
        .codec
        .as_ref()
        .and_then(wire::RtpCodecParameters::media_format);
    let source_format = match source {
        Track::Audio(audio) if kind == wire::TrackKind::Audio => audio.format.as_ref(),
        Track::Video(video) if kind == wire::TrackKind::Video => video.format.as_ref(),
        Track::Data(data)
            if kind == wire::TrackKind::Data
                && data.facts.clock_rate == binding.codec.parameters.clock_rate
                && !data.facts.require_descriptor =>
        {
            None
        }
        _ => return Err(wire::FailureCode::Unsupported),
    };
    if kind != wire::TrackKind::Data
        && source_format
            .zip(format)
            .is_none_or(|(source, format)| !wire::validation::formats_equivalent(source, format))
    {
        return Err(wire::FailureCode::Incompatible);
    }
    let selected = matches!(source, Track::Video(video) if video.guarantees_video_dd);
    if selected
        && (encoding.repair.is_none()
            || !binding
                .extensions
                .iter()
                .any(|extension| pulsebeam_core::dd::URIS.contains(&extension.uri.as_str())))
    {
        return Err(wire::FailureCode::Incompatible);
    }
    let video = receiver_settings(binding.kind, spec)?;
    if !selected && video.is_some_and(|options| options.exact_target.is_some()) {
        return Err(wire::FailureCode::Unsupported);
    }
    let require_exact_fid = !selected && profile == pulsebeam_core::fabric::Profile::Av1;
    if require_exact_fid
        && video.as_ref().is_some_and(|options| {
            options.height_ceiling.is_some()
                || options.minimum_height != 0
                || options.minimum_fps != 0
        })
    {
        return Err(wire::FailureCode::Unsupported);
    }
    let mid = Mid::new(&binding.mid).map_err(|_| wire::FailureCode::Unsupported)?;
    let payload_type = binding.codec.payload_type.into();
    let kind = binding.kind;
    Ok(ReceiverRtpConfiguration {
        require_exact_fid,
        profile,
        binding: rtp.compile(binding)?,
        mid,
        rid,
        primary,
        payload_type,
        kind,
        video,
    })
}

pub(crate) fn receiver_settings(
    kind: MediaKind,
    spec: &wire::ResourceSpec,
) -> Result<Option<VideoPolicy>, wire::FailureCode> {
    let receive = spec
        .settings
        .as_ref()
        .and_then(|settings| settings.receive.as_ref());
    if let Some(receive) = receive {
        match receive {
            wire::resource_settings::Receive::Audio(_) if kind == MediaKind::Audio => {}
            wire::resource_settings::Receive::Video(_) if kind == MediaKind::Video => {}
            _ => return Err(wire::FailureCode::Unsupported),
        }
    }
    if kind != MediaKind::Video {
        return Ok(None);
    }
    let options = match receive {
        Some(wire::resource_settings::Receive::Video(video)) => *video,
        _ => wire::VideoReceiveOptions::default(),
    };
    let exact_target = options
        .decode_target
        .map(|index| {
            u8::try_from(index)
                .ok()
                .and_then(pulsebeam_core::dd::evidence::DecodeTarget::new)
                .ok_or(wire::FailureCode::InvalidConfiguration)
        })
        .transpose()?;
    Ok(Some(VideoPolicy {
        exact_target,
        height_ceiling: options.max_height,
        minimum_height: options.min_height.unwrap_or(0),
        minimum_fps: options.min_fps.unwrap_or(0),
        priority: options.priority.unwrap_or(1),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire::RtpHeaderExtensionType as Extension;

    #[test]
    fn h264_rejects_multiple_encodings_even_with_dd() {
        let capabilities = super::super::capabilities();
        let publish = |encodings: usize, dd: bool| {
            let mut extensions = vec![
                Extension::RtpHeaderExtensionMid,
                Extension::RtpHeaderExtensionTransportCcDraft01,
                Extension::RtpHeaderExtensionRid,
            ];
            if dd {
                extensions.push(Extension::RtpHeaderExtensionDependencyDescriptor);
            }
            let rtp = wire::RtpParameters {
                mid: "camera".into(),
                extmap_allow_mixed: None,
                codec: Some(wire::RtpCodecParameters {
                    payload_type: Some(96),
                    rtx_payload_type: None,
                    format: capabilities.codecs[1].format.clone().map(Into::into),
                    feedback: vec![wire::RtcpFeedback::TransportCc.into()],
                }),
                header_extensions: extensions
                    .into_iter()
                    .zip(1..)
                    .map(|(extension, id)| wire::RtpHeaderExtensionParameters {
                        id,
                        uri: extension.into(),
                    })
                    .collect(),
                encodings: (1..=u32::try_from(encodings).unwrap())
                    .map(|ssrc| wire::RtpEncodingParameters {
                        ssrc: Some(ssrc),
                        rid: format!("v{ssrc}"),
                        ..Default::default()
                    })
                    .collect(),
                rtcp: Some(wire::RtcpParameters {
                    cname: "camera".into(),
                    reduced_size: true,
                }),
            };
            let spec = wire::ResourceSpec {
                settings: None,
                declaration: Some(resource_spec::Declaration::Publication(
                    wire::PublicationSpec {
                        track_id: "camera".into(),
                        kind: Some(wire::publication_spec::Kind::Video(
                            wire::VideoPublication {
                                binding: Some(wire::TrackBinding {
                                    transport: Some(wire::track_binding::Transport::Rtp(rtp)),
                                }),
                            },
                        )),
                    },
                )),
            };
            publication(&spec, Admission::fixture(&capabilities), true).map(|plan| plan.binding)
        };
        assert_eq!(publish(1, false).unwrap().description().encodings.len(), 1);
        assert_eq!(publish(1, true).unwrap().description().encodings.len(), 1);
        for dd in [false, true] {
            assert_eq!(publish(2, dd).unwrap_err(), wire::FailureCode::Unsupported);
        }
    }
}
