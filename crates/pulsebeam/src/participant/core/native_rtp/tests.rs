use super::*;
use pulsebeam_proto::state::resource_spec;
mod receiver;
use crate::participant::core::native_data::tests::{
    NativeParticipant, participant_with_capabilities, resource,
};
use pulsebeam_endpoint::client::native::track_descriptor;

fn keyframe(ssrc: u32, first: u16, now: Instant) -> impl Iterator<Item = pulsebeam_rtc::RtpPacket> {
    use crate::rtp::h264::test_utils::{idr_fu_a, stap_a};
    [
        stap_a(&[(7, 24), (8, 6)]),
        idr_fu_a(true, false, 1100),
        idr_fu_a(false, true, 1100),
    ]
    .into_iter()
    .zip(first..)
    .map(move |(payload, sequence)| pulsebeam_rtc::RtpPacket {
        position: sequence.into(),
        arrival: now.into(),
        header: pulsebeam_rtc::RtpHeader {
            sequence,
            timestamp: u32::from(first) * 1000,
            ssrc,
            payload_type: 96,
            marker: sequence == first + 2,
        },
        payload: payload.into(),
        extensions: Vec::new(),
    })
}

impl Connection {
    // Begin at the endpoint commitment boundary, without advertising an
    // unqualified row in either Native control or peer negotiation.
    pub(in crate::participant::core) fn committed_picture_fixture(
        &mut self,
        binding: CompiledRtpBinding,
        row: pulsebeam_core::fabric::Profile,
    ) -> Track {
        self.transport
            .update_compiled_rtp(CompiledRtpConfigurationPatch {
                inbound: vec![binding.clone()],
                ..Default::default()
            })
            .unwrap();
        let id = entity::fixture_publication(self.connection_id, TrackKind::Video, "camera");
        let meta = track::TrackMeta {
            room: self.scope.joined_room().unwrap(),
            id,
            origin: self.participant_id,
            connection_id: self.connection_id,
            track_id: None,
        };
        let description = binding.description();
        let ranked = track::RankedEncodings::ssrcs(
            description
                .encodings
                .iter()
                .map(|encoding| (encoding.primary.into(), encoding.rid.as_deref())),
        )
        .unwrap();
        let (slot, track) = self
            .upstream
            .insert_managed_track(|| track::new_layered_encodings(meta, None, ranked))
            .unwrap();
        self.native_rtp.register(
            resource(1),
            Mid::new(&description.mid).unwrap(),
            RtpPublication {
                authority: pulsebeam_core::fabric::cutoff::Lease::new(
                    crate::entity::fixture_authorization_expiry(),
                ),
                profile: pulsebeam_endpoint::client::native::PublicationProfile::Pictures(row),
                pictures: None,
                track: track.clone(),
                slot: Some(slot),
                binding,
                described: false,
                enabled: true,
                demanded: false,
                retiring: false,
                lifetime: None,
            },
        );
        track
    }
}

fn opus() -> wire::CodecFormat {
    wire::CodecFormat::from(wire::codec_format::Codec::Opus(
        wire::OpusParameters::default(),
    ))
}

fn capabilities() -> wire::RtpCapabilities {
    let video = pulsebeam_endpoint::client::rtp::capabilities()
        .codecs
        .into_iter()
        .find(|codec| {
            matches!(
                codec
                    .format
                    .as_ref()
                    .and_then(wire::CodecFormat::known_codec),
                Some(wire::codec_format::Codec::H264(_))
            )
        })
        .unwrap();
    wire::RtpCapabilities {
        codecs: vec![
            wire::RtpCodecCapability {
                format: Some(opus()),
                feedback: vec![wire::RtcpFeedback::TransportCc.as_str().into()],
                rtx_supported: false,
                scalability_modes: vec![],
            },
            video,
        ],
        header_extensions: vec![
            wire::RtpHeaderExtensionType::RtpHeaderExtensionMid
                .as_str()
                .into(),
            wire::RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01
                .as_str()
                .into(),
            wire::RtpHeaderExtensionType::RtpHeaderExtensionDependencyDescriptor
                .as_str()
                .into(),
            wire::RtpHeaderExtensionType::RtpHeaderExtensionAudioLevel
                .as_str()
                .into(),
        ],
        rtcp_modes: vec![wire::RtcpMode::Compound.as_str().into()],
    }
}

