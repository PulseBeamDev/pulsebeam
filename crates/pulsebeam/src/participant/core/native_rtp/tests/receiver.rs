mod video;

use super::*;
use crate::rtp::{AUDIO_FREQUENCY, MediaTime, RtpPacket};

fn receiver_spec(
    track: PublicationKey,
    room: &str,
    mid: &str,
    ssrc: u32,
    enabled: bool,
) -> wire::ResourceSpec {
    let mut source = spec(enabled);
    source.settings.as_mut().unwrap().receive =
        Some(wire::resource_settings::Receive::Audio(Default::default()));
    let Some(resource_spec::Declaration::Publication(publication)) = source.declaration.take()
    else {
        panic!("source fixture")
    };
    let Some(wire::publication_spec::Kind::Audio(audio)) = publication.kind else {
        panic!("audio fixture")
    };
    let Some(wire::track_binding::Transport::Rtp(mut parameters)) =
        audio.binding.unwrap().transport
    else {
        panic!("RTP fixture")
    };
    parameters.mid = mid.into();
    parameters.encodings[0].ssrc = Some(ssrc);
    parameters.rtcp.as_mut().unwrap().cname = "component-receiver-cname".into();
    source.declaration = Some(resource_spec::Declaration::Subscription(
        wire::SubscriptionSpec {
            publication_id: track.as_str(),
            kind: wire::TrackKind::Audio as i32,
            source_room: room.into(),
            binding: Some(wire::TrackBinding {
                transport: Some(wire::track_binding::Transport::Rtp(parameters)),
            }),
        },
    ));
    source
}

fn desire(
    participant: &mut NativeParticipant,
    sink: &mut MockParticipantSink,
    reference: u64,
    revision: u64,
    spec: Option<wire::ResourceSpec>,
) {
    participant.change(reference, revision, spec, sink);
    for _ in 0..16 {
        if !participant.advance_native_source(sink) {
            break;
        }
    }
    assert!(participant.disconnect_reason.is_none());
}

pub(super) fn check_prebound(source: &Track) {
    let mut participant = participant_with_capabilities(capabilities());
    let mut sink = MockParticipantSink::new();
    let id = source.id();
    participant
        .signaling
        .observe_participant(wire::Participant {
            participant_id: source.meta().origin.as_str().to_owned(),
            room_id: source.meta().room.room.as_str().into(),
        })
        .unwrap();
    let mut handles = slotmap::SlotMap::<TrackHandle, _>::with_key();
    let handle = handles.insert(id);
    participant.add_track_candidate(handle, source.clone());
    participant.apply(
        crate::participant::effect::ParticipantEffect::TrackSubscribed { publication_id: id },
        Some(handle),
    );
    assert!(!participant.native_receivers.contains_source(id));
    desire(
        &mut participant,
        &mut sink,
        1,
        1,
        Some(receiver_spec(
            id,
            source.meta().room.room.as_str(),
            "prebound",
            321,
            true,
        )),
    );
    assert_eq!(participant.live(1, 1).publication_id, id.as_str());
    assert!(participant.native_receivers.can_write_rtp(
        Mid::from("prebound"),
        id,
        321.into(),
        111u8.into()
    ));
}

