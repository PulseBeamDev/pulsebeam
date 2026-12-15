use super::*;
use crate::media::{Rid, SimulcastLayer};
use crate::rtp::test_utils::H264StreamBuilder;

fn receiver_spec(track: PublicationKey, room: &str, mid: &str, ssrc: u32) -> wire::ResourceSpec {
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
    wire::ResourceSpec {
        declaration: Some(resource_spec::Declaration::Subscription(wire::SubscriptionSpec {
            publication_id: track.as_str(),
            kind: wire::TrackKind::Video as i32,
            source_room: room.into(),
            binding: Some(wire::TrackBinding { transport: Some(wire::track_binding::Transport::Rtp(wire::RtpParameters {
                extmap_allow_mixed: None,
                mid: mid.into(),
                codec: Some(wire::RtpCodecParameters { payload_type: Some(96), format: Some(format.into()), feedback: vec![wire::RtcpFeedback::TransportCc.as_str().into()], ..Default::default() }),
                encodings: vec![wire::RtpEncodingParameters { ssrc: Some(ssrc), ..Default::default() }],
                rtcp: Some(wire::RtcpParameters { cname: "component-video-receiver".into(), reduced_size: false }),
                header_extensions: vec![wire::RtpHeaderExtensionParameters { id: 1, uri: wire::RtpHeaderExtensionType::RtpHeaderExtensionMid.as_str().into() }, wire::RtpHeaderExtensionParameters { id: 2, uri: wire::RtpHeaderExtensionType::RtpHeaderExtensionTransportCcDraft01.as_str().into() }],
            })) }),
        })),
        settings: Some(wire::ResourceSettings { enabled: Some(true), receive: Some(wire::resource_settings::Receive::Video(wire::VideoReceiveOptions { min_height: Some(1), min_fps: Some(1), ..Default::default() })) }),
    }
}

fn feed(tx: &mut track::UpstreamTrack, frames: &mut H264StreamBuilder, height: u16) {
    // One stream, one temporal target at 50 kbps. VLA dimensions are zero based.
    let [wh, wl] = height.saturating_mul(2).saturating_sub(1).to_be_bytes();
    let [hh, hl] = height.saturating_sub(1).to_be_bytes();
    let mut last_arrival = Instant::now();
    for (index, packet) in frames.keyframe(2).into_iter().enumerate() {
        last_arrival = packet.arrival_ts;
        let mut incoming = primary_packet(&packet);
        if index == 0 {
            incoming.extensions.push(pulsebeam_rtc::RtpExtension {
                uri: pulsebeam_core::vla::URI.into(),
                value: bytes::Bytes::from(vec![1, 0, 50, wh, wl, hh, hl, 30]),
            });
        }
        tx.monitor.measure_fabric(Some(Rid::from("q")), &incoming);
    }
    tx.poll_stats(last_arrival);
}