fn spec(enabled: bool) -> wire::ResourceSpec {
    wire::ResourceSpec {
        settings: Some(wire::ResourceSettings { enabled: Some(enabled), receive: None }),
        declaration: Some(resource_spec::Declaration::Publication(wire::PublicationSpec {
            track_id: "microphone".into(),
            kind: Some(wire::publication_spec::Kind::Audio(wire::AudioPublication {
                binding: Some(wire::TrackBinding { transport: Some(wire::track_binding::Transport::Rtp(wire::RtpParameters {
                    extmap_allow_mixed: None,
                    mid: "mic".into(),
                    codec: Some(wire::RtpCodecParameters { payload_type: Some(111), rtx_payload_type: None, feedback: vec![wire::RtcpFeedback::TransportCc.as_str().into()], format: Some(opus().into()) }),
                    header_extensions: vec![wire::RtpHeaderExtensionParameters { id: 1, uri: wire::RtpHeaderExtensionType::RtpHeaderExtensionMid.as_str().into() }, wire::RtpHeaderExtensionParameters { id: 2, uri: wire::RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01.as_str().into() }],
                    encodings: vec![wire::RtpEncodingParameters { require_descriptor: false, ssrc: Some(0), rtx_ssrc: None, rid: String::new(), scalability_mode: None }],
                    rtcp: Some(wire::RtcpParameters { cname: "component-source-cname".into(), reduced_size: false }),
                })) }),
            })),
        })),
    }
}

fn video_spec(
    mid: &str,
    ssrc: u32,
    mode: wire::RtpScalabilityMode,
    descriptor: bool,
) -> wire::ResourceSpec {
    let format = capabilities()
        .codecs
        .into_iter()
        .find_map(|codec| {
            codec.format.filter(|format| {
                matches!(
                    format.known_codec(),
                    Some(wire::codec_format::Codec::H264(_))
                )
            })
        })
        .unwrap();
    let mut header_extensions = vec![
        wire::RtpHeaderExtensionParameters {
            id: 1,
            uri: wire::RtpHeaderExtensionType::RtpHeaderExtensionMid
                .as_str()
                .into(),
        },
        wire::RtpHeaderExtensionParameters {
            id: 2,
            uri: wire::RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01
                .as_str()
                .into(),
        },
    ];
    if descriptor {
        header_extensions.push(wire::RtpHeaderExtensionParameters {
            id: 3,
            uri: wire::RtpHeaderExtensionType::RtpHeaderExtensionDependencyDescriptor
                .as_str()
                .into(),
        });
    }
    wire::ResourceSpec {
        settings: spec(true).settings,
        declaration: Some(resource_spec::Declaration::Publication(
            wire::PublicationSpec {
                track_id: mid.into(),
                kind: Some(wire::publication_spec::Kind::Video(
                    wire::VideoPublication {
                        binding: Some(wire::TrackBinding {
                            transport: Some(wire::track_binding::Transport::Rtp(
                                wire::RtpParameters {
                                    extmap_allow_mixed: None,
                                    mid: mid.into(),
                                    codec: Some(wire::RtpCodecParameters {
                                        payload_type: Some(96),
                                        feedback: vec![
                                            wire::RtcpFeedback::TransportCc.as_str().into(),
                                        ],
                                        format: Some(format.into()),
                                        ..Default::default()
                                    }),
                                    header_extensions,
                                    encodings: vec![wire::RtpEncodingParameters {
                                        ssrc: Some(ssrc),
                                        scalability_mode: Some(mode.into()),
                                        ..Default::default()
                                    }],
                                    rtcp: Some(wire::RtcpParameters {
                                        cname: "component-video-source".into(),
                                        reduced_size: false,
                                    }),
                                },
                            )),
                        }),
                    },
                )),
            },
        )),
    }
}

