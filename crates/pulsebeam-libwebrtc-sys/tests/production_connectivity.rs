#[path = "support/native_wake.rs"]
mod native_wake;

use native_test_support::{CallbackFlag, CallbackState, Shared};
use native_wake::wait_for_readiness;
use pulsebeam_webrtc_sys::*;
use std::{
    collections::{HashMap, HashSet},
    sync::atomic::Ordering,
    task::{Context, Wake, Waker},
    thread,
    time::{Duration, Instant},
};

fn wait(session: &mut Session) {
    wait_for_readiness(
        session,
        || Instant::now() + Duration::from_secs(15),
        "native connectivity readiness did not wake the actor",
    );
}

#[allow(
    clippy::disallowed_methods,
    reason = "this standalone test observes real SDK timing and sources that do not signal readiness"
)]
fn wait_native_tick() {
    thread::sleep(Duration::from_millis(1));
}

#[derive(Default)]
struct Events {
    complete: HashMap<(SessionPeerId, OperationId), Option<SessionDescription>>,
    gathered: HashSet<SessionPeerId>,
    channels: Vec<(SessionPeerId, SessionChannelId, Vec<u8>)>,
    messages: Vec<(SessionPeerId, PeerDataChannelMessage)>,
    usage: Vec<(SessionPeerId, i32)>,
    renegotiation: HashSet<SessionPeerId>,
    receivers: Vec<(SessionPeerId, SessionReceiverId)>,
}
impl Events {
    fn drain(&mut self, session: &mut Session, peers: [SessionPeerId; 2]) {
        for peer in peers {
            while let Some(event) = session.try_peer_event(peer).unwrap() {
                match event {
                    SessionEvent::DataChannelMessage(value) => self.messages.push((peer, value)),
                    SessionEvent::InterestingUsage { usage_pattern } => {
                        self.usage.push((peer, usage_pattern))
                    }
                    SessionEvent::RenegotiationNeeded => {
                        self.renegotiation.insert(peer);
                    }
                    SessionEvent::Track { receiver, .. } => self.receivers.push((peer, receiver)),
                    SessionEvent::OperationComplete(done) => {
                        assert!(
                            self.complete
                                .insert((peer, done.operation_id), done.result.unwrap())
                                .is_none()
                        );
                    }
                    SessionEvent::DataChannel { channel, label } => {
                        self.channels.push((peer, channel, label));
                    }
                    SessionEvent::IceGatheringStateChanged(IceGatheringState::Complete) => {
                        self.gathered.insert(peer);
                    }
                    _ => {}
                }
            }
        }
    }
    fn finish(
        &mut self,
        session: &mut Session,
        peers: [SessionPeerId; 2],
        peer: SessionPeerId,
        id: OperationId,
    ) -> Option<SessionDescription> {
        loop {
            self.drain(session, peers);
            if let Some(result) = self.complete.remove(&(peer, id)) {
                return result;
            }
            wait(session);
        }
    }
    fn gather(
        &mut self,
        session: &mut Session,
        peers: [SessionPeerId; 2],
        peer: SessionPeerId,
        description: SessionDescription,
    ) -> SessionDescription {
        let id = session.set_local_description(peer, description).unwrap();
        self.finish(session, peers, peer, id);
        while !self.gathered.contains(&peer) {
            self.drain(session, peers);
            if !self.gathered.contains(&peer) {
                wait(session);
            }
        }
        session.descriptions(peer).unwrap().local().unwrap().clone()
    }
}

