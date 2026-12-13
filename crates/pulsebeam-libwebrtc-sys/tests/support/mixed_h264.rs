use super::*;
use h264::KEY;
fn unit(world: &ControlledWorld, profile: EncodedVideoProfile, tag: u8) -> EncodedVideoAccessUnit {
    let mut data = KEY.to_vec();
    // An unregistered-user-data SEI, not a fabricated decoded-pixel witness.
    data.extend_from_slice(&[0, 0, 0, 1, 6, 5, 17]);
    data.extend_from_slice(&[tag; 16]);
    data.extend_from_slice(&[tag, 128]);
    EncodedVideoAccessUnit {
        data,
        width: if profile == EncodedVideoProfile::SimulcastL1T1 {
            320
        } else {
            16
        },
        height: if profile == EncodedVideoProfile::SimulcastL1T1 {
            180
        } else {
            16
        },
        timestamp_us: world.now().as_micros().try_into().unwrap(),
        key_frame: true,
        qp: None,
        metadata: EncodedVideoMetadata {
            codec: EncodedVideoCodec::H264 {
                base_layer_sync: false,
            },
            simulcast_index: None,
            temporal_index: (profile == EncodedVideoProfile::L1T3).then_some(0),
        },
    }
}
fn contains_tag(frame: &EncodedReceivedVideoFrame, tag: u8) -> bool {
    frame.data.windows(16).any(|bytes| bytes == [tag; 16])
}
fn run_pair(profiles: [EncodedVideoProfile; 2], impaired: bool) -> Trace {
    eprintln!("CONTROLLED_MEDIA_BEGIN");
    let trace = run_pair_inner(profiles, impaired);
    eprintln!("CONTROLLED_MEDIA_END");
    trace
}
fn run_pair_inner(profiles: [EncodedVideoProfile; 2], impaired: bool) -> Trace {
    let world = ControlledWorld::acquire(1209, Duration::from_secs(10)).unwrap();
    let network = world.create_network().unwrap();
    let endpoints: Vec<_> = [Ipv4Addr::new(10, 83, 0, 1), Ipv4Addr::new(10, 83, 0, 2)]
        .into_iter()
        .map(|ip| network.register_endpoint(ip.into()).unwrap())
        .collect();
    let mut peers = [0, 1].map(|who| Endpoint::new(h264_session(&world, &endpoints[who])));
    let sources = profiles.map(|profile| {
        peers[0]
            .session
            .create_video_source_with_profile(profile)
            .unwrap()
    });
    let senders = [0, 1].map(|i| {
        let rids = if profiles[i] == EncodedVideoProfile::SimulcastL1T1 {
            vec!["q".into(), "h".into(), "f".into()]
        } else {
            Vec::new()
        };
        let transceiver = peers[0]
            .session
            .publish_video(
                peers[0].peer,
                sources[i],
                &format!("mixed-{i}"),
                RtpTransceiverDirection::SendOnly,
                &rids,
            )
            .unwrap();
        peers[0].session.sender(transceiver).unwrap()
    });
    let mut observations = Observations {
        impaired,
        encoded_video_only: true,
        ..Observations::default()
    };
    observations.negotiate_with_layers(&world, &network, &mut peers, 0, true);
    for (i, sender) in senders.iter().enumerate() {
        if profiles[i] == EncodedVideoProfile::L1T3 {
            let mut parameters = peers[0].session.get_sender_parameters(*sender).unwrap();
            let mut encodings = parameters.encodings();
            encodings[0].set_scalability_mode(Some(b"L1T3"));
            parameters.set_encodings(&encodings);
            peers[0]
                .session
                .set_sender_parameters(*sender, &parameters)
                .unwrap();
        }
    }
    for round in 0..3 {
        if round > 0 {
            world.advance(Duration::from_millis(40)).unwrap();
        }
        let before = observations.trace.encoded_video.len();
        for i in 0..2 {
            if round > 0 && profiles[i] == EncodedVideoProfile::SimulcastL1T1 {
                continue;
            }
            push_h264(
                &mut peers[0].session,
                sources[i],
                unit(&world, profiles[i], 0x51 + i as u8),
                profiles[i] == EncodedVideoProfile::SimulcastL1T1,
            );
        }
        let mut declined = [false; 2];
        let mut done = false;
        for tick in 0..2000 {
            // Continue capture under caller-driven progress. A lost bootstrap
            // keyframe cannot be recovered from a source that never pushes again.
            if tick > 0 && tick % 40 == 0 {
                for i in 0..2 {
                    if profiles[i] != EncodedVideoProfile::SimulcastL1T1 {
                        push_h264(
                            &mut peers[0].session,
                            sources[i],
                            unit(&world, profiles[i], 0x51 + i as u8),
                            false,
                        );
                    }
                }
            }
            observations.step(&world, &network, &mut peers, true);
            for i in 0..2 {
                if let Some(error) = peers[0]
                    .session
                    .take_video_encoder_error(sources[i])
                    .unwrap()
                {
                    assert_eq!(profiles[i], EncodedVideoProfile::SimulcastL1T1);
                    assert_eq!(error, CodecError::InvalidConfiguration);
                    declined[i] = true;
                    observations
                        .trace
                        .events
                        .push(format!("source-{i}:native-collapsed-simulcast"));
                }
            }
            done = (0..2).all(|i| {
                if profiles[i] == EncodedVideoProfile::SimulcastL1T1 {
                    round > 0 || declined[i]
                } else {
                    observations.trace.encoded_video[before..]
                        .iter()
                        .any(|(_, frame)| contains_tag(frame, 0x51 + i as u8))
                }
            });
            if done {
                break;
            }
            world.advance(Duration::from_millis(1)).unwrap();
        }
        assert!(
            done,
            "mixed source progress exhausted: {profiles:?} impaired={impaired} round={round}; tail={:?}",
            &observations.trace.events[observations.trace.events.len().saturating_sub(30)..]
        );
        for i in 0..2 {
            if profiles[i] != EncodedVideoProfile::SimulcastL1T1 {
                let frame = &observations.trace.encoded_video[before..]
                    .iter()
                    .find(|(_, frame)| contains_tag(frame, 0x51 + i as u8))
                    .unwrap()
                    .1;
                assert_eq!(
                    frame.ssrc,
                    peers[0].session.sender_ssrc(senders[i]).unwrap()
                );
                assert_eq!(frame.data, unit(&world, profiles[i], 0x51 + i as u8).data);
                // Negotiated DD describes even L1T1's base temporal layer.
                // Its native inference is not an input metadata echo.
                assert_eq!(frame.temporal_index, Some(0));
                assert!(
                    peers[0]
                        .session
                        .video_feedback(sources[i])
                        .unwrap()
                        .1
                        .is_some()
                );
            }
        }
    }
    // Replace one sender across profiles without rebuilding its peer/factory.
    let replacement_profile = if profiles[0] == EncodedVideoProfile::L1T3 {
        EncodedVideoProfile::L1T1
    } else {
        EncodedVideoProfile::L1T3
    };
    let replacement = peers[0]
        .session
        .create_video_source_with_profile(replacement_profile)
        .unwrap();
    peers[0]
        .session
        .replace_video_source(senders[0], Some(replacement), "mixed-replacement")
        .unwrap();
    let mut parameters = peers[0].session.get_sender_parameters(senders[0]).unwrap();
    let mut encodings = parameters.encodings();
    encodings[0].set_scalability_mode(
        (replacement_profile == EncodedVideoProfile::L1T3).then_some(b"L1T3"),
    );
    parameters.set_encodings(&encodings);
    peers[0]
        .session
        .set_sender_parameters(senders[0], &parameters)
        .unwrap();
    // Caller-driven reconfiguration progress, not an implicit SetTrack ack.
    for _ in 0..20 {
        observations.step(&world, &network, &mut peers, true);
        world.advance(Duration::from_millis(1)).unwrap();
    }
    peers[0].session.close_source(sources[0]).unwrap();
    world.advance(Duration::from_millis(40)).unwrap();
    let sibling = profiles[1] != EncodedVideoProfile::SimulcastL1T1;
    let before = observations.trace.encoded_video.len();
    let mut delivered = false;
    for step in 0..2000 {
        // Native source/mode reconfiguration may drop its first frame. Keep
        // publishing within the caller's explicit capture/progress budget.
        if step % 40 == 0 {
            peers[0]
                .session
                .push_video(replacement, unit(&world, replacement_profile, 0x71))
                .unwrap();
            if sibling {
                peers[0]
                    .session
                    .push_video(sources[1], unit(&world, profiles[1], 0x72))
                    .unwrap();
            }
        }
        observations.step(&world, &network, &mut peers, true);
        assert!(
            peers[0]
                .session
                .take_video_encoder_error(replacement)
                .unwrap()
                .is_none()
        );
        let fresh = &observations.trace.encoded_video[before..];
        delivered = [(0, replacement_profile, 0x71), (1, profiles[1], 0x72)]
            .into_iter()
            .take(if sibling { 2 } else { 1 })
            .all(|(index, profile, tag)| {
                let Some((_, frame)) = fresh.iter().find(|(_, frame)| contains_tag(frame, tag))
                else {
                    return false;
                };
                assert_eq!(
                    frame.ssrc,
                    peers[0].session.sender_ssrc(senders[index]).unwrap()
                );
                assert_eq!(frame.data, unit(&world, profile, tag).data);
                true
            });
        if delivered {
            break;
        }
        world.advance(Duration::from_millis(1)).unwrap();
    }
    assert!(
        delivered,
        "cross-profile replacement {profiles:?} -> {replacement_profile:?} did not deliver; drops={}, rates={:?}, encoder_error={:?}",
        peers[0]
            .session
            .video_input_pressure(replacement)
            .unwrap()
            .1,
        peers[0].session.video_feedback(replacement).unwrap().1,
        peers[0]
            .session
            .take_video_encoder_error(replacement)
            .unwrap()
    );
    for source in [replacement, sources[0], sources[1]] {
        peers[0].session.close_source(source).unwrap();
    }
    observations.retired = true;
    for Endpoint { session, peer } in &mut peers {
        session.close_peer(*peer).unwrap();
    }
    for _ in 0..20 {
        observations.step(&world, &network, &mut peers, false);
        world.advance(Duration::from_millis(1)).unwrap();
    }
    observations.trace
}
#[test]
fn distinct_h264_profile_pairs_keep_source_identity_and_replay() {
    let _guard = CONTROLLED_TEST.lock().unwrap_or_else(|p| p.into_inner());
    use EncodedVideoProfile::*;
    let mut traces = Vec::new();
    for profiles in [
        [L1T1, L1T3],
        [L1T1, SimulcastL1T1],
        [L1T3, SimulcastL1T1],
        [L1T3, L1T3],
    ] {
        for impaired in [false, true] {
            let first = run_pair(profiles, impaired);
            assert_eq!(first, run_pair(profiles, impaired));
            traces.push((format!("{profiles:?}"), impaired, format!("{first:?}")));
        }
    }
    if let Some(path) = std::env::var_os("PULSEBEAM_H264_TRACE_PATH") {
        // Full meaningful Trace, including bytes and metadata, outside lifecycles.
        std::fs::write(path, serde_json::to_vec(&traces).unwrap()).unwrap();
    }
}
