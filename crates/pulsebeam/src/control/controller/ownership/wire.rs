//! Complete peer snapshots. Origin and freshness come from the authenticated
//! session, never from the decoded document.

use pulsebeam_proto::{prelude::Message, state::Track};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, num::NonZeroU64};

use super::{
    ClaimRank,
    observations::{EndpointFact, Error, PublicationFact, Snapshot, validate_publications},
    receipt::epoch::Checkpoint,
};
use crate::control::controller::peer_ownership::relay::wan_source::{WanSource, WireWanSource};
use crate::{
    control::controller::peer_ownership::{
        MAX_CLAIMS_PER_ORIGIN, MAX_PUBLICATIONS_PER_ORIGIN, relay, transfer::MAX_IMAGE_BYTES,
    },
    entity::{ConnectionId, EndpointKey, ParticipantId, ProjectId, ProjectRoomKey, RoomId},
    media::Rid,
    track::{LayerQuality, SourceEncoding},
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimImage {
    revision: NonZeroU64,
    authority: Checkpoint,
    endpoints: Box<[EndpointImage]>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WanImage {
    revision: NonZeroU64,
    authority: Checkpoint,
    endpoints: Box<[EndpointImage]>,
    wan_routes: Box<[relay::fabric::WireWanLiveRouteAck]>,
    wan_sources: Box<[WireWanSource]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    wan_retired: Vec<[u8; 4]>,
}

pub(in crate::control) struct Decoded {
    pub revision: NonZeroU64,
    pub authority: Checkpoint,
    pub endpoints: Snapshot,
    pub wan: WanOwnership,
}

pub(in crate::control) struct WanOwnership {
    pub routes: Box<[relay::fabric::WanLiveRouteAck]>,
    pub sources: Box<[WanSource]>,
    pub retired: Vec<[u8; 4]>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EndpointImage {
    project: ProjectId,
    room: RoomId,
    participant: ParticipantId,
    root: ConnectionId,
    position: u64,
    connection: ConnectionId,
    publications: Box<[PublicationImage]>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicationImage {
    descriptor: Box<[u8]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fabric_data_source: Option<NonZeroU64>,
    layers: Box<[LayerImage]>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayerImage {
    encoding: EncodingImage,
    rid: Option<String>,
    quality: QualityImage,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EncodingImage {
    Rid(Option<String>),
    Ssrc(u32),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum QualityImage {
    Low,
    Medium,
    High,
}

impl PublicationImage {
    fn from_fact(fact: &PublicationFact) -> Self {
        Self {
            descriptor: fact.descriptor.encode_to_vec().into_boxed_slice(),
            fabric_data_source: fact.fabric_data_source,
            layers: fact
                .layers
                .iter()
                .map(|&(encoding, rid, quality)| LayerImage {
                    encoding: match encoding {
                        SourceEncoding::Rid(value) => {
                            EncodingImage::Rid(value.map(|rid| rid.to_string()))
                        }
                        SourceEncoding::Ssrc(value) => EncodingImage::Ssrc(value.into()),
                    },
                    rid: rid.map(|rid| rid.to_string()),
                    quality: match quality {
                        LayerQuality::Low => QualityImage::Low,
                        LayerQuality::Medium => QualityImage::Medium,
                        LayerQuality::High => QualityImage::High,
                    },
                })
                .collect(),
        }
    }
}

impl TryFrom<PublicationImage> for PublicationFact {
    type Error = Error;

    fn try_from(image: PublicationImage) -> Result<Self, Error> {
        if image.layers.len() > 3 {
            return Err(Error::Invalid);
        }
        let mut encodings = Vec::with_capacity(image.layers.len());
        let mut layers = Vec::with_capacity(image.layers.len());
        for layer in image.layers {
            let rid = parse_rid(layer.rid.as_deref())?;
            let encoding = match layer.encoding {
                EncodingImage::Rid(value) if value.as_deref() == layer.rid.as_deref() => {
                    SourceEncoding::Rid(rid)
                }
                EncodingImage::Ssrc(value) if value != 0 => SourceEncoding::Ssrc(value.into()),
                _ => return Err(Error::Invalid),
            };
            if encodings.contains(&encoding) {
                return Err(Error::Invalid);
            }
            encodings.push(encoding);
            let quality = match layer.quality {
                QualityImage::Low => LayerQuality::Low,
                QualityImage::Medium => LayerQuality::Medium,
                QualityImage::High => LayerQuality::High,
            };
            layers.push((encoding, rid, quality));
        }
        Ok(Self {
            descriptor: Track::decode(image.descriptor.as_ref()).map_err(|_| Error::Invalid)?,
            fabric_data_source: image.fabric_data_source,
            layers: layers.into_boxed_slice(),
        })
    }
}

fn parse_rid(input: Option<&str>) -> Result<Option<Rid>, Error> {
    input.map(Rid::new).transpose().map_err(|_| Error::Invalid)
}

#[derive(Default)]
pub(in crate::control) struct WanRoutes {
    pub offers: Box<[relay::fabric::WireWanLiveRouteAck]>,
    pub sources: Box<[WanSource]>,
    pub retired: Vec<[u8; 4]>,
}

pub(in crate::control) fn encode_wan(
    revision: NonZeroU64,
    authority: Checkpoint,
    snapshot: &Snapshot,
    routes: WanRoutes,
) -> Result<Vec<u8>, Error> {
    validate(snapshot)?;
    if routes.offers.len() > relay::LIMIT {
        return Err(Error::Capacity);
    }
    validate_wan_sources(&routes.sources, snapshot)?;
    validate_retirements(&routes.retired)?;
    write_image(&WanImage {
        revision,
        authority,
        endpoints: endpoint_images(snapshot),
        wan_routes: routes.offers,
        wan_sources: routes
            .sources
            .into_vec()
            .into_iter()
            .map(Into::into)
            .collect(),
        wan_retired: routes.retired,
    })
}

pub(in crate::control) fn encode_claims(
    revision: NonZeroU64,
    authority: Checkpoint,
    snapshot: &Snapshot,
) -> Result<Vec<u8>, Error> {
    validate(snapshot)?;
    write_image(&ClaimImage {
        revision,
        authority,
        endpoints: endpoint_images(snapshot),
    })
}

pub(in crate::control) fn decode_claims(
    data: &[u8],
) -> Result<(NonZeroU64, Checkpoint, Snapshot), Error> {
    if data.len() > MAX_IMAGE_BYTES {
        return Err(Error::Capacity);
    }
    let image: ClaimImage = serde_json::from_slice(data).map_err(|_| Error::Invalid)?;
    Ok((
        image.revision,
        image.authority,
        decode_endpoints(image.endpoints)?,
    ))
}

fn endpoint_images(snapshot: &Snapshot) -> Box<[EndpointImage]> {
    snapshot
        .iter()
        .map(|(key, fact)| EndpointImage {
            project: key.room.project,
            room: key.room.room,
            participant: key.participant,
            root: fact.claim.root,
            position: fact.claim.position,
            connection: fact.claim.connection,
            publications: fact
                .publications
                .iter()
                .map(PublicationImage::from_fact)
                .collect(),
        })
        .collect()
}

fn write_image(image: &impl Serialize) -> Result<Vec<u8>, Error> {
    let mut bytes = ImageWriter(Vec::new());
    let result = serde_json::to_writer(&mut bytes, image);
    result.map_err(|error| {
        if error.is_io() {
            Error::Capacity
        } else {
            Error::Invalid
        }
    })?;
    Ok(bytes.0)
}

struct ImageWriter(Vec<u8>);

impl std::io::Write for ImageWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_IMAGE_BYTES.saturating_sub(self.0.len()) {
            return Err(std::io::Error::other("peer image capacity"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(in crate::control) fn decode_wan(data: &[u8]) -> Result<Decoded, Error> {
    if data.len() > MAX_IMAGE_BYTES {
        return Err(Error::Capacity);
    }
    let WanImage {
        revision,
        authority,
        endpoints,
        wan_routes,
        wan_sources,
        wan_retired,
    } = serde_json::from_slice(data).map_err(|_| Error::Invalid)?;
    validate_retirements(&wan_retired)?;
    if wan_sources.len() > relay::LIMIT {
        return Err(Error::Capacity);
    }
    let routes = relay::fabric::decode_wan(wan_routes).ok_or(Error::Invalid)?;
    let endpoints = decode_endpoints(endpoints)?;
    let descriptors = endpoints
        .iter()
        .flat_map(|(_, endpoint)| &endpoint.publications)
        .map(|fact| &fact.descriptor);
    let sources = wan_sources
        .into_vec()
        .into_iter()
        .map(|source| source.decode(descriptors.clone()))
        .collect::<Option<Box<[_]>>>()
        .ok_or(Error::Invalid)?;
    validate_wan_sources(&sources, &endpoints)?;
    Ok(Decoded {
        revision,
        authority,
        endpoints,
        wan: WanOwnership {
            routes,
            sources,
            retired: wan_retired,
        },
    })
}

fn validate_wan_sources(sources: &[WanSource], snapshot: &Snapshot) -> Result<(), Error> {
    if sources.len() > relay::LIMIT {
        return Err(Error::Capacity);
    }
    let mut scopes = std::collections::BTreeSet::new();
    for source in sources {
        if !scopes.insert(source.scope())
            || !source.present_in(snapshot)
            || pulsebeam_core::fabric::canonical::Position::new(source.sequence_anchor).is_none()
        {
            return Err(Error::Invalid);
        }
    }
    Ok(())
}

fn decode_endpoints(endpoints: Box<[EndpointImage]>) -> Result<Snapshot, Error> {
    if endpoints.len() > MAX_CLAIMS_PER_ORIGIN {
        return Err(Error::Capacity);
    }
    let snapshot = endpoints
        .into_vec()
        .into_iter()
        .map(|endpoint| {
            if endpoint.publications.len() > MAX_PUBLICATIONS_PER_ORIGIN {
                return Err(Error::Capacity);
            }
            if (endpoint.position == 0) != (endpoint.root == endpoint.connection) {
                return Err(Error::Invalid);
            }
            Ok((
                EndpointKey {
                    room: ProjectRoomKey {
                        project: endpoint.project,
                        room: endpoint.room,
                    },
                    participant: endpoint.participant,
                },
                EndpointFact {
                    claim: ClaimRank {
                        root: endpoint.root,
                        position: endpoint.position,
                        connection: endpoint.connection,
                    },
                    publications: endpoint
                        .publications
                        .into_vec()
                        .into_iter()
                        .map(PublicationFact::try_from)
                        .collect::<Result<_, _>>()?,
                },
            ))
        })
        .collect::<Result<Snapshot, Error>>()?;
    validate(&snapshot)?;
    Ok(snapshot)
}

fn validate_retirements(labels: &[[u8; 4]]) -> Result<(), Error> {
    if labels.len() > relay::LIMIT {
        return Err(Error::Capacity);
    }
    if labels.contains(&[0; 4])
        || !labels
            .windows(2)
            .all(|pair| matches!(pair, [a, b] if a < b))
    {
        return Err(Error::Invalid);
    }
    Ok(())
}

fn validate(snapshot: &Snapshot) -> Result<(), Error> {
    if snapshot.len() > MAX_CLAIMS_PER_ORIGIN {
        return Err(Error::Capacity);
    }
    let mut endpoints = BTreeSet::new();
    for (key, _) in snapshot {
        if !endpoints.insert(*key) {
            return Err(Error::Invalid);
        }
    }
    validate_publications(
        snapshot.iter().map(|(key, fact)| (*key, fact)),
        MAX_PUBLICATIONS_PER_ORIGIN,
    )
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "the test checkpoint uses fixed valid keys"
)]
pub(in crate::control) fn fixture_checkpoint() -> Checkpoint {
    use super::receipt::{Issuer, epoch::Trust};
    use pulsebeam_core::{auth::ApiSigningKey, identity::NodeId};
    let issuer = Issuer {
        trust_domain: [1; 16],
        node: NodeId::new(),
        incarnation: NonZeroU64::MIN,
    };
    let remote = Issuer {
        node: NodeId::new(),
        ..issuer
    };
    Trust::new(
        issuer,
        ApiSigningKey::from_seed([1; 32]),
        remote,
        ApiSigningKey::from_seed([2; 32]).public_key(),
    )
    .unwrap()
    .checkpoint()
}

#[cfg(test)]
mod tests {
    use super::{encode_wan as encode, fixture_checkpoint as authority, *};
    use crate::{
        entity::PublicationKey,
        fabric::{Emission, PublisherAnchor},
    };
    use pulsebeam_core::fabric::Profile;
    use pulsebeam_proto::state::{AudioTrack, CodecFormat, VideoTrack, track};

    fn snapshot() -> Snapshot {
        let participant = ParticipantId::new("sender").unwrap();
        let room = RoomId::new("stage").unwrap();
        let media = Rid::new("f").unwrap();
        Box::new([(
            EndpointKey {
                room: ProjectRoomKey {
                    project: ProjectId::new(),
                    room,
                },
                participant,
            },
            EndpointFact {
                claim: ClaimRank::root(ConnectionId::new())
                    .successor(ConnectionId::new())
                    .unwrap(),
                publications: Box::new([PublicationFact {
                    descriptor: Track {
                        room_id: room.to_string(),
                        participant_id: participant.to_string(),
                        publication_id: crate::entity::PublicationId::mint().to_string(),
                        track_id: "camera".into(),
                        kind: Some(track::Kind::Video(VideoTrack {
                            av1_whole_source: false,
                            guarantees_video_dd: false,
                            format: Some(CodecFormat {
                                mime_type: "video/vp8".into(),
                                clock_rate: 90_000,
                                channels: None,
                                parameters: Vec::new(),
                            }),
                        })),
                    },
                    fabric_data_source: None,
                    layers: Box::new([
                        (
                            SourceEncoding::Rid(Some(media)),
                            Some(media),
                            LayerQuality::High,
                        ),
                        (SourceEncoding::Ssrc(12.into()), None, LayerQuality::Low),
                    ]),
                }]),
            },
        )])
    }

    #[test]
    fn wan_image_rejects_retired_fields_and_duplicate_binding_labels() {
        use pulsebeam_core::fabric::wan::MediaBinding;
        use relay::fabric::WanLiveRouteAck;
        use std::num::NonZeroU32;
        let endpoints = snapshot();
        let ack = WanLiveRouteAck {
            room: endpoints[0].0.room,
            publication: crate::entity::fixture_publication(
                ConnectionId::from_bytes([7; 16]),
                crate::entity::TrackKind::Video,
                "camera",
            ),
            incarnation: NonZeroU64::MIN,
            sequence_anchor: 37,
            offer_cut: Some(NonZeroU64::MIN),
            rtx: NonZeroU32::new(2).unwrap(),
            media_binding: MediaBinding::new(Profile::H264, 0, NonZeroU32::MIN, 0).unwrap(),
        };
        let encode_image =
            |routes| encode(NonZeroU64::MIN, authority(), &endpoints, routes).unwrap();
        let wan = encode_image(WanRoutes {
            offers: Box::new([ack.into()]),
            sources: Box::default(),
            retired: vec![2u32.to_be_bytes()],
        });
        let decoded = decode_wan(&wan).unwrap();
        let ownership = decoded.wan;
        assert_eq!(ownership.routes.as_ref(), &[ack]);
        assert_eq!(ownership.retired, [2u32.to_be_bytes()]);
        let mut invalid = serde_json::from_slice::<serde_json::Value>(&wan).unwrap();
        invalid["wan_retired"] = serde_json::json!([[0, 0, 0, 2], [0, 0, 0, 2]]);
        assert!(matches!(
            decode_wan(&serde_json::to_vec(&invalid).unwrap()),
            Err(Error::Invalid)
        ));
        assert_eq!(decoded.endpoints, endpoints);
        let duplicate = encode_image(WanRoutes {
            offers: Box::new([ack.into(), ack.into()]),
            sources: Box::default(),
            retired: Vec::new(),
        });
        assert!(matches!(decode_wan(&duplicate), Err(Error::Invalid)));
        let mut mixed = serde_json::from_slice::<serde_json::Value>(&wan).unwrap();
        mixed["routes"] = serde_json::json!([]);
        assert!(matches!(
            decode_wan(&serde_json::to_vec(&mixed).unwrap()),
            Err(Error::Invalid)
        ));
    }

    fn spatial_ladder(anchor: u64) -> crate::rtp::monitor::MeasuredTargetLadder {
        crate::rtp::monitor::MeasuredTargetLadder {
            context: crate::fabric::DecodeTargetRateContext {
                structure_origin: anchor,
                active_targets: 0b101,
            },
            through: anchor + 1,
            heights: [180, 0, 720],
            payload_bps: [100_000, 0, 1_000_000],
            fps: [30, 0, 30],
        }
    }

    #[test]
    fn wan_video_binding_requires_exact_codec_and_single_stream() {
        let mut endpoints = snapshot();
        let room = endpoints[0].0.room;
        let connection = endpoints[0].1.claim.connection();
        let fact = &mut endpoints[0].1.publications[0];
        let Some(track::Kind::Video(video)) = fact.descriptor.kind.as_mut() else {
            panic!("expected video");
        };
        video.format.as_mut().unwrap().mime_type = "video/h264".into();
        let publication = PublicationKey::Video(fact.descriptor.publication_id.parse().unwrap());
        let source = |profile, publication| {
            WanSource::from_sample(
                room,
                PublisherAnchor {
                    publication,
                    connection,
                    incarnation: NonZeroU64::MIN,
                    emission: Emission::new(profile, &[]).unwrap(),
                },
                65_536,
            )
        };
        let encode = |endpoints: &Snapshot, source| {
            encode(
                NonZeroU64::MIN,
                authority(),
                endpoints,
                WanRoutes {
                    offers: Box::default(),
                    sources: Box::new([source]),
                    retired: Vec::new(),
                },
            )
        };
        let h264 = source(Profile::H264, publication);
        assert!(matches!(encode(&endpoints, h264), Err(Error::Invalid)));
        endpoints[0].1.publications[0].layers =
            Box::new([(SourceEncoding::Ssrc(12.into()), None, LayerQuality::High)]);
        let image = encode(&endpoints, h264).unwrap();
        assert_eq!(decode_wan(&image).unwrap().wan.sources.as_ref(), &[h264]);
        let mut h264_dd = h264;
        h264_dd.publisher.emission = Emission::new(
            Profile::H264,
            &[pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor],
        )
        .unwrap();
        for guaranteed in [false, true] {
            let Some(track::Kind::Video(video)) =
                &mut endpoints[0].1.publications[0].descriptor.kind
            else {
                panic!("expected video");
            };
            video.guarantees_video_dd = guaranteed;
            let decoded = decode_wan(&encode(&endpoints, h264_dd).unwrap()).unwrap();
            let (endpoint, observed) = &decoded.endpoints[0];
            let track = observed.publications[0]
                .media_track(*endpoint, observed.claim.connection())
                .unwrap();
            assert_eq!(track.as_video().unwrap().guarantees_video_dd, guaranteed);
        }
        assert!(matches!(encode(&endpoints, h264), Err(Error::Invalid)));
        let Some(track::Kind::Video(video)) = &mut endpoints[0].1.publications[0].descriptor.kind
        else {
            panic!("expected video");
        };
        video.guarantees_video_dd = false;
        assert!(matches!(
            encode(&endpoints, source(Profile::Av1, publication)),
            Err(Error::Invalid)
        ));
        let unknown = crate::entity::fixture_publication(
            ConnectionId::new(),
            crate::entity::TrackKind::Video,
            "camera",
        );
        assert!(matches!(
            encode(&endpoints, source(Profile::H264, unknown)),
            Err(Error::Invalid)
        ));

        let bare_vp9 = source(Profile::Vp9, publication);
        let mut vp9 = bare_vp9;
        vp9.publisher.emission = Emission::new(
            Profile::Vp9,
            &[pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor],
        )
        .unwrap();
        assert!(matches!(encode(&endpoints, vp9), Err(Error::Invalid)));
        let fact = &mut endpoints[0].1.publications[0];
        let Some(track::Kind::Video(video)) = fact.descriptor.kind.as_mut() else {
            panic!("expected video");
        };
        video.format = CodecFormat::stock("video/vp9");
        assert!(matches!(encode(&endpoints, bare_vp9), Err(Error::Invalid)));
        assert!(matches!(encode(&endpoints, vp9), Err(Error::Invalid)));
        let Some(track::Kind::Video(video)) = &mut endpoints[0].1.publications[0].descriptor.kind
        else {
            panic!("expected video")
        };
        video.format = CodecFormat::stock("video/av1");
        video.guarantees_video_dd = true;
        let mut av1 = source(Profile::Av1, publication);
        av1.publisher.emission = Emission::new(
            Profile::Av1,
            &[pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor],
        )
        .unwrap()
        .with_required_av1_dd()
        .unwrap();
        let ladder = spatial_ladder(av1.sequence_anchor);
        assert!(h264.with_ladder(Some(ladder)).ladder.is_none());
        assert!(
            av1.with_ladder(Some(crate::rtp::monitor::MeasuredTargetLadder {
                heights: [180, 360, 720],
                ..ladder
            }))
            .ladder
            .is_none()
        );
        let offered = av1.with_ladder(Some(ladder));
        assert!(offered.same_source(av1));
        use relay::wan_source::{LadderSample, plan_sources};
        assert_eq!(offered.ladder, Some(LadderSample::Measured(ladder)));
        let planned = plan_sources(vec![offered], &[av1], 2);
        assert_eq!(planned[0], offered);
        assert_eq!(planned.len(), 1);
        let ladder = crate::rtp::monitor::MeasuredTargetLadder {
            through: av1.sequence_anchor + 65537,
            ..ladder
        };
        let current = WanSource::from_sample(room, av1.publisher, ladder.through);
        let rollover = plan_sources(vec![current.with_ladder(Some(ladder))], &planned, 3);
        assert!(rollover[0].same_source(planned[0]));
        let decoded = decode_wan(&encode(&endpoints, rollover[0]).unwrap()).unwrap();
        let sources = decoded.wan.sources;
        assert_eq!(sources.as_ref(), &[rollover[0]]);
        let (endpoint, observed) = &decoded.endpoints[0];
        let routed = PublicationFact::routed_track(
            *endpoint,
            sources[0].publisher,
            &observed.publications[0].descriptor,
        )
        .unwrap();
        let video = routed.as_video().unwrap();
        assert!(video.guarantees_video_dd);
        let now = pulsebeam_runtime::time::Instant::now();
        let expires = now + std::time::Duration::from_secs(1);
        sources[0].refresh_track_ladder(&routed, expires, now);
        assert_eq!(routed.wan_ladder(now), Some(ladder));
        let withdrawn = plan_sources(vec![current.with_ladder(None)], &rollover, 2);
        withdrawn[0].refresh_track_ladder(&routed, expires, now);
        assert_eq!(routed.wan_ladder(now), None);
        assert!(validate_wan_sources(&[offered, rollover[0]], &endpoints).is_err());

        let bare_vp8 = source(Profile::Vp8, publication);
        assert!(matches!(encode(&endpoints, bare_vp8), Err(Error::Invalid)));
        let fact = &mut endpoints[0].1.publications[0];
        let Some(track::Kind::Video(video)) = fact.descriptor.kind.as_mut() else {
            panic!("expected video");
        };
        video.format = CodecFormat::stock("video/vp8");
        video.guarantees_video_dd = false;
        assert!(matches!(encode(&endpoints, bare_vp8), Err(Error::Invalid)));

        let mut vp8_dd = bare_vp8;
        vp8_dd.publisher.emission = Emission::new(
            Profile::Vp8,
            &[pulsebeam_core::fabric::ExtensionKind::DependencyDescriptor],
        )
        .unwrap();
        assert!(matches!(encode(&endpoints, vp8_dd), Err(Error::Invalid)));
        endpoints[0].1.publications[0].layers = Box::new([
            (SourceEncoding::Ssrc(12.into()), None, LayerQuality::High),
            (SourceEncoding::Ssrc(13.into()), None, LayerQuality::Low),
        ]);
        assert!(matches!(encode(&endpoints, bare_vp8), Err(Error::Invalid)));
    }

    #[test]
    fn wan_opus_sources_preserve_exact_publication_and_sender_timing() {
        let mut audio = snapshot();
        let fact = &mut audio[0].1;
        let publication = &mut fact.publications[0];
        publication.descriptor.kind = Some(track::Kind::Audio(AudioTrack {
            format: Some(CodecFormat {
                mime_type: "audio/opus".into(),
                clock_rate: 48_000,
                channels: Some(2),
                parameters: Vec::new(),
            }),
        }));
        publication.layers = Box::default();
        let key = publication.opus_publication().unwrap();
        let publisher = PublisherAnchor {
            publication: key,
            connection: fact.claim.connection(),
            incarnation: NonZeroU64::new(7).unwrap(),
            emission: Emission::new(
                Profile::Opus,
                &[pulsebeam_core::fabric::ExtensionKind::AudioLevel],
            )
            .unwrap(),
        };
        use relay::wan_source::plan_sources;
        let source = WanSource::from_sample(audio[0].0.room, publisher, (1 << 33) + 0x1_fffe);
        let prepared = plan_sources(vec![source], &[], 3);
        assert_eq!(prepared.as_ref(), &[source]);
        let crossed =
            WanSource::from_sample(source.room, publisher, source.sequence_anchor + 65537);
        let rollover = plan_sources(vec![crossed], &prepared, 1);
        assert_eq!(rollover, prepared);
        let wan = encode(
            NonZeroU64::MIN,
            authority(),
            &audio,
            WanRoutes {
                offers: Box::default(),
                sources: rollover.clone(),
                retired: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(decode_wan(&wan).unwrap().wan.sources, rollover);

        use pulsebeam_clock::{
            domain::{Projection, Provenance, Quality},
            time::{Binding, DomainId, Generation, GlobalInstant, RtpTimestamp},
        };
        let origin = crate::cluster::mesh::Member {
            node: pulsebeam_core::identity::NodeId::new(),
            generation: NonZeroU64::MIN,
        };
        let sender = pulsebeam_core::identity::NodeId::new();
        let receiver = pulsebeam_core::identity::NodeId::new();
        let lineage = relay::wan_source::Lineage::root(origin.node)
            .extend(sender)
            .unwrap();
        let timed = WanSource {
            origin: Some(origin),
            lineage: Some(lineage),
            offer_cut: Some(NonZeroU64::MIN),
            ..source
        }
        .with_projection(Some(Projection {
            global: GlobalInstant::from_nanos(100_000_000),
            rtp: RtpTimestamp(4_800),
            binding: Binding {
                domain: DomainId(publisher.incarnation.get()),
                generation: Generation(3),
            },
            provenance: Provenance::SenderReport,
            source: None,
            quality: Quality::Degraded,
        }));
        assert!(timed.timing.is_some());
        assert_ne!(timed, source);
        assert!(timed.same_source(source));
        assert!(!timed.same_source(WanSource::from_sample(
            source.room,
            PublisherAnchor {
                incarnation: NonZeroU64::MAX,
                ..publisher
            },
            source.sequence_anchor,
        )));
        let timed_sources = plan_sources(vec![timed], &[], 3);
        assert_eq!(timed_sources[0], timed);
        assert_eq!(timed_sources.len(), 1);
        let image = encode(
            NonZeroU64::MIN,
            authority(),
            &audio,
            WanRoutes {
                offers: Box::default(),
                sources: timed_sources.clone(),
                retired: Vec::new(),
            },
        )
        .unwrap();
        let decoded = decode_wan(&image).unwrap().wan.sources;
        assert_eq!(decoded, timed_sources);
        assert!(decoded[0].admits_provisioned_receive(sender, receiver));
        assert!(!decoded[0].admits_provisioned_receive(sender, origin.node));
        assert!(!decoded[0].admits_provisioned_receive(origin.node, receiver));
        assert!(!source.admits_provisioned_receive(sender, receiver));
        let too_long = (0..relay::wan_source::MAX_WAN_LEGS)
            .try_fold(relay::wan_source::Lineage::root(sender), |path, _| {
                path.extend(pulsebeam_core::identity::NodeId::new())
            });
        assert!(too_long.is_none());
        let advanced = WanSource {
            origin: Some(origin),
            lineage: Some(lineage),
            ..WanSource::from_sample(source.room, publisher, source.sequence_anchor + 1)
        };
        let updated = plan_sources(vec![advanced], &timed_sources, 3);
        assert_eq!(updated[0].sequence_anchor, source.sequence_anchor);
        assert!(updated[0].timing.is_none());

        assert!(matches!(
            encode(
                NonZeroU64::MIN,
                authority(),
                &audio,
                WanRoutes {
                    offers: Box::default(),
                    sources: Box::new([source, crossed]),
                    retired: Vec::new(),
                }
            ),
            Err(Error::Invalid)
        ));
        let ack = relay::fabric::WanLiveRouteAck {
            room: source.room,
            publication: publisher.publication,
            incarnation: publisher.incarnation,
            sequence_anchor: source.sequence_anchor,
            offer_cut: None,
            rtx: std::num::NonZeroU32::new(2).unwrap(),
            media_binding: pulsebeam_core::fabric::wan::MediaBinding::new(
                Profile::Opus,
                source.forms(),
                std::num::NonZeroU32::MIN,
                publisher.emission.wire_profile().1,
            )
            .unwrap(),
        };
        assert!(source.matches_ack(ack));
        let cut = WanSource {
            offer_cut: Some(NonZeroU64::MIN),
            ..source
        };
        assert!(!cut.matches_ack(ack));
        assert!(cut.matches_ack(relay::fabric::WanLiveRouteAck {
            offer_cut: cut.offer_cut,
            ..ack
        }));
        assert!(!source.matches_ack(relay::fabric::WanLiveRouteAck {
            sequence_anchor: 0x1_fffe,
            ..ack
        }));
        let mut unscoped: serde_json::Value = serde_json::from_slice(&wan).unwrap();
        unscoped["wan_sources"][0]["connection"] =
            serde_json::to_value(ConnectionId::new()).unwrap();
        assert!(matches!(
            decode_wan(&serde_json::to_vec(&unscoped).unwrap()),
            Err(Error::Invalid)
        ));
    }

    #[test]
    fn ownership_cut_carries_no_route_or_media_authority() {
        let snapshot = snapshot();
        let bytes = encode_claims(NonZeroU64::MIN, authority(), &snapshot).unwrap();
        let (revision, _, endpoints) = decode_claims(&bytes).unwrap();
        assert_eq!(revision, NonZeroU64::MIN);
        assert_eq!(endpoints, snapshot);
        let fields: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(fields.as_object().unwrap().len(), 3);
        assert!(decode_wan(&bytes).is_err());
        let wan = encode(
            NonZeroU64::MIN,
            authority(),
            &snapshot,
            WanRoutes::default(),
        )
        .unwrap();
        assert!(decode_claims(&wan).is_err());
        assert!(decode_claims(&bytes[..bytes.len() - 1]).is_err());
        assert!(matches!(
            decode_claims(&vec![0; MAX_IMAGE_BYTES + 1]),
            Err(Error::Capacity)
        ));
    }

    #[test]
    fn complete_snapshot_round_trips_with_exact_publication_and_encoding_identity() {
        let snapshot = snapshot();
        let bytes = encode(
            NonZeroU64::MIN,
            authority(),
            &snapshot,
            WanRoutes {
                retired: vec![[1, 2, 0, 3]],
                ..Default::default()
            },
        )
        .unwrap();
        let decoded = decode_wan(&bytes).unwrap();
        assert_eq!(decoded.revision, NonZeroU64::MIN);
        assert_eq!(decoded.endpoints, snapshot);
        assert_eq!(decoded.wan.retired, [[1, 2, 0, 3]]);
        assert!(matches!(
            decode_wan(bytes.get(..bytes.len().saturating_sub(1)).unwrap()),
            Err(Error::Invalid)
        ));
    }

    #[test]
    fn wan_data_binding_requires_the_exact_source_incarnation() {
        use pulsebeam_proto::state::{DataDelivery, DataTrack};
        let mut snapshot = snapshot();
        let source = NonZeroU64::new(73);
        snapshot[0].1.publications[0].fabric_data_source = source;
        assert_eq!(
            encode(
                NonZeroU64::MIN,
                authority(),
                &snapshot,
                WanRoutes::default()
            ),
            Err(Error::Invalid)
        );
        let fact = &mut snapshot[0].1.publications[0];
        let opaque = DataTrack {
            clock_rate: 90_000,
            dependency_descriptor: true,
            require_descriptor: true,
            capture_time: true,
            low_delay: true,
            portable_bytes: Some(1058),
            ..Default::default()
        };
        fact.descriptor.kind = Some(track::Kind::Data(opaque));
        fact.layers = Box::new([]);
        let (endpoint, owner) = &snapshot[0];
        let publisher = owner.publications[0]
            .data_publisher(owner.claim.connection())
            .unwrap();
        let media_binding =
            WanSource::from_sample(endpoint.room, publisher, u64::from(u32::MAX) + 7);
        let ladder = spatial_ladder(media_binding.sequence_anchor);
        let media_binding = media_binding.with_ladder(Some(ladder));
        let bytes = encode(
            NonZeroU64::MIN,
            authority(),
            &snapshot,
            WanRoutes {
                sources: Box::new([media_binding]),
                ..Default::default()
            },
        )
        .unwrap();
        let decoded = decode_wan(&bytes).unwrap();
        assert_eq!(decoded.wan.sources.as_ref(), &[media_binding]);
        assert_eq!(decoded.endpoints, snapshot);
        let (endpoint, owner) = &decoded.endpoints[0];
        let advertised = owner.publications[0]
            .media_track(*endpoint, owner.claim.connection())
            .unwrap();
        assert_eq!(advertised.fabric_data_source(), source);
        assert_eq!(advertised.layers().len(), 1);
        let fact = PublicationFact::from_track(&advertised).unwrap();
        assert!(fact.layers.is_empty());
        let now = pulsebeam_runtime::time::Instant::now();
        let expires = now + std::time::Duration::from_secs(1);
        let installed = decoded.wan.sources[0];
        installed.refresh_track_ladder(&advertised, expires, now);
        assert_eq!(advertised.wan_ladder(now), Some(ladder));
        let mut stale = installed.with_ladder(None);
        stale.publisher.incarnation = NonZeroU64::MIN;
        stale.refresh_track_ladder(&advertised, expires, now);
        assert_eq!(advertised.wan_ladder(now), Some(ladder));
        let mut invalid: WanImage = serde_json::from_slice(&bytes).unwrap();
        let mut mismatched = snapshot;
        mismatched[0].1.publications[0].descriptor.kind =
            Some(track::Kind::Data(DataTrack::topic(DataDelivery::Ordered)));
        assert!(matches!(
            encode(
                NonZeroU64::MIN,
                authority(),
                &mismatched,
                WanRoutes {
                    sources: Box::new([media_binding]),
                    ..Default::default()
                }
            ),
            Err(Error::Invalid)
        ));
        invalid.endpoints[0].publications[0].fabric_data_source = None;
        assert!(matches!(
            decode_wan(&serde_json::to_vec(&invalid).unwrap()),
            Err(Error::Invalid)
        ));
    }

    #[test]
    fn claims_without_an_authority_checkpoint_are_not_a_complete_image() {
        let data = encode(
            NonZeroU64::MIN,
            authority(),
            &snapshot(),
            WanRoutes::default(),
        )
        .unwrap();
        assert!(decode_wan(&data).unwrap().wan.retired.is_empty());
        let mut fields: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&data).unwrap();
        assert!(fields.remove("authority").is_some());
        assert!(matches!(
            decode_wan(&serde_json::to_vec(&fields).unwrap()),
            Err(Error::Invalid)
        ));
    }

    #[test]
    fn fabric_retirement_labels_must_be_bounded_and_unambiguous() {
        let bytes = encode(
            NonZeroU64::MIN,
            authority(),
            &snapshot(),
            WanRoutes::default(),
        )
        .unwrap();
        let mut image: WanImage = serde_json::from_slice(&bytes).unwrap();
        for labels in [vec![[0; 4]], vec![[1; 4], [1; 4]], vec![[2; 4], [1; 4]]] {
            image.wan_retired = labels;
            assert!(matches!(
                decode_wan(&serde_json::to_vec(&image).unwrap()),
                Err(Error::Invalid)
            ));
        }
        image.wan_retired = vec![[1; 4]; relay::LIMIT + 1];
        assert!(matches!(
            decode_wan(&serde_json::to_vec(&image).unwrap()),
            Err(Error::Capacity)
        ));
    }

    #[test]
    fn invalid_scope_or_rank_cannot_enter_a_peer_snapshot() {
        let data = encode(
            NonZeroU64::MIN,
            authority(),
            &snapshot(),
            WanRoutes::default(),
        )
        .unwrap();
        let mut image: WanImage = serde_json::from_slice(&data).unwrap();
        image.endpoints.first_mut().unwrap().position = 0;
        assert!(matches!(
            decode_wan(&serde_json::to_vec(&image).unwrap()),
            Err(Error::Invalid)
        ));
        let mut snapshot = snapshot();
        snapshot.first_mut().unwrap().0.participant = ParticipantId::new("wrong").unwrap();
        assert_eq!(
            encode(
                NonZeroU64::MIN,
                authority(),
                &snapshot,
                WanRoutes::default(),
            ),
            Err(Error::Invalid)
        );
    }
}