struct NetworkDrop {
    owner: Shared<CallbackState<Option<Session>>>,
    finished: Shared<CallbackFlag>,
    rejected: Shared<CallbackState<Option<PeerErrorKind>>>,
    peer: SessionPeerId,
}
impl Wake for NetworkDrop {
    #[allow(
        clippy::disallowed_types,
        reason = "the standard Wake interface gives the native callback shared ownership"
    )]
    fn wake(self: std::sync::Arc<Self>) {
        self.owner.update(|owner| {
            if let Some(mut session) = owner.take() {
                self.rejected.update(|rejected| {
                    *rejected = session
                        .set_data_channel_message_observation(self.peer, false)
                        .err()
                        .map(|e| e.kind);
                });
                drop(session);
                self.finished.set(true, Ordering::SeqCst);
            }
        });
    }
}
#[test]
fn migrated_actor_preserves_native_channel_configuration_metadata_and_text_bytes() {
    let mut session = Session::new(Default::default()).unwrap();
    let mut config = RtcConfiguration::default();
    config.options.report_usage_pattern_delay_ms = Some(20);
    let peers = [
        session
            .create_peer_with_configuration(config.clone())
            .unwrap(),
        session.create_peer_with_configuration(config).unwrap(),
    ];
    for peer in peers {
        session
            .set_data_channel_message_observation(peer, true)
            .unwrap();
    }
    let start = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let label = b"actor\xff\0".to_vec();
    let protocol = b"protocol\x80\0".to_vec();
    let outgoing = session
        .create_channel_bytes(
            peers[0],
            &label,
            Some(DataChannelConfiguration {
                reliable: true,
                max_retransmit_time_ms: Some(-99),
                max_retransmits: Some(i32::MAX),
                protocol: protocol.clone(),
                ..Default::default()
            }),
        )
        .unwrap();
    let expected_label = label.clone();
    drop(label);
    let rejected = session
        .create_channel_bytes(
            peers[0],
            b"invalid",
            Some(DataChannelConfiguration {
                max_retransmit_time_ms: Some(1),
                max_retransmits: Some(1),
                ..Default::default()
            }),
        )
        .unwrap_err();
    assert_eq!(rejected.kind, PeerErrorKind::InvalidParameter);
    assert!(!rejected.message.is_empty());
    let mut events = Events::default();
    let id = session.create_offer(peers[0]).unwrap();
    let offer = events.finish(&mut session, peers, peers[0], id).unwrap();
    let offer = events.gather(&mut session, peers, peers[0], offer);
    let snapshot = thread::spawn(move || {
        let mut session = session;
        let id = session.set_remote_description(peers[1], offer).unwrap();
        events.finish(&mut session, peers, peers[1], id);
        let id = session.create_answer(peers[1]).unwrap();
        let answer = events.finish(&mut session, peers, peers[1], id).unwrap();
        let answer = events.gather(&mut session, peers, peers[1], answer);
        let id = session.set_remote_description(peers[0], answer).unwrap();
        events.finish(&mut session, peers, peers[0], id);
        let incoming = loop {
            events.drain(&mut session, peers);
            if let Some((_, incoming, _)) = events
                .channels
                .iter()
                .find(|(peer, _, label)| *peer == peers[1] && label == &expected_label)
                && session.channel_state(outgoing).unwrap() == DataChannelState::Open
                && session.channel_state(*incoming).unwrap() == DataChannelState::Open
            {
                break *incoming;
            }
            wait(&mut session);
        };
        for channel in [outgoing, incoming] {
            assert_eq!(session.channel_label(channel).unwrap(), expected_label);
            let config = session.channel_configuration(channel).unwrap();
            assert_eq!(config.protocol, protocol);
            assert_eq!(config.max_retransmit_time_ms, None);
            assert_eq!(config.max_retransmits, Some(65535));
            assert!(!config.reliable);
        }
        let message = DataChannelMessage { kind: DataChannelMessageKind::Text, bytes: vec![0xff, 0, 0x80] };
        let send_id = session.send_async(outgoing, message.clone()).unwrap();
        let (mut completed, mut received) = (false, false);
        while !completed || !received {
            while let Some(event) = session.try_channel_event(outgoing).unwrap() {
                if let DataChannelEvent::SendComplete(value) = event {
                    assert_eq!(value.send_id, send_id); value.result.unwrap(); completed = true;
                }
            }
            while let Some(event) = session.try_channel_event(incoming).unwrap() {
                if let DataChannelEvent::Message(value) = event { assert_eq!(value, message); assert!(!received); received = true; }
            }
            if !completed || !received { wait(&mut session); }
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while events.messages.len() < 2 {
            events.drain(&mut session, peers);
            assert!(Instant::now() < deadline, "missing native send/receive observation");
            if events.messages.len() < 2 {
                wait_native_tick();
            }
        }
        assert_eq!(events.messages.len(), 2);
        for (peer, logged) in &events.messages {
            assert_eq!(logged.label, expected_label);
            assert_eq!(logged.message, message);
            assert_eq!(logged.datachannel_id, session.channel_configuration(if *peer == peers[0] { outgoing } else { incoming }).unwrap().id.unwrap());
            assert_eq!(logged.direction, if *peer == peers[0] { DataChannelMessageDirection::Send } else { DataChannelMessageDirection::Receive });
            assert!(logged.unix_timestamp_ms >= start);
            assert!(logged.unix_timestamp_ms <= std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while events.usage.len() < 2 {
            events.drain(&mut session, peers);
            assert!(Instant::now() < deadline, "no actual scheduled SDK usage reports");
            wait_native_tick();
        }
        assert!(events.renegotiation.contains(&peers[0]));
        let operation = session.request_stats(peers[1]).unwrap();
        assert!(session.request_stats(peers[1]).is_err());
        let snapshot = loop {
            if let Some(SessionEvent::Stats(value)) = session.try_peer_event(peers[1]).unwrap() {
                if value.operation_id == operation { break value; }
            } else { wait(&mut session); }
        };
        assert!(snapshot.records().iter().any(|record| matches!(record, PeerStatsRecord::DataChannel(value)
            if value.label.as_deref() == Some(expected_label.as_slice()) && value.protocol.as_deref() == Some(protocol.as_slice()) && value.bytes_received == Some(3))));
        // Both directions/kinds, independent channel delivery and bounded log
        // overflow. Disable fences callbacks but retains already-copied values.
        let reverse = DataChannelMessage::binary([0x80, 0, 0xff, 4]);
        assert_eq!(session.send(incoming, reverse.clone()).unwrap(), DataChannelSendResult::Sent);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            events.drain(&mut session, peers);
            if events.messages.iter().filter(|(_, m)| m.message == reverse).count() == 2 { break; }
            assert!(Instant::now() < deadline);
            wait_native_tick();
        }
        let mut reverse_delivered = false;
        while let Some(event) = session.try_channel_event(outgoing).unwrap() { if let DataChannelEvent::Message(m) = event { assert_eq!(m, reverse); reverse_delivered = true; } }
        assert!(reverse_delivered);
        for peer in peers { events.drain(&mut session, peers); assert_eq!(session.peer_event_observation(peer).unwrap().dropped_control_events, 0); }
        let before = session.channel_counters(incoming).unwrap().messages_received;
        for i in 0..200_u16 {
            assert_eq!(session.send(outgoing, DataChannelMessage::binary(i.to_le_bytes())).unwrap(), DataChannelSendResult::Sent);
        }
        while session.channel_counters(incoming).unwrap().messages_received < before + 200 {
            assert!(Instant::now() < deadline);
            wait_native_tick();
        }
        for peer in peers { session.set_data_channel_message_observation(peer, false).unwrap(); }
        let copied = events.messages.len();
        events.drain(&mut session, peers);
        assert!(events.messages.len() > copied, "disable discarded queued copies");
        for peer in peers { assert!(session.peer_event_observation(peer).unwrap().dropped_control_events > 0); }
        while session.try_channel_event(incoming).unwrap().is_some() {}
        let before = session.channel_counters(incoming).unwrap().messages_received;
        let disabled = DataChannelMessage::binary(b"disabled observer still delivers".to_vec());
        assert_eq!(session.send(outgoing, disabled.clone()).unwrap(), DataChannelSendResult::Sent);
        while session.channel_counters(incoming).unwrap().messages_received == before {
            assert!(Instant::now() < deadline);
            wait_native_tick();
        }
        events.drain(&mut session, peers);
        assert!(!events.messages.iter().any(|(_, m)| m.message == disabled));
        let mut disabled_delivered = false;
        while let Some(event) = session.try_channel_event(incoming).unwrap() { if let DataChannelEvent::Message(m) = event { assert_eq!(m, disabled); disabled_delivered = true; } }
        assert!(disabled_delivered);
        for channel in [outgoing, incoming] { while session.try_channel_event(channel).unwrap().is_some() {} }
        session.set_data_channel_message_observation(peers[0], true).unwrap();
        let owner = Shared::new(CallbackState::default());
        owner.update(|owner| *owner = Some(session));
        let finished = Shared::<CallbackFlag>::default();
        let rejected = Shared::<CallbackState<Option<PeerErrorKind>>>::default();
        let waker = Waker::from(
            Shared::new(NetworkDrop {
                owner: owner.clone(),
                finished: finished.clone(),
                rejected: rejected.clone(),
                peer: peers[0],
            })
            .into_arc(),
        );
        owner.update(|owner| {
            let session = owner.as_mut().unwrap();
            while session.poll_ready(&mut Context::from_waker(&waker)).is_ready() {}
            session
                .send_async(
                    outgoing,
                    DataChannelMessage::binary(b"native-network-final-owner".to_vec()),
                )
                .unwrap();
        });
        while !finished.get(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "network callback did not retire final actor"
            );
            wait_native_tick();
        }
        assert_eq!(
            rejected.read(|kind| *kind),
            Some(PeerErrorKind::UnsupportedOperation),
            "did not enter the actual SDK network role"
        );
        assert!(owner.read(Option::is_none));
        loop {
            match ControlledWorld::acquire(1337, Duration::from_secs(2)) {
                Ok(world) => { drop(world); break; }
                Err(_) => {
                    assert!(
                        Instant::now() < deadline,
                        "network-role deferred graph did not retire"
                    );
                    wait_native_tick();
                }
            }
        }
        snapshot
    }).join().unwrap();
    assert!(
        snapshot
            .records()
            .iter()
            .any(|record| matches!(record, PeerStatsRecord::DataChannel(_)))
    );
}

#[test]
fn migrated_actor_keeps_reused_native_sender_ids_as_distinct_resources() {
    fn negotiate(session: &mut Session, peers: [SessionPeerId; 2], events: &mut Events) {
        let id = session.create_offer(peers[0]).unwrap();
        let offer = events.finish(session, peers, peers[0], id).unwrap();
        let id = session
            .set_local_description(peers[0], offer.clone())
            .unwrap();
        events.finish(session, peers, peers[0], id);
        let id = session.set_remote_description(peers[1], offer).unwrap();
        events.finish(session, peers, peers[1], id);
        let id = session.create_answer(peers[1]).unwrap();
        let answer = events.finish(session, peers, peers[1], id).unwrap();
        let id = session
            .set_local_description(peers[1], answer.clone())
            .unwrap();
        events.finish(session, peers, peers[1], id);
        let id = session.set_remote_description(peers[0], answer).unwrap();
        events.finish(session, peers, peers[0], id);
    }
    let mut session = Session::builder(Default::default())
        .encoded_audio()
        .build()
        .unwrap();
    let peers = [
        session.create_peer(Default::default()).unwrap(),
        session.create_peer(Default::default()).unwrap(),
    ];
    let source = session.create_opus_source(1).unwrap();
    let retired = session
        .publish_opus(
            peers[0],
            source,
            "actor-reused-id",
            RtpTransceiverDirection::SendOnly,
        )
        .unwrap();
    let old_sender = session.sender(retired).unwrap();
    let old_receiver = session.receiver(retired).unwrap();
    session
        .register_sender_packet_observer(old_sender, 2)
        .unwrap();
    let native_id = session.sender_native_id(old_sender).unwrap();
    let session = thread::spawn(move || {
        let mut session = session;
        let mut events = Events::default();
        negotiate(&mut session, peers, &mut events);
        session.stop_standard(retired).unwrap();
        negotiate(&mut session, peers, &mut events);
        assert!(session.transceiver_stopped(retired).unwrap());
        let source = session.create_opus_source(1).unwrap();
        let replacement = session
            .publish_opus(
                peers[0],
                source,
                "actor-reused-id",
                RtpTransceiverDirection::SendOnly,
            )
            .unwrap();
        let new_sender = session.sender(replacement).unwrap();
        let new_receiver = session.receiver(replacement).unwrap();
        assert_eq!(session.sender_native_id(new_sender).unwrap(), native_id);
        assert_ne!(retired, replacement);
        assert_ne!(old_sender, new_sender);
        assert_ne!(old_receiver, new_receiver);
        assert_eq!(session.sender(replacement).unwrap(), new_sender);
        session
            .register_sender_packet_observer(new_sender, 2)
            .unwrap();
        session
            .unregister_sender_packet_observer(old_sender)
            .unwrap();
        assert!(
            session
                .register_sender_packet_observer(new_sender, 2)
                .is_err(),
            "old observer retirement must not unregister the new endpoint"
        );
        session.close_peer(peers[0]).unwrap();
        session.close_peer(peers[1]).unwrap();
        assert_eq!(session.sender_native_id(old_sender).unwrap(), native_id);
        session
    })
    .join()
    .unwrap();
    let mut session = session;
    session.shutdown().unwrap();
}

#[test]
fn migrated_actor_replaces_audio_tracks() {
    let mut session = Session::builder(SessionConfig {
        video_format: Some(VideoCodecFormat::new("VP8")),
    })
        .encoded_audio()
        .build()
        .unwrap();
    let peers = [
        session.create_peer(Default::default()).unwrap(),
        session.create_peer(Default::default()).unwrap(),
    ];
    let old = session.create_opus_source(1).unwrap();
    let tx = session
        .publish_opus(
            peers[0],
            old,
            "before-audio",
            RtpTransceiverDirection::SendOnly,
        )
        .unwrap();
    let sender = session.sender(tx).unwrap();
    assert_eq!(session.sender(tx).unwrap(), sender);
    let mut events = Events::default();
    let id = session.create_offer(peers[0]).unwrap();
    let offer = events.finish(&mut session, peers, peers[0], id).unwrap();
    let offer = events.gather(&mut session, peers, peers[0], offer);
    thread::spawn(move || {
        let id = session.set_remote_description(peers[1], offer).unwrap();
        events.finish(&mut session, peers, peers[1], id);
        let id = session.create_answer(peers[1]).unwrap();
        let answer = events.finish(&mut session, peers, peers[1], id).unwrap();
        let answer = events.gather(&mut session, peers, peers[1], answer);
        let id = session.set_remote_description(peers[0], answer).unwrap();
        events.finish(&mut session, peers, peers[0], id);
        let deadline = Instant::now() + Duration::from_secs(15);
        while peers
            .iter()
            .any(|p| session.peer_connection_state(*p).unwrap() != ConnectionState::Connected)
        {
            events.drain(&mut session, peers);
            assert!(Instant::now() < deadline);
            wait_native_tick();
        }
        events.drain(&mut session, peers);
        let audio = events
            .receivers
            .iter()
            .find(|(p, r)| {
                *p == peers[1] && session.receiver_media_type(*r).unwrap() == MediaType::Audio
            })
            .unwrap()
            .1;
        session.attach_encoded_audio(audio).unwrap();
        let first = OpusInputFrame {
            data: include_bytes!("fixtures/simulation-tone-440.opus").to_vec(),
            rtp_timestamp: 0,
            samples_per_channel: 960,
        };
        session.push_opus(old, &first).unwrap();
        loop {
            if let Some(frame) = session.try_audio_frame(audio).unwrap() {
                assert_eq!(frame.data, first.data);
                break;
            }
            assert!(Instant::now() < deadline);
            wait_native_tick();
        }
        let replacement = session.create_opus_source(1).unwrap();
        let video = session.create_video_source().unwrap();
        session
            .replace_audio_source(sender, Some(replacement), "after-audio")
            .unwrap();
        assert!(
            session
                .replace_video_source(sender, Some(video), "wrong-kind")
                .is_err()
        );
        assert!(session.set_sender_enabled(sender, true).unwrap());
        session.close_source(old).unwrap();
        let next = OpusInputFrame {
            data: include_bytes!("fixtures/simulation-tone-880.opus").to_vec(),
            rtp_timestamp: 960,
            ..first.clone()
        };
        assert_ne!(first.data, next.data);
        session.push_opus(replacement, &next).unwrap();
        loop {
            if let Some(frame) = session.try_audio_frame(audio).unwrap() {
                assert_eq!(frame.data, next.data);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "replacement source never reached native transport"
            );
            wait_native_tick();
        }
        session.replace_audio_source(sender, None, "").unwrap();
        assert_eq!(
            session.set_sender_enabled(sender, true).unwrap_err().kind,
            PeerErrorKind::Closed
        );
        let detached = OpusInputFrame {
            rtp_timestamp: 1920,
            ..first
        };
        // The existing producer boundary rejects input once SDK SetTrack
        // detaches its sink. This is native backpressure, not accepted media.
        let rejected = session.push_opus(replacement, &detached).unwrap_err();
        assert_eq!(rejected.message, "Backpressure");
        let quiet = Instant::now() + Duration::from_millis(150);
        while Instant::now() < quiet {
            assert!(
                session.try_audio_frame(audio).unwrap().is_none(),
                "detached native source still delivered media"
            );
            wait_native_tick();
        }
        session.close_peer(peers[0]).unwrap();
        assert_eq!(
            session
                .replace_audio_source(sender, None, "")
                .unwrap_err()
                .kind,
            PeerErrorKind::Closed
        );
        session.shutdown().unwrap();
    })
    .join()
    .unwrap();
}
