#![expect(
    clippy::unwrap_used,
    reason = "The shared server and endpoint test fixtures require valid static grants and stock Opus capabilities"
)]
use crate::client::track::{Track, TrackMeta};
use pulsebeam_core::identity::{ConnectionId, PublicationKey, RoomId};
use pulsebeam_proto::state as wire;
fn opus() -> wire::CodecFormat {
    crate::client::rtp::capabilities()
        .codecs
        .into_iter()
        .next()
        .unwrap()
        .format
        .unwrap()
}

pub fn audio_track(meta: TrackMeta) -> Track {
    Track::Audio(crate::client::track::AudioTrack {
        meta,
        format: Some(opus()),
    })
}

pub fn audio_receiver(publication: PublicationKey, room: &str) -> wire::ResourceSpec {
    let (parameters, settings) = audio_receiver_parameters();
    wire::ResourceSpec {
        settings: Some(settings),
        declaration: Some(wire::resource_spec::Declaration::Subscription(
            wire::SubscriptionSpec {
                publication_id: publication.as_str(),
                kind: wire::TrackKind::Audio as i32,
                source_room: room.into(),
                binding: Some(wire::TrackBinding {
                    transport: Some(wire::track_binding::Transport::Rtp(parameters)),
                }),
            },
        )),
    }
}

pub fn audio_receiver_parameters() -> (wire::RtpParameters, wire::ResourceSettings) {
    let settings = wire::ResourceSettings {
        enabled: Some(true),
        receive: Some(wire::resource_settings::Receive::Audio(
            wire::AudioReceiveOptions::default(),
        )),
    };
    let parameters = wire::RtpParameters {
        extmap_allow_mixed: None,
        mid: "audio".into(),
        codec: Some(wire::RtpCodecParameters {
            payload_type: Some(111),
            rtx_payload_type: None,
            feedback: vec![wire::RtcpFeedback::TransportCc.as_str().into()],
            format: Some(opus().into()),
        }),
        header_extensions: [
            wire::RtpHeaderExtensionType::RtpHeaderExtensionMid,
            wire::RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, uri)| wire::RtpHeaderExtensionParameters {
            uri: uri.as_str().into(),
            id: u32::try_from(index).unwrap().checked_add(1).unwrap(),
        })
        .collect(),
        encodings: vec![wire::RtpEncodingParameters {
            ssrc: Some(7),
            ..Default::default()
        }],
        rtcp: Some(wire::RtcpParameters {
            cname: "receiver".into(),
            reduced_size: false,
        }),
    };
    (parameters, settings)
}

pub fn sctp_binding(stream: u32) -> wire::TrackBinding {
    wire::SctpRtpInstance {
        stream_id: stream,
        primary: 3,
        rtcp_sender: 99,
    }
    .install(90_000, 1058)
    .track_binding()
}
pub fn owner() -> pulsebeam_app::owner::Owner {
    use pulsebeam_core::auth::{
        AuthorizationExpiry, VerifiedAuthorization,
        grants::{Action, Grant, GrantSet},
    };
    pulsebeam_app::owner::Owner::bind(
        ConnectionId::new(),
        VerifiedAuthorization {
            token_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
            project_id: *pulsebeam_core::auth::DEVELOPMENT_PROJECT_ID,
            participant_id: crate::client::track::test_utils::fixture_participant_id(),
            room_id: Some(RoomId::new("fixture").unwrap()),
            expiry: AuthorizationExpiry::from_unix_seconds(i64::MAX as u64),
            grants: GrantSet::new(vec![
                Grant::new(
                    vec!["*".into()],
                    vec![
                        Action::Join,
                        Action::Publish,
                        Action::Discover,
                        Action::Subscribe,
                    ],
                    None,
                    None,
                    None,
                )
                .unwrap(),
            ])
            .unwrap(),
        },
        0,
    )
    .unwrap()
}
pub fn permissions() -> super::ResourcePermissions {
    super::ResourcePermissions::Grants {
        default_room: Some(RoomId::new("fixture").unwrap()),
        grants: owner().authority().grants.clone(),
    }
}
#[cfg(test)]
pub const STORAGE: super::ExecutionStorage = super::ExecutionStorage {
    metadata: std::mem::size_of::<super::ExecutionCommand>(),
    data: |label, _| std::mem::size_of::<super::DataPublication>() + label.len(),
    rtp: |bytes, _| std::mem::size_of::<super::RtpPublication>() + bytes,
    receiver: |label, id, _| std::mem::size_of::<super::Receiver>() + label.len() + id.len(),
};