#[test]
fn whole_opus_ingress_uses_the_committed_owner_and_lifetime_before_first_packet() {
    let mut participant = participant_with_capabilities(capabilities());
    let mut reports = std::collections::VecDeque::new();
    let mut sink = PipelineSinkRef::new(&mut reports, &participant);
    let mut declaration = spec(true);
    let Some(resource_spec::Declaration::Publication(publication)) =
        declaration.declaration.as_mut()
    else {
        panic!("publication");
    };
    let Some(wire::publication_spec::Kind::Audio(audio)) = publication.kind.as_mut() else {
        panic!("audio");
    };
    let Some(wire::track_binding::Transport::Rtp(rtp)) =
        audio.binding.as_mut().unwrap().transport.as_mut()
    else {
        panic!("RTP");
    };
    rtp.encodings[0].ssrc = Some(1234);
    rtp.header_extensions
        .push(wire::RtpHeaderExtensionParameters {
            id: 3,
            uri: wire::RtpHeaderExtensionType::RtpHeaderExtensionAudioLevel
                .as_str()
                .into(),
        });
    rtp.header_extensions
        .push(wire::RtpHeaderExtensionParameters {
            id: 4,
            uri: wire::RtpHeaderExtensionType::RtpHeaderExtensionDependencyDescriptor
                .as_str()
                .into(),
        });
    participant.change(1, 1, Some(declaration), &mut sink);
    let published = sink.published()[0];
    let lifetime = PublicationLifetime(1);
    let stale = PublicationLifetime(2);
    assert!(
        participant
            .prepare_local_rtp_ingress(published, lifetime)
            .is_none()
    );
    participant.apply(
        &mut sink,
        ParticipantEffect::TrackPublished {
            publication_id: published,
        },
        lifetime,
    );
    let (_, ingress) = participant
        .prepare_local_rtp_ingress(published, lifetime)
        .unwrap();
    assert_eq!(ingress.primary_ssrc(), 1234);
    assert_eq!(
        Some(ingress.emission()),
        crate::fabric::Emission::new(
            pulsebeam_core::fabric::Profile::Opus,
            &[
                pulsebeam_core::fabric::ExtensionKind::AudioLevel,
                pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor,
            ],
        ),
    );
    assert!(
        participant
            .prepare_local_rtp_ingress(published, stale)
            .is_none()
    );
}

#[test]
fn dd_fabric_preparation_uses_the_exact_committed_encoding() {
    let mut participant = participant_with_capabilities(capabilities());
    let mut reports = std::collections::VecDeque::new();
    let mut sink = PipelineSinkRef::new(&mut reports, &participant);
    participant.change(
        1,
        1,
        Some(video_spec(
            "camera",
            1234,
            wire::RtpScalabilityMode::L1t3,
            true,
        )),
        &mut sink,
    );
    let published = sink.published()[0];
    let lifetime = PublicationLifetime(1);
    let stale = PublicationLifetime(2);
    assert!(
        participant
            .prepare_dd_fabric_ingress(published, lifetime)
            .is_none()
    );
    participant.apply(
        &mut sink,
        ParticipantEffect::TrackPublished {
            publication_id: published,
        },
        lifetime,
    );
    assert!(
        participant
            .prepare_dd_fabric_ingress(published, stale)
            .is_none()
    );
    assert!(
        participant
            .prepare_local_rtp_ingress(published, lifetime)
            .is_none()
    );
    let (_, encodings) = participant
        .prepare_dd_fabric_ingress(published, lifetime)
        .unwrap();
    let dd = pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor;
    let [ingress] = encodings.as_ref() else {
        panic!("expected one encoding");
    };
    let encoding = ingress.source_encoding().unwrap();
    assert_eq!(encoding.primary, 1234_u32.into());
    assert_eq!(encoding.payload_type, 96_u8.into());
    assert!(encoding.rid.is_none());
    assert!(ingress.emission().includes(dd));
}

#[test]
fn unsupported_congestion_control_rejects_before_source_installation() {
    for (feedback, extension) in [(false, true), (true, false), (false, false)] {
        let mut participant = participant_with_capabilities(capabilities());
        let mut reports = std::collections::VecDeque::new();
        let mut sink = PipelineSinkRef::new(&mut reports, &participant);
        let mut unsupported = spec(true);
        let Some(resource_spec::Declaration::Publication(publication)) =
            unsupported.declaration.as_mut()
        else {
            panic!("publication")
        };
        let Some(wire::publication_spec::Kind::Audio(audio)) = publication.kind.as_mut() else {
            panic!("audio")
        };
        let Some(wire::track_binding::Transport::Rtp(rtp)) =
            audio.binding.as_mut().unwrap().transport.as_mut()
        else {
            panic!("RTP")
        };
        if !feedback {
            rtp.codec.as_mut().unwrap().feedback.clear();
        }
        if !extension {
            rtp.header_extensions.retain(|extension| {
                extension.uri
                    != wire::RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01.as_str()
            });
        }
        assert_eq!(wire::validation::validate_spec(&unsupported), Ok(()));
        participant.change(1, 1, Some(unsupported), &mut sink);
        participant.gone(1, wire::FailureCode::Unsupported);
        assert!(participant.native_rtp.publications.is_empty());
        assert!(sink.published().is_empty());
        assert!(participant.native_rtp.ssrcs.is_empty());
        assert!(participant.native_rtp.mids.is_empty());
        assert!(participant.client.reason().is_none());

        participant.change(2, 2, Some(spec(true)), &mut sink);
        participant.live(2, 2);
        assert_eq!(sink.published().len(), 1);
    }
}