pub(super) fn check(
    participant: &mut NativeParticipant,
    sink: &mut MockParticipantSink,
    handles: &mut slotmap::SlotMap<TrackHandle, PublicationKey>,
    audio: &Track,
) {
    let mut meta = audio.meta().clone();
    meta.id = meta.connection_id.fixture_publication_at(
        TrackKind::Video,
        "camera",
        std::num::NonZeroU64::new(2).unwrap(),
    );
    meta.track_id = Some(entity::TrackId::new("camera").unwrap());
    let id = meta.id;
    participant
        .downstream
        .update_bitrate(Instant::now(), crate::bitrate::Bitrate::from(2_000_000));
    let (mut tx, mut video) = track::new_video(meta, vec![SimulcastLayer::new("q")]);
    let first = receiver_spec(id, audio.meta().room.room.as_str(), "video-a", 801);
    let Some(resource_spec::Declaration::Subscription(subscription)) = &first.declaration else {
        unreachable!()
    };
    let Some(wire::track_binding::Transport::Rtp(parameters)) = subscription
        .binding
        .as_ref()
        .and_then(|binding| binding.transport.as_ref())
    else {
        unreachable!()
    };
    let Track::Video(source) = &mut video else {
        unreachable!()
    };
    source.format = parameters
        .codec
        .as_ref()
        .and_then(|codec| codec.media_format().cloned());
    let handle = handles.insert(id);
    participant.add_track_candidate(handle, video);
    for (reference, spec) in [
        (5, first.clone()),
        (
            7,
            receiver_spec(id, audio.meta().room.room.as_str(), "video-b", 803),
        ),
    ] {
        pulsebeam_proto::state::validation::validate_spec(&spec).unwrap();
        desire(participant, sink, reference, reference, Some(spec));
        assert!(participant.result(reference).is_none());
        if reference == 5 {
            let blocked = Mid::from("blocked");
            assert!(participant.downstream.video.install_owned_slot(
                blocked,
                None,
                803.into(),
                96u8.into()
            ));
            desire(
                participant,
                sink,
                6,
                6,
                Some(receiver_spec(
                    id,
                    audio.meta().room.room.as_str(),
                    "blocked",
                    803,
                )),
            );
            participant.gone(6, wire::FailureCode::Incompatible);
            assert!(participant.transport.stream_tx_ssrc(blocked).is_none());
            assert!(participant.downstream.video.has_slot(blocked));
            participant.downstream.video.remove_owned_slot(blocked);
        }
    }
    participant.native_source_binding(id, handle, true);
    for _ in 0..16 {
        if !participant.advance_native_source(sink) {
            break;
        }
    }
    for index in [5, 7] {
        assert_eq!(participant.live(index, index).publication_id, id.as_str());
    }
    let a = Mid::from("video-a");
    let b = Mid::from("video-b");
    for (reference, mid, ssrc) in [(5, a, 801), (7, b, 803)] {
        assert_eq!(
            participant.local_rtp_receiver(resource(reference)),
            Some(handle)
        );
        assert_eq!(participant.transport.stream_tx_ssrc(mid), Some(ssrc.into()));
        assert_eq!(
            participant
                .transport
                .preferred_send_pt(mid, MediaKind::Video),
            Some(96u8.into())
        );
    }
    let allocated =
        |p: &NativeParticipant, mid: Mid| p.direct_selected_target(mid.into(), id, None).is_some();
    let mut frames = H264StreamBuilder::new(991, 100, 0, Instant::now());
    feed(&mut tx, &mut frames, 180);
    let mut updated = receiver_spec(id, audio.meta().room.room.as_str(), "video-a", 801);
    let Some(wire::resource_settings::Receive::Video(options)) = updated
        .settings
        .as_mut()
        .and_then(|settings| settings.receive.as_mut())
    else {
        unreachable!()
    };
    options.min_fps = Some(2);
    desire(participant, sink, 5, 8, Some(updated));
    participant.live(5, 8);
    let mut bounded = receiver_spec(id, audio.meta().room.room.as_str(), "video-a", 801);
    let Some(wire::resource_settings::Receive::Video(options)) = bounded
        .settings
        .as_mut()
        .and_then(|settings| settings.receive.as_mut())
    else {
        unreachable!()
    };
    options.max_height = Some(180);
    desire(participant, sink, 5, 9, Some(bounded.clone()));
    participant.live(5, 9);
    participant.update_downstream_allocations(Instant::now());
    assert!(allocated(participant, a) && allocated(participant, b));
    assert!(participant.whole_video_allowed(resource(5)));
    feed(&mut tx, &mut frames, 720);
    assert!(!participant.whole_video_allowed(resource(5)));
    assert!(participant.whole_video_allowed(resource(7)));
    participant.update_downstream_allocations(Instant::now());
    feed(&mut tx, &mut frames, 180);
    assert!(!allocated(participant, a) && allocated(participant, b));
    participant.update_downstream_allocations(Instant::now());
    assert!(allocated(participant, a) && allocated(participant, b));
    if let Some(wire::resource_settings::Receive::Video(options)) = bounded
        .settings
        .as_mut()
        .and_then(|settings| settings.receive.as_mut())
    {
        options.max_height = Some(1);
    }
    desire(participant, sink, 5, 10, Some(bounded));
    participant.live(5, 10);
    participant.update_downstream_allocations(Instant::now());
    assert!(!allocated(participant, a) && allocated(participant, b));
    desire(participant, sink, 5, 11, None);
    assert!(!participant.downstream.video.has_slot(a));
    assert!(participant.downstream.video.has_slot(b));
    participant.complete_native_resource_cutoff(resource(5), true);
    assert!(matches!(
        participant.outcome(5, 11),
        wire::control_result::Outcome::Retired(_)
    ));
    participant.native_source_removed(id, crate::participant::effect::TrackRemoval::Withdrawn);
    participant.remove_track_candidate(handle, id);
    for _ in 0..16 {
        if !participant.advance_native_source(sink) {
            break;
        }
    }
    assert_eq!(participant.local_rtp_receiver(resource(7)), None);
    desire(participant, sink, 7, 12, None);
    assert!(!participant.downstream.video.has_slot(b));
    assert!(
        participant
            .transport
            .stream_tx_ssrc(Mid::from("second"))
            .is_some()
    );
    participant.complete_native_resource_cutoff(resource(7), true);
    assert!(matches!(
        participant.outcome(7, 12),
        wire::control_result::Outcome::Retired(_)
    ));
    assert!(participant.disconnect_reason.is_none());
}