pub(super) fn check(source: &Track) {
    let mut participant = participant_with_capabilities(capabilities());
    let mut sink = MockParticipantSink::new();
    let id = source.id();
    participant
        .signaling
        .observe_participant(wire::Participant {
            participant_id: source.meta().origin.as_str().to_owned(),
            room_id: source.meta().room.room.as_str().into(),
        })
        .unwrap();
    let mut handles = slotmap::SlotMap::<TrackHandle, _>::with_key();
    let handle = handles.insert(id);
    participant.add_track_candidate(handle, source.clone());
    let first = receiver_spec(id, source.meta().room.room.as_str(), "listen", 321, true);
    pulsebeam_proto::state::validation::validate_spec(&first).expect("valid receiving fixture");
    desire(&mut participant, &mut sink, 1, 1, Some(first.clone()));
    assert!(participant.result(1).is_none());
    let mid = Mid::from("listen");
    assert!(participant.downstream.audio.has_slot(mid));
    assert_eq!(participant.transport.stream_tx_ssrc(mid), Some(321.into()));
    assert_eq!(
        participant
            .transport
            .preferred_send_pt(mid, MediaKind::Audio),
        Some(111u8.into())
    );
    assert!(
        !participant
            .native_receivers
            .can_write_rtp(mid, id, 321.into(), 111u8.into())
    );
    participant.native_source_binding(id, handle, true);
    for _ in 0..16 {
        if !participant.advance_native_source(&mut sink) {
            break;
        }
    }
    assert_eq!(participant.live(1, 1).track, track_descriptor(source));
    desire(
        &mut participant,
        &mut sink,
        1,
        2,
        Some(receiver_spec(
            id,
            source.meta().room.room.as_str(),
            "changed",
            399,
            true,
        )),
    );
    participant.rejected(1, 2, wire::FailureCode::InvalidConfiguration);
    assert!(
        participant
            .transport
            .stream_tx_ssrc(Mid::from("changed"))
            .is_none()
    );
    assert_eq!(participant.transport.stream_tx_ssrc(mid), Some(321.into()));
    let second = receiver_spec(id, source.meta().room.room.as_str(), "second", 322, true);
    desire(&mut participant, &mut sink, 3, 3, Some(second));
    assert_eq!(participant.live(3, 3).publication_id, id.as_str());
    let mut packet = RtpPacket {
        rtp_ts: MediaTime::new(960, AUDIO_FREQUENCY),
        ..Default::default()
    };
    assert!(packet.ext_vals.audio_level.is_none());
    participant.on_track_packet(handle, &packet, None);
    let mut outputs = Vec::new();
    while let Some(write) = participant.stream_writer.pop() {
        let StreamWrite::Audio {
            pkt,
            publication_id,
            mid,
            ssrc,
            pt,
        } = write
        else {
            panic!("audio output")
        };
        assert_eq!(publication_id, id);
        assert_eq!(pt, 111u8.into());
        assert!(!pkt.marker);
        outputs.push((mid, ssrc));
    }
    assert_eq!(
        outputs,
        vec![(mid, 321.into()), (Mid::from("second"), 322.into())]
    );
    desire(
        &mut participant,
        &mut sink,
        4,
        4,
        Some(receiver_spec(
            id,
            source.meta().room.room.as_str(),
            "collision",
            322,
            true,
        )),
    );
    participant.gone(4, wire::FailureCode::Incompatible);
    assert!(
        participant
            .transport
            .stream_tx_ssrc(Mid::from("collision"))
            .is_none()
    );
    assert!(
        !participant
            .downstream
            .audio
            .has_slot(Mid::from("collision"))
    );
    assert_eq!(
        participant.transport.stream_tx_ssrc(Mid::from("second")),
        Some(322.into())
    );
    video::check(&mut participant, &mut sink, &mut handles, source);
    packet.seq_no = 2u64.into();
    packet.rtp_ts = MediaTime::new(1920, AUDIO_FREQUENCY);
    participant.on_track_packet(handle, &packet, None);
    desire(
        &mut participant,
        &mut sink,
        1,
        13,
        Some(receiver_spec(
            id,
            source.meta().room.room.as_str(),
            "listen",
            321,
            false,
        )),
    );
    participant.live(1, 13);
    assert!(
        !participant
            .native_receivers
            .can_write_rtp(mid, id, 321.into(), 111u8.into())
    );
    assert!(
        matches!(participant.stream_writer.pop(), Some(StreamWrite::Audio { mid, .. }) if mid == Mid::from("second"))
    );
    assert!(participant.stream_writer.pop().is_none());
    desire(&mut participant, &mut sink, 1, 14, Some(first));
    participant.live(1, 14);
    assert!(
        participant
            .native_receivers
            .can_write_rtp(mid, id, 321.into(), 111u8.into())
    );
    desire(&mut participant, &mut sink, 1, 15, None);
    assert!(!participant.downstream.audio.has_slot(mid));
    assert!(participant.downstream.audio.has_slot(Mid::from("second")));
    assert!(participant.transport.stream_tx_ssrc(mid).is_none());
    assert!(
        participant
            .transport
            .stream_tx_ssrc(Mid::from("second"))
            .is_some()
    );
    assert_eq!(sink.owned_unsubscribes, [5, 7, 1].map(resource));
    participant.complete_native_resource_cutoff(resource(1), true);
    assert!(matches!(
        participant.outcome(1, 15),
        wire::control_result::Outcome::Retired(_)
    ));
    participant.native_source_binding(id, handle, false);
    participant.native_source_binding(id, handle, true);
    for _ in 0..16 {
        if !participant.advance_native_source(&mut sink) {
            break;
        }
    }
    assert!(
        !participant
            .native_receivers
            .can_write_rtp(mid, id, 321.into(), 111u8.into())
    );
    assert!(participant.native_receivers.can_write_rtp(
        Mid::from("second"),
        id,
        322.into(),
        111u8.into()
    ));
    participant.native_source_removed(id, crate::participant::effect::TrackRemoval::SourceEnded);
    for _ in 0..16 {
        if !participant.advance_native_source(&mut sink) {
            break;
        }
    }
    assert!(
        participant
            .transport
            .stream_tx_ssrc(Mid::from("second"))
            .is_none()
    );
    assert!(!participant.downstream.audio.has_slot(Mid::from("second")));
    assert_eq!(sink.owned_unsubscribes, [5, 7, 1, 3].map(resource));
    assert!(participant.disconnect_reason.is_none());
}