#[test]
fn invalid_logical_name_does_not_admit_an_rtp_publication() {
    let mut participant = participant_with_capabilities(capabilities());
    let mut invalid = spec(true);
    let Some(resource_spec::Declaration::Publication(publication)) = invalid.declaration.as_mut()
    else {
        panic!("publication")
    };
    publication.track_id = "room/camera".into();
    assert!(matches!(
        participant.submit_resolved(1, 1, Some(invalid)),
        Err(pulsebeam_endpoint::client::native::InputError::Resource(
            pulsebeam_endpoint::client::native::replay::Refusal::Structure
        ))
    ));
    assert!(participant.result(1).is_none());
    assert!(participant.native_rtp.publications.is_empty());
    assert!(participant.signaling.take_preparation().unwrap().is_none());
}

#[test]
fn admitted_source_keeps_birth_identity_demand_and_cutoff_independent_of_desire() {
    let mut participant = participant_with_capabilities(capabilities());
    let mut reports = std::collections::VecDeque::new();
    let mut sink = PipelineSinkRef::new(&mut reports, &participant);
    participant.change(1, 1, Some(spec(true)), &mut sink);
    assert!(participant.client.reason().is_none());
    let live = participant.live(1, 1);
    assert_eq!(live.activity, Some(wire::MediaActivity::Idle as i32));
    let source = participant
        .native_rtp
        .publications
        .get(&resource(1))
        .unwrap();
    let id = source.track.id();
    assert_eq!(id.kind(), TrackKind::Audio);
    assert!(id.as_str().starts_with("pub_0"));
    assert_eq!(live.track, track_descriptor(&source.track));
    assert_eq!(
        live.track.as_ref().unwrap().kind,
        Some(wire::track::Kind::Audio(wire::AudioTrack {
            format: Some(opus())
        }))
    );
    let mut compiled = pulsebeam_endpoint::client::rtp::admission::policy::publication(
        &spec(true),
        pulsebeam_endpoint::client::rtp::admission::Admission::fixture(&capabilities()),
        true,
    )
    .unwrap()
    .binding;
    compiled.set_active(true);
    assert_eq!(source.binding.description(), compiled.description());
    assert!(source.binding.description().encodings[0].active);
    receiver::check(&source.track);
    receiver::check_prebound(&source.track);
    assert_eq!(sink.published(), vec![id]);
    assert_eq!(participant.upstream.mid_for_track_id(id), None);
    assert!(participant.native_rtp.owns_encoding(0));
    let source_lifetime = PublicationLifetime(1);
    participant.apply(
        &mut sink,
        ParticipantEffect::TrackPublished { publication_id: id },
        source_lifetime,
    );
    assert_eq!(
        participant.native_rtp.source_lifetime(id),
        Some(source_lifetime)
    );

    let demand = ParticipantEffect::LocalDemand {
        publication_id: id,
        active: true,
    };
    participant.apply(&mut sink, demand.clone(), PublicationLifetime(2));
    assert!(
        !participant
            .native_rtp
            .admits_ingress(0, id, source_lifetime)
    );
    participant.apply(&mut sink, demand.clone(), source_lifetime);
    let live = participant.live(1, 1);
    assert_eq!(live.activity, Some(wire::MediaActivity::Active as i32));
    assert!(
        participant.native_rtp.publications[&resource(1)]
            .binding
            .description()
            .encodings[0]
            .active
    );
    participant.change(1, 2, Some(spec(false)), &mut sink);
    let live = participant.live(1, 2);
    assert_eq!(live.publication_id, id.as_str());
    assert_eq!(live.activity, Some(wire::MediaActivity::Idle as i32));
    assert!(
        !participant.native_rtp.publications[&resource(1)]
            .binding
            .description()
            .encodings[0]
            .active
    );
    assert_eq!(
        participant.native_rtp.publications[&resource(1)].track.id(),
        id
    );
    participant.change(1, 3, Some(spec(true)), &mut sink);
    let live = participant.live(1, 3);
    assert_eq!(live.activity, Some(wire::MediaActivity::Active as i32));
    assert!(
        participant.native_rtp.publications[&resource(1)]
            .binding
            .description()
            .encodings[0]
            .active
    );
    assert_eq!(sink.published(), vec![id]);

    let mut incompatible = spec(true);
    let Some(resource_spec::Declaration::Publication(publication)) =
        incompatible.declaration.as_mut()
    else {
        unreachable!()
    };
    publication.track_id = "different-source".into();
    participant.change(1, 4, Some(incompatible), &mut sink);
    let rejected = participant.result(1).unwrap();
    assert_eq!(rejected.revision, 4);
    assert!(matches!(
        rejected.outcome,
        Some(wire::control_result::Outcome::Failure(_))
    ));
    participant.apply(
        &mut sink,
        ParticipantEffect::LocalDemand {
            publication_id: id,
            active: false,
        },
        source_lifetime,
    );
    assert_eq!(participant.result(1), Some(rejected));
    assert!(
        participant.native_rtp.publications[&resource(1)]
            .binding
            .description()
            .encodings[0]
            .active
    );
    assert!(
        !participant
            .native_rtp
            .admits_ingress(0, id, source_lifetime)
    );

    let expiry = participant.client.expiry();
    participant
        .client
        .set_fixture_expiry(pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(1));
    participant.change(1, 5, None, &mut sink);
    assert!(participant.native_rtp.publications[&resource(1)].retiring);
    assert!(
        participant.native_rtp.tracks.is_empty()
            && participant.native_rtp.mids.is_empty()
            && participant.native_rtp.ssrcs.is_empty()
            && participant.native_rtp.active.is_empty()
    );
    assert_eq!(participant.native_rtp.source_lifetime(id), None);
    assert_eq!(sink.unpublished(), vec![id]);
    participant.retire_native_resource(resource(1), &mut sink);
    assert_eq!(sink.unpublished(), vec![id]);
    assert!(
        participant
            .native_rtp
            .publications
            .contains_key(&resource(1))
    );
    let retired_slot = participant.native_rtp.publications[&resource(1)]
        .slot
        .unwrap();
    assert!(participant.upstream.track_mut(retired_slot).is_some());
    participant.apply(&mut sink, demand, source_lifetime);
    assert!(participant.native_rtp.publications[&resource(1)].retiring);
    let retired_binding = participant.native_rtp.publications[&resource(1)]
        .binding
        .description();
    let retired_mid = Mid::new(&retired_binding.mid).unwrap();
    let retired_ssrc = retired_binding.encodings[0].primary;
    participant.native_rtp.mids.insert(retired_mid, 2);
    participant.native_rtp.ssrcs.insert(retired_ssrc, 2);
    participant.native_rtp.detach(resource(1));
    assert_eq!(participant.native_rtp.mids.get(&retired_mid), Some(&2));
    assert_eq!(participant.native_rtp.ssrcs.get(&retired_ssrc), Some(&2));
    participant.native_rtp.mids.remove(&retired_mid);
    participant.native_rtp.ssrcs.remove(&retired_ssrc);
    participant.complete_native_resource_cutoff(resource(1), true);
    assert!(matches!(
        participant.outcome(1, 5),
        wire::control_result::Outcome::Retired(_)
    ));
    assert!(participant.native_rtp.publications.is_empty());
    assert!(participant.upstream.track_mut(retired_slot).is_none());
    assert!(participant.client.reason().is_none());
    participant.client.set_fixture_expiry(expiry);

    for (revision, descriptor) in [(6, false), (7, true)] {
        participant.change(
            revision,
            revision,
            Some(video_spec(
                "camera",
                77,
                wire::RtpScalabilityMode::L1t3,
                descriptor,
            )),
            &mut sink,
        );
        if !descriptor {
            participant.gone(6, wire::FailureCode::Unsupported);
            assert!(
                !participant
                    .native_rtp
                    .publications
                    .contains_key(&resource(6))
            );
        }
    }
    let live = participant.live(7, 7);
    let video_id = participant.native_rtp.publications[&resource(7)].track.id();
    assert_eq!(live.publication_id, video_id.as_str());
    let encodings = participant.native_rtp.publications[&resource(7)]
        .track
        .layers()
        .iter()
        .map(|layer| {
            assert!(layer.rid.is_none());
            layer.encoding
        })
        .collect::<Vec<_>>();
    assert_eq!(encodings, [track::SourceEncoding::Ssrc(77.into())]);
    let lifetime = PublicationLifetime(3);
    participant.apply(
        &mut sink,
        ParticipantEffect::TrackPublished {
            publication_id: video_id,
        },
        lifetime,
    );
    assert_eq!(
        participant.native_rtp.source_lifetime(video_id),
        Some(lifetime)
    );
    participant.apply(
        &mut sink,
        ParticipantEffect::LocalDemand {
            publication_id: video_id,
            active: true,
        },
        lifetime,
    );
    let other_kind = PublicationKey::Audio(video_id.publication_id());
    participant.apply(
        &mut sink,
        ParticipantEffect::LocalDemand {
            publication_id: other_kind,
            active: false,
        },
        lifetime,
    );
    assert!(participant.native_rtp.publications[&resource(7)].demanded);
    assert!(!participant.native_rtp.bind_source(other_kind, lifetime));
    let video_slot = participant.native_rtp.publications[&resource(7)].slot;
    assert!(video_slot.is_some());
    assert_eq!(
        participant.native_rtp.ingress_slot(77, video_id, lifetime),
        video_slot
    );
    assert!(
        !participant
            .native_rtp
            .admits_ingress(77, other_kind, lifetime)
    );
    assert!(
        !participant
            .native_rtp
            .admits_ingress(999, video_id, lifetime)
    );
    let now = Instant::now();
    {
        let ssrc = 77;
        // The RTC emits this notice before its first authenticated packet. Use
        // the committed binding, not bootstrap SDP or guessed source facts.
        let binding = participant.native_rtp.publications[&resource(7)]
            .binding
            .description();
        let info = pulsebeam_rtc::EncodingInfo {
            mid: binding.mid.as_str().into(),
            ssrc,
            kind: binding.kind,
            rid: None,
            payloads: Box::new([pulsebeam_rtc::RtpPayloadInfo {
                payload_type: binding.codec.payload_type,
                clock_rate: binding.codec.parameters.clock_rate,
            }]),
        };
        participant.handle_event(now, Event::EncodingDiscovered(info), &mut sink);
        for incoming in keyframe(ssrc, 1000, now) {
            participant.measure_incoming_rtp(incoming, Mid::new("camera").unwrap(), None, now);
        }
        assert_eq!(
            participant.native_rtp.fabric_measurement_slot(ssrc),
            video_slot
        );
    }
    let video_binding = participant.native_rtp.publications[&resource(7)]
        .binding
        .description()
        .clone();
    assert_eq!(sink.published(), vec![id, video_id]);
    participant.change(
        8,
        8,
        Some(video_spec(
            "other",
            78,
            wire::RtpScalabilityMode::L1t2,
            true,
        )),
        &mut sink,
    );
    participant.gone(8, wire::FailureCode::Unsupported);
    assert!(
        !participant
            .native_rtp
            .publications
            .contains_key(&resource(8))
    );
    assert_eq!(
        participant.native_rtp.publications[&resource(7)].track.id(),
        video_id
    );
    assert_eq!(
        *participant.native_rtp.publications[&resource(7)]
            .binding
            .description(),
        video_binding
    );
    assert_eq!(sink.published(), vec![id, video_id]);
    participant.change(7, 9, None, &mut sink);
    assert!(participant.upstream.owns_managed_track(video_id));
    for ssrc in [77, 79, 81] {
        assert!(
            participant
                .native_rtp
                .fabric_measurement_slot(ssrc)
                .is_none()
        );
    }
    assert!(
        !participant
            .native_rtp
            .admits_ingress(77, video_id, lifetime)
    );
    participant.complete_native_resource_cutoff(resource(7), true);
    assert!(participant.native_rtp.publications.is_empty());
    assert!(participant.client.reason().is_none());
}
