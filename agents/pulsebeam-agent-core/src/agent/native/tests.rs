use super::*;
use state::{control_source_lookup_result::Outcome, datagram::Request};

use crate::tests::{
    RunReconciliation, assert_only_data_timers,
    control::{self, Control},
    native_media, next_without_data_timer,
};

#[test]
fn lookup_replacement_immediately_fences_exact_and_collection_playback() {
    let (mut agent, media, video, _, _) = crate::tests::exact_subscriptions();
    media.install(&mut agent);
    let control = &media.control;
    let owner = agent
        .open_media_collection(
            "room".into(),
            crate::SelectorTrackKind::Video,
            crate::TrackFilter {
                participant_id: None,
                track_id: None,
            },
        )
        .unwrap();
    let Request::Resource(request) = control.next(&mut agent) else {
        panic!("declaration")
    };
    control.observe(
        &mut agent,
        &request,
        1,
        state::control_result::Outcome::Selector(Default::default()),
    );
    let Request::Selector(page) = control.next(&mut agent) else {
        panic!("page")
    };
    let mut track = media.receiver("rv0").1.clone();
    let address = state::LogicalSourceAddress {
        room: track.room_id.clone(),
        participant_id: track.participant_id.clone(),
        kind: state::TrackKind::Video as i32,
        track_id: track.track_id.clone(),
    };
    control.selector_page(&mut agent, page, 1, vec![address.clone()]);
    assert_only_data_timers(&mut agent);
    let previous = agent
        .admitted_media_snapshot(owner)
        .unwrap()
        .tracks
        .pop()
        .unwrap();
    assert!(agent.admitted_media_current(&previous));
    assert!(agent.exact_subscription_receiver(video).is_some());
    let (timer, _) = agent.data_expiry.unwrap();
    agent
        .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
        .unwrap();
    loop {
        match control.next(&mut agent) {
            Request::SourceLookup(query) if query.source.as_ref() == Some(&address) => {
                track.publication_id = "replacement".into();
                control.lookup(&mut agent, query, Outcome::Track(track));
                break;
            }
            Request::SourceLookup(_) | Request::Selector(_) => continue,
            _ => panic!("expected discovery"),
        }
    }
    assert!(agent.exact_subscription_receiver(video).is_none());
    assert!(agent.snapshot().video_mapping.is_empty());
    assert!(!agent.admitted_media_current(&previous));
    assert!(
        agent
            .admitted_media_snapshot(owner)
            .unwrap()
            .tracks
            .is_empty()
    );
}

#[test]
fn media_allocation_fences_callbacks_and_retires_superseded_physical_facts() {
    use crate::client_sdp::{Allocation, ApplyOutcome, Bindings};
    for slot in [
        MediaSlot::LocalVideo("caller-coordinate".into()),
        MediaSlot::LocalAudio("caller-coordinate".into()),
        MediaSlot::RemoteVideo(256),
        MediaSlot::RemoteAudio(256),
    ] {
        let (mut agent, control) = control::connected();
        let generation = control.generation;
        assert_only_data_timers(&mut agent);
        let format = state::CodecFormat::from(match slot.kind() {
            crate::MediaKind::Video => state::codec_format::Codec::Vp8(Default::default()),
            crate::MediaKind::Audio => state::codec_format::Codec::Opus(Default::default()),
        });
        let receiving = slot.direction() == crate::MediaDirection::ReceiveOnly;
        let requested_format = receiving.then_some(format.clone());
        let want = |track_id: &str| MediaWant {
            resource: if receiving {
                Resource::Reception(slot.clone())
            } else {
                Resource::Publication {
                    kind: if slot.kind() == crate::MediaKind::Video {
                        state::TrackKind::Video
                    } else {
                        state::TrackKind::Audio
                    },
                    track_id: track_id.into(),
                }
            },
            source: receiving.then(|| track_id.into()),
            allocation: Allocation {
                video_codec: None,
                slot: slot.clone(),
                format: requested_format.clone(),
            },
        };
        let assigned = SlotBinding {
            slot: slot.clone(),
            mid: "actual".into(),
            media_index: 1,
            kind: slot.kind(),
            direction: slot.direction(),
        };
        let (mut binding, capabilities) = crate::rtc_preparation::binding_fixture(format);
        binding.key = crate::rtc_preparation::bootstrap_media_key(&slot);
        binding.mid = assigned.mid.clone();
        let bindings = if receiving {
            Bindings {
                publications: Vec::new(),
                receptions: vec![binding],
            }
        } else {
            Bindings {
                publications: vec![binding],
                receptions: Vec::new(),
            }
        };
        assert!(
            crate::rtc_preparation::prepare_bootstrap_bindings(
                bindings.clone(),
                core::slice::from_ref(&assigned),
                &capabilities
            )
            .unwrap()[&slot]
                .is_ok()
        );
        for preparation in [
            None,
            Some(Ok(BTreeMap::new())),
            Some(Ok(BTreeMap::from([(
                slot.clone(),
                Err(crate::client_sdp::Error::Observation),
            )]))),
        ] {
            let resource = want("camera").resource;
            let active = agent.active.webrtc_fixture_mut();
            active
                .coordinates
                .insert(slot.clone(), Some(assigned.clone()));
            active.media_preparation = preparation;
            assert!(rtp(active, &mut agent.logs, &resource, &slot, None, None).is_none());
            assert!(active.media_leases[&slot].retired);
            assert_eq!(active.media_leases[&slot].mid, assigned.mid);
            retire_media(active, &mut agent.ids, &mut agent.effects);
            let Some(Effect::Rtc(RtcEffect::RetireMedia {
                operation, mids, ..
            })) = agent.next_effect_after_turn()
            else {
                panic!("incomplete bootstrap retirement");
            };
            assert_eq!(mids.as_slice(), core::slice::from_ref(&assigned.mid));
            agent
                .handle(HostEvent::Rtc(RtcEvent::MediaPrepared {
                    generation,
                    operation,
                    slots: Vec::new(),
                    outcome: ApplyOutcome::Applied,
                    preparation: Ok(Bindings::default()),
                }))
                .unwrap();
            let active = agent.active.webrtc_fixture_mut();
            assert!(active.coordinates.contains_key(&slot));
            assert!(active.coordinates[&slot].is_none());
            assert!(!active.media_leases.contains_key(&slot));
            assert!(rtp(active, &mut agent.logs, &resource, &slot, None, None).is_none());
            assert!(!active.media_leases.contains_key(&slot));
            assert!(agent.next_effect_after_turn().is_none());
        }
        let active = agent.active.webrtc_fixture_mut();
        active.capabilities.rtp = capabilities;
        active.media_wanted.insert(slot.clone(), want("camera"));
        allocate_media(active, &mut agent.ids, &mut agent.effects);
        let Some(Effect::Rtc(RtcEffect::AllocateMedia {
            operation,
            allocations,
            ..
        })) = agent.next_effect_after_turn()
        else {
            panic!("allocation")
        };
        assert_eq!(
            agent.source_preparation(&slot).readiness,
            SourceReadiness::Preparing
        );
        assert_eq!(
            agent
                .source_preparation(&MediaSlot::LocalAudio("a0".into()))
                .readiness,
            SourceReadiness::Ready
        );
        assert_eq!(
            allocations,
            [Allocation {
                video_codec: None,
                slot: slot.clone(),
                format: requested_format.clone()
            }]
        );
        let stale_generation = agent.ids.generation();
        for (callback_generation, callback_operation) in [
            (stale_generation, operation),
            (generation, agent.ids.operation()),
        ] {
            agent
                .handle(HostEvent::Rtc(RtcEvent::MediaPrepared {
                    generation: callback_generation,
                    operation: callback_operation,
                    slots: vec![assigned.clone()],
                    outcome: ApplyOutcome::Applied,
                    preparation: Ok(bindings.clone()),
                }))
                .unwrap();
            assert!(agent.active.webrtc_fixture().media_allocation.is_some());
            assert_eq!(
                agent.source_preparation(&slot).readiness,
                SourceReadiness::Preparing
            );
            assert!(agent.next_effect_after_turn().is_none());
        }
        agent
            .active
            .webrtc_fixture_mut()
            .media_wanted
            .insert(slot.clone(), want("screen"));
        agent
            .handle(HostEvent::Rtc(RtcEvent::MediaPrepared {
                generation,
                operation,
                slots: vec![assigned],
                outcome: ApplyOutcome::Applied,
                preparation: Ok(bindings),
            }))
            .unwrap();
        let active = agent.active.webrtc_fixture();
        assert!(active.media_allocation.is_none());
        assert!(
            active
                .media_preparation
                .as_ref()
                .is_none_or(|cache| cache.as_ref().is_ok_and(|cache| !cache.contains_key(&slot)))
        );
        let lease = &active.media_leases[&slot];
        assert!(lease.retired);
        assert_eq!(lease.resource, want("camera").resource);
        let Some(Effect::Rtc(RtcEffect::RetireMedia {
            operation, mids, ..
        })) = agent.next_effect_after_turn()
        else {
            panic!("orphan retirement")
        };
        assert_eq!(mids, ["actual"]);
        assert!(agent.next_effect_after_turn().is_none());
        agent
            .handle(HostEvent::Rtc(RtcEvent::MediaPrepared {
                generation,
                operation,
                slots: Vec::new(),
                outcome: ApplyOutcome::Applied,
                preparation: Ok(Bindings::default()),
            }))
            .unwrap();
        assert!(
            !agent
                .active
                .webrtc_fixture()
                .media_leases
                .contains_key(&slot)
        );
        assert!(agent.next_effect_after_turn().is_none());
    }

    let (mut agent, control) = control::connected();
    let select = |id: &str| crate::TrackSelector {
        room: "room".into(),
        participant_id: "remote".into(),
        track_id: id.into(),
    };
    let resolve = |agent: &mut Agent, id: &str| {
        let Request::SourceLookup(query) = control.next(agent) else {
            panic!("audio lookup")
        };
        assert_eq!(
            query.source,
            Some(select(id).address(state::TrackKind::Audio))
        );
        control.lookup(
            agent,
            query,
            Outcome::Track(native_media::track(
                id,
                "remote",
                id,
                crate::MediaKind::Audio,
            )),
        );
    };
    let mut desired = DesiredState {
        revision: agent.declared.revision + 1,
        connected: true,
        audio: crate::AudioSubscription {
            selected: vec![select("z-source")],
            ..Default::default()
        },
        ..Default::default()
    };
    agent
        .command(AgentCommand::replace_desired(desired.clone()))
        .unwrap();
    resolve(&mut agent, "z-source");
    let Effect::Rtc(RtcEffect::AllocateMedia {
        operation,
        allocations,
        ..
    }) = next_without_data_timer(&mut agent)
    else {
        panic!("audio allocation")
    };
    assert_eq!(allocations[0].slot, MediaSlot::RemoteAudio(0));
    desired.revision += 1;
    desired.audio.selected.push(select("a-source"));
    agent
        .command(AgentCommand::replace_desired(desired))
        .unwrap();
    resolve(&mut agent, "a-source");
    assert_only_data_timers(&mut agent);
    let active = agent.active.webrtc_fixture();
    assert_eq!(
        active.media_allocation.as_ref().unwrap().operation,
        operation
    );
    assert_eq!(
        active.media_wanted[&MediaSlot::RemoteAudio(0)]
            .source
            .as_deref(),
        Some("z-source")
    );
    assert_eq!(
        active.media_wanted[&MediaSlot::RemoteAudio(1)]
            .source
            .as_deref(),
        Some("a-source")
    );
    assert!(agent.next_effect_after_turn().is_none());
}

#[test]
fn capacity_releases_retry_in_fifo_order_and_ignore_replaced_offers() {
    let mut capacity = MediaCapacity::default();
    let camera = |index| {
        let slot = MediaSlot::RemoteVideo(index);
        let want = MediaWant {
            resource: Resource::LogicalReception(slot.clone()),
            source: None,
            allocation: crate::client_sdp::Allocation {
                slot: slot.clone(),
                format: None,
                video_codec: None,
            },
        };
        (slot, want)
    };
    let first = camera(3);
    let second = camera(1);
    let withdrawn = camera(2);
    for (slot, want) in [first.clone(), withdrawn, second.clone()] {
        capacity.wait(slot, want);
    }
    let wanted = BTreeMap::from([first.clone(), second.clone()]);
    capacity.retain(&wanted);
    assert!(capacity.retry().is_none());
    capacity.release();
    assert_eq!(capacity.retry(), Some(first.clone()));
    capacity.wait(first.0.clone(), first.1.clone());
    assert!(capacity.retry().is_none());
    capacity.release();
    assert_eq!(capacity.retry(), Some(second));
    assert!(capacity.retry().is_none());
    capacity.release();
    assert_eq!(capacity.retry(), Some(first));
}

#[test]
fn allocation_claims_a_compatible_bootstrap_mid_without_an_offer() {
    let (mut agent, control) = control::connected();
    let generation = control.generation;
    assert_only_data_timers(&mut agent);
    let format = state::CodecFormat::from(state::codec_format::Codec::H264(Default::default()));
    let active = agent.active.webrtc_fixture_mut();
    let kind = crate::MediaKind::Video;
    let direction = crate::MediaDirection::SendOnly;
    let reserved = SlotBinding {
        slot: MediaSlot::LocalVideo("reserved".into()),
        mid: "fixed".into(),
        media_index: 3,
        kind,
        direction,
    };
    let (mut binding, capabilities) = crate::rtc_preparation::binding_fixture(format);
    binding.key = crate::rtc_preparation::bootstrap_media_key(&reserved.slot);
    binding.mid = reserved.mid.clone();
    active.capabilities.rtp = capabilities;
    active.media_preparation = Some(crate::rtc_preparation::prepare_bootstrap_bindings(
        crate::client_sdp::Bindings {
            publications: vec![binding],
            receptions: Vec::new(),
        },
        core::slice::from_ref(&reserved),
        &active.capabilities.rtp,
    ));
    active
        .bootstrap_slots
        .insert(reserved.slot.clone(), reserved.clone());
    let slot = MediaSlot::LocalVideo("camera".into());
    let resource = Resource::Publication {
        kind: state::TrackKind::Video,
        track_id: "camera".into(),
    };
    let mut want = media_want(active, resource, &slot, None).unwrap();
    want.allocation.video_codec = Some(crate::VideoCodecRequirement::H264);
    active.media_wanted.insert(slot.clone(), want.clone());
    allocate_media(active, &mut agent.ids, &mut agent.effects);
    let Some(Effect::Rtc(RtcEffect::ClaimBootstrapMedia {
        generation: actual,
        operation,
        reserved: claimed,
        allocation,
    })) = agent.next_effect()
    else {
        panic!("claim already-applied media");
    };
    assert_eq!(
        (actual, claimed, allocation),
        (generation, reserved, want.allocation)
    );
    let stale = agent.ids.generation();
    assert!(!agent.media_allocated(
        stale,
        operation,
        Vec::new(),
        crate::client_sdp::ApplyOutcome::NotApplied,
        Err(crate::client_sdp::Error::Observation)
    ));
    let wrong = SlotBinding {
        slot: slot.clone(),
        mid: "unrelated".into(),
        media_index: 3,
        kind,
        direction,
    };
    assert!(agent.media_allocated(
        generation,
        operation,
        vec![wrong],
        crate::client_sdp::ApplyOutcome::Applied,
        Ok(Default::default())
    ));
    let active = agent.active.webrtc_fixture();
    assert!(active.bootstrap_slots.is_empty());
    assert!(!active.coordinates.contains_key(&slot));
    assert!(!active.media_leases.contains_key(&slot));
}

#[test]
fn bootstrap_receiver_checks_the_effective_source_format_before_claiming() {
    let (mut agent, control) = control::connected();
    let h264 = state::CodecFormat::from(state::codec_format::Codec::H264(Default::default()));
    let av1 = state::CodecFormat {
        mime_type: "video/av1".into(),
        clock_rate: 90_000,
        channels: None,
        parameters: Vec::new(),
    };
    let mut desired = native_media::scoped_desired(2);
    desired.publications.clear();
    desired.audio = Default::default();
    let mut screen = desired.video[0].clone();
    screen.slot = 1;
    screen.selector.as_mut().unwrap().track_id = "screen".into();
    desired.video.push(screen);
    agent
        .command(AgentCommand::replace_desired(desired))
        .unwrap();
    let queries = [control.next(&mut agent), control.next(&mut agent)];
    for query in queries {
        let Request::SourceLookup(query) = query else {
            panic!("video lookup")
        };
        let id = &query.source.as_ref().unwrap().track_id;
        let format = match id.as_str() {
            "camera" => h264.clone(),
            "screen" => av1.clone(),
            _ => panic!("unexpected source"),
        };
        let track = state::Track {
            kind: Some(state::track::Kind::Video(state::VideoTrack {
                format: Some(format),
                ..Default::default()
            })),
            ..native_media::track(id, "publisher", id, crate::MediaKind::Video)
        };
        control.lookup(&mut agent, query, Outcome::Track(track));
    }
    let active = agent.active.webrtc_fixture_mut();
    for (index, source, compatible) in [(0, "camera", true), (1, "screen", false)] {
        let slot = MediaSlot::RemoteVideo(index);
        let mid = format!("v{index}");
        let resource = Resource::Reception(slot.clone());
        active.coordinates.insert(
            slot.clone(),
            Some(SlotBinding {
                mid: mid.clone(),
                slot: slot.clone(),
                media_index: index,
                kind: crate::MediaKind::Video,
                direction: crate::MediaDirection::ReceiveOnly,
            }),
        );
        let prepared = crate::rtc_preparation::PreparedRtp {
            encodings: Vec::new(),
            binding: state::TrackBinding {
                transport: Some(state::track_binding::Transport::Rtp(state::RtpParameters {
                    mid,
                    codec: Some(state::RtpCodecParameters {
                        format: Some(h264.clone().into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })),
            },
        };
        active.media_preparation = Some(Ok([(slot.clone(), Ok(prepared))].into()));
        assert_eq!(
            receive_rtp(active, &mut agent.logs, &resource, &slot, source).is_some(),
            compatible
        );
        assert_eq!(active.media_leases[&slot].retired, !compatible);
    }
}

#[test]
fn media_retirement_is_correlated_and_cannot_clear_replacement_facts() {
    use crate::client_sdp::{ApplyOutcome, Bindings, Error};
    let (mut agent, control) = control::connected();
    let generation = control.generation;
    assert_only_data_timers(&mut agent);
    let slot = MediaSlot::LocalVideo("v0".into());
    let resource = Resource::Publication {
        kind: state::TrackKind::Video,
        track_id: "camera".into(),
    };
    let cached = |mid: &str| crate::rtc_preparation::PreparedRtp {
        binding: state::TrackBinding {
            transport: Some(state::track_binding::Transport::Rtp(state::RtpParameters {
                extmap_allow_mixed: None,
                mid: mid.into(),
                ..Default::default()
            })),
        },
        encodings: Vec::new(),
    };
    let seed = |agent: &mut Agent, mid: &str, retired| {
        let active = agent.active.webrtc_fixture_mut();
        active.media_preparation = Some(Ok([(slot.clone(), Ok(cached(mid)))].into()));
        active.coordinates.insert(
            slot.clone(),
            Some(SlotBinding {
                slot: slot.clone(),
                mid: mid.into(),
                media_index: 1,
                kind: crate::MediaKind::Video,
                direction: crate::MediaDirection::SendOnly,
            }),
        );
        active.media_leases.insert(
            slot.clone(),
            MediaLease {
                resource: resource.clone(),
                mid: mid.into(),
                identity_pending: false,
                retired,
                retirement_failed: false,
                wire_retired: false,
                source: None,
            },
        );
    };
    let start = |agent: &mut Agent, mid: &str| {
        let active = agent.active.webrtc_fixture_mut();
        retire_media(active, &mut agent.ids, &mut agent.effects);
        let Some(Effect::Rtc(RtcEffect::RetireMedia {
            generation: actual,
            operation,
            mids,
        })) = agent.next_effect_after_turn()
        else {
            panic!("retirement")
        };
        assert_eq!(actual, generation);
        assert_eq!(mids, [mid]);
        assert!(agent.next_effect_after_turn().is_none());
        operation
    };
    seed(&mut agent, "old", false);
    assert_eq!(
        agent.source_preparation(&slot).readiness,
        SourceReadiness::Ready
    );
    agent
        .active
        .webrtc_fixture_mut()
        .media_leases
        .get_mut(&slot)
        .unwrap()
        .identity_pending = true;
    assert_eq!(
        agent.source_preparation(&slot).readiness,
        SourceReadiness::Ready,
        "input may establish pending sender identity"
    );
    retire_media(
        agent.active.webrtc_fixture_mut(),
        &mut agent.ids,
        &mut agent.effects,
    );
    assert!(
        agent.next_effect_after_turn().is_none(),
        "live leases cannot retire"
    );
    agent
        .active
        .webrtc_fixture_mut()
        .media_leases
        .get_mut(&slot)
        .unwrap()
        .retired = true;
    let operation = start(&mut agent, "old");
    assert_eq!(
        agent.source_preparation(&slot).readiness,
        SourceReadiness::Preparing
    );
    assert_eq!(
        agent
            .source_preparation(&MediaSlot::LocalAudio("a0".into()))
            .readiness,
        SourceReadiness::Ready
    );
    let wrong_operation = agent.ids.operation();
    let wrong_generation = agent.ids.generation();
    for (generation, operation) in [(generation, wrong_operation), (wrong_generation, operation)] {
        agent
            .handle(HostEvent::Rtc(RtcEvent::MediaPrepared {
                generation,
                operation,
                slots: Vec::new(),
                outcome: ApplyOutcome::Applied,
                preparation: Ok(Bindings::default()),
            }))
            .unwrap();
        assert!(agent.active.webrtc_fixture().media_retirement.is_some());
        assert_eq!(
            agent.source_preparation(&slot).readiness,
            SourceReadiness::Preparing
        );
        assert_eq!(agent.active.webrtc_fixture().media_leases[&slot].mid, "old");
        assert!(agent.next_effect_after_turn().is_none());
    }
    agent
        .handle(HostEvent::Rtc(RtcEvent::MediaPrepared {
            generation,
            operation,
            slots: Vec::new(),
            outcome: ApplyOutcome::Applied,
            preparation: Ok(Bindings::default()),
        }))
        .unwrap();
    let active = agent.active.webrtc_fixture();
    assert!(!active.media_leases.contains_key(&slot));
    assert!(active.coordinates[&slot].is_none());
    assert!(
        !active
            .media_preparation
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .contains_key(&slot)
    );
    seed(&mut agent, "another-old", true);
    let operation = start(&mut agent, "another-old");
    seed(&mut agent, "replacement", false);
    agent
        .handle(HostEvent::Rtc(RtcEvent::MediaPrepared {
            generation,
            operation,
            slots: Vec::new(),
            outcome: ApplyOutcome::Applied,
            preparation: Ok(Bindings::default()),
        }))
        .unwrap();
    assert_eq!(
        agent.source_preparation(&slot).readiness,
        SourceReadiness::Ready
    );
    let active = agent.active.webrtc_fixture();
    assert_eq!(active.media_leases[&slot].mid, "replacement");
    assert_eq!(
        active.coordinates[&slot].as_ref().unwrap().mid,
        "replacement"
    );
    assert_eq!(
        active.media_preparation.as_ref().unwrap().as_ref().unwrap()[&slot]
            .as_ref()
            .unwrap(),
        &cached("replacement")
    );
    assert!(agent.next_effect_after_turn().is_none());
    agent
        .active
        .webrtc_fixture_mut()
        .media_leases
        .get_mut(&slot)
        .unwrap()
        .retired = true;
    let operation = start(&mut agent, "replacement");
    agent
        .handle(HostEvent::Rtc(RtcEvent::MediaPrepared {
            generation,
            operation,
            slots: Vec::new(),
            outcome: ApplyOutcome::NotApplied,
            preparation: Err(Error::Observation),
        }))
        .unwrap();
    assert!(agent.active.webrtc_fixture().media_leases[&slot].retirement_failed);
    assert_eq!(
        agent.source_preparation(&slot).readiness,
        SourceReadiness::Failed
    );
    assert!(
        agent.next_effect_after_turn().is_none(),
        "failed retirement cannot spin or reuse old facts"
    );
    seed(&mut agent, "fenced", true);
    let operation = start(&mut agent, "fenced");
    agent.fence_signaling(generation);
    assert_eq!(
        agent.next_effect_after_turn(),
        Some(Effect::Rtc(RtcEffect::CancelMediaPreparation {
            generation,
            operation
        }))
    );
    agent
        .handle(HostEvent::Rtc(RtcEvent::MediaPrepared {
            generation,
            operation,
            slots: Vec::new(),
            outcome: ApplyOutcome::Applied,
            preparation: Ok(Bindings::default()),
        }))
        .unwrap();
    assert_eq!(
        agent.active.webrtc_fixture().media_leases[&slot].mid,
        "fenced"
    );
    assert_only_data_timers(&mut agent);
}

#[test]
fn opaque_installations_need_no_topic_hint_or_message_receiver() {
    use pulsebeam_proto::native_lite::OpaqueClock;
    use state::control_intent::Action;
    let (mut agent, control) = control::connected();
    use crate::{
        PacketEvent, PacketIntent, PacketPayload, ResourceCommand as Command,
        ResourceResult as Result,
    };
    let open = |agent: &mut Agent, intent| {
        let Result::Owned { owner } = agent.resource(Command::OpenPackets { intent }).unwrap()
        else {
            panic!("packet handle")
        };
        owner
    };
    let read = |agent: &mut Agent, owner| {
        let Result::Packet(event) = agent.resource(Command::ReadPacket { owner }).unwrap() else {
            panic!("packet event")
        };
        event
    };
    let tx = open(
        &mut agent,
        PacketIntent::Publish(crate::OpaquePublication {
            label: "Radar".into(),
            clock: OpaqueClock::Khz48,
            requirements: pulsebeam_proto::native_lite::OpaqueRequirements {
                refreshable: true,
                capture_time: true,
                ..Default::default()
            },
        }),
    );
    let request = control.prepare_data(&mut agent);
    let Some(Action::Publication(spec)) = &request.intent.as_ref().unwrap().action else {
        panic!("publication")
    };
    assert_eq!(spec.name, "Radar");
    assert_eq!(spec.profile_id, 3);
    let options = spec.opaque.unwrap();
    assert!(
        options.refreshable && options.require_capture_time && options.topic_delivery.is_none()
    );
    let mut track = state::Track {
        room_id: "room".into(),
        participant_id: "p1".into(),
        track_id: spec.name.clone(),
        publication_id: "local".into(),
        kind: Some(state::track::Kind::Data(state::DataTrack {
            clock_rate: 48_000,
            portable_bytes: Some(1058),
            capture_time: true,
            require_capture_time: true,
            refreshable: true,
            dependency_descriptor: true,
            ..Default::default()
        })),
    };
    control.install(&mut agent, &request, 1, track.clone());
    assert_only_data_timers(&mut agent);
    let source = crate::TrackSelector {
        room: "room".into(),
        participant_id: "other".into(),
        track_id: "radar".into(),
    };
    assert!(matches!(
        read(&mut agent, tx),
        Some(PacketEvent::Ready {
            clock_rate: 48_000,
            ..
        })
    ));
    let (mut other, remote) = control::connected();
    let rx = open(
        &mut other,
        PacketIntent::Subscribe(crate::OpaqueSubscription {
            source: source.clone(),
            decode_target: None,
        }),
    );
    let Request::SourceLookup(query) = remote.next(&mut other) else {
        panic!("lookup")
    };
    assert_eq!(query.source.as_ref().unwrap().track_id, "radar");
    track.track_id = source.track_id.clone();
    track.participant_id = source.participant_id.clone();
    track.publication_id = "remote".into();
    remote.lookup(&mut other, query, Outcome::Track(track.clone()));
    let request = remote.prepare_data(&mut other);
    let Some(Action::Subscription(spec)) = &request.intent.as_ref().unwrap().action else {
        panic!("subscription")
    };
    assert_eq!(spec.profile_id, 4);
    remote.install(&mut other, &request, 1, track);
    assert_only_data_timers(&mut other);
    let active = other.active.webrtc_fixture_mut();
    let channel = logical_payload(active, &Resource::LogicalData(source)).unwrap();
    assert!(installed_data_source(&active.state, channel).is_some());
    assert!(channel.rtp_receiver.is_some());
    assert!(channel.rtp_receiver.as_ref().unwrap().messages.is_none());
    assert_eq!(active.payloads.len(), 1);
    let packet = PacketPayload {
        timestamp: 1234,
        marker: true,
        descriptor: None,
        capture_time: Some(vec![3; 8]),
        payload: vec![0xa5; 1030],
    };
    let send = |agent: &mut Agent, packet| {
        agent
            .resource(Command::SubmitPacket { owner: tx, packet })
            .unwrap()
    };
    let mut over = packet.clone();
    over.payload.push(42);
    assert_eq!(
        send(&mut agent, over.clone()),
        Result::PacketRejected {
            packet: over,
            reason: crate::ffi::ErrorCode::InvalidArgument
        }
    );
    assert_eq!(send(&mut agent, packet.clone()), Result::Updated);
    assert_eq!(
        send(&mut agent, packet.clone()),
        Result::PacketRejected {
            packet: packet.clone(),
            reason: crate::ffi::ErrorCode::CapacityExceeded
        }
    );
    use pulsebeam_core::rtp_wire::channel::{ChannelMessage, RtpDirection};
    let transfer = |from: &mut Agent, to: &mut Agent, direction: RtpDirection| {
        let Effect::DataChannel(DataChannelEffect::Send {
            operation,
            generation,
            channel,
            binary,
            payload,
        }) = next_without_data_timer(from)
        else {
            panic!("packet write")
        };
        assert!(binary);
        from.handle(HostEvent::DataChannel(DataChannelEvent::Sent {
            generation,
            channel,
            operation,
        }))
        .unwrap();
        let installed = |agent: &Agent| {
            let active = agent.active.webrtc_fixture();
            let (&id, physical) = active.payloads.first_key_value().unwrap();
            let scope = rtp::Channel::prepare(
                id,
                active.generation,
                physical.parameters,
                active.data_preparations[&id].as_ref().unwrap(),
            )
            .unwrap();
            (active.generation, id, scope.wire)
        };
        let (from_generation, from_channel, wire) = installed(from);
        assert_eq!((from_generation, from_channel), (generation, channel));
        let (generation, channel, target) = installed(to);
        let payload = match wire.parse(direction, &payload).unwrap() {
            ChannelMessage::Primary(packet) => {
                let mut output = Vec::with_capacity(1058);
                assert!(target.primary().write(packet, &mut output));
                output
            }
            ChannelMessage::Control(report) => {
                assert!(report.refresh);
                target.receiver_report("edge", None, true).unwrap()
            }
        };
        to.handle(HostEvent::DataChannel(DataChannelEvent::Message {
            generation,
            channel,
            binary,
            payload,
        }))
        .unwrap();
    };
    transfer(&mut agent, &mut other, RtpDirection::Send);
    for _ in 1..crate::track::DATA_RECEIVE_CAPACITY {
        assert_eq!(send(&mut agent, packet.clone()), Result::Updated);
        transfer(&mut agent, &mut other, RtpDirection::Send);
    }
    assert!(matches!(
        read(&mut other, rx),
        Some(PacketEvent::Ready {
            refreshable: true,
            ..
        })
    ));

    assert!(matches!(
        send(&mut agent, packet.clone()),
        Result::PacketRejected {
            reason: crate::ffi::ErrorCode::CapacityExceeded,
            ..
        }
    ));
    assert!(
        matches!(read(&mut other,rx),Some(PacketEvent::Primary{position:0,packet:received,..}) if received==packet)
    );
    for _ in 0..crate::track::DATA_RECEIVE_CAPACITY {
        assert_eq!(
            read(&mut agent, tx),
            Some(PacketEvent::Write { accepted: true })
        );
    }
    other
        .resource(Command::RequestRefresh { owner: rx })
        .unwrap();
    transfer(&mut other, &mut agent, RtpDirection::Receive);
    assert_eq!(read(&mut agent, tx), Some(PacketEvent::Refresh));
    assert_eq!(send(&mut agent, packet), Result::Updated);
    agent.resource(Command::Release { owner: tx }).unwrap();
    assert!(agent.next_packet_effect().is_none());
}

#[test]
fn payload_reservation_skips_the_bootstrap_control_identity() {
    let (mut agent, control) = control::connected();
    let session = agent.active.webrtc_fixture_mut();
    let mut ids = IdGenerator::new();
    for _ in 1..control.channel.get() {
        ids.channel();
    }
    session.data_preparations.insert(
        control.channel,
        Ok(crate::PreparedDataChannel {
            stream_id: SCTP_RESOURCE_CHANNEL,
            negotiated: true,
            ordered: false,
            reliability: DataChannelReliability::MaxRetransmits(0),
            association_max_channels: Some(3),
        }),
    );
    let mut effects = VecDeque::new();
    let resource = Resource::Publication {
        kind: state::TrackKind::Data,
        track_id: "events".into(),
    };
    let mut reserve = |session: &mut WebRtcSession| {
        payload(
            session,
            &resource,
            PayloadPlan::Publish {
                clock: 90_000,
                options: state::OpaqueOptions::topic(state::DataDelivery::Lossy),
            },
            None,
            &mut ids,
            &mut effects,
        )
    };
    session.capabilities.data_delivery = vec![state::DataDelivery::Latest];
    assert!(reserve(session).is_none());
    assert!(!session.payload_resources.contains_key(&resource));
    session
        .capabilities
        .data_delivery
        .push(state::DataDelivery::Lossy);
    assert!(reserve(session).is_none());
    let Some(Effect::Rtc(RtcEffect::CreateDataChannel {
        channel,
        specification,
        ..
    })) = effects.pop_front()
    else {
        panic!("payload reservation must request a carrier instance");
    };
    assert_eq!(channel.get(), control.channel.get() + 1);
    assert_eq!(specification.negotiated_id, Some(2));
    assert_eq!(session.payload_resources[&resource], channel);
}

fn begin_renewal(token: &str) -> (Agent, Control, OperationId, HttpRequest) {
    let (mut agent, control) = control::connected();
    let (timer, _) = crate::tests::next_data_wake(&mut agent);
    agent
        .command(AgentCommand::RenewAuthorization(token.into()))
        .unwrap();
    let (operation, request) = patch(&mut agent);
    assert_eq!(
        agent.next_effect_after_turn(),
        Some(Effect::Timer(TimerEffect::Cancel { timer }))
    );
    (agent, control, operation, request)
}

fn patch(agent: &mut Agent) -> (OperationId, HttpRequest) {
    let Effect::Http(HttpEffect::Request {
        operation, request, ..
    }) = crate::tests::next_without_data_timer(agent)
    else {
        panic!("conditional PATCH")
    };
    assert_eq!(request.method, HttpMethod::Patch);
    (operation, request)
}

fn retry_patch(agent: &mut Agent) -> (OperationId, HttpRequest) {
    let Some(Effect::Timer(TimerEffect::Schedule { timer, after })) =
        agent.next_effect_after_turn()
    else {
        panic!("bounded authorization retry")
    };
    assert!(!after.is_zero());
    agent
        .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
        .unwrap();
    patch(agent)
}

fn patch_response(
    agent: &mut Agent,
    operation: OperationId,
    status: u16,
    etags: &[&str],
    body: Vec<u8>,
) {
    agent
        .handle(HostEvent::Http(HttpEvent::Response {
            operation,
            response: HttpResponse {
                effective_uri: None,
                status,
                headers: etags
                    .iter()
                    .map(|value| HttpHeader {
                        name: "ETag".into(),
                        value: (*value).into(),
                    })
                    .collect(),
                body,
            },
        }))
        .unwrap();
}

#[test]
fn renewal_retries_original_precondition_and_commits_only_after_correlated_ownership() {
    use crate::CredentialStatus;
    let (mut agent, control, operation, original) = begin_renewal("replacement");
    let generation = control.generation;
    assert!(
        original
            .headers
            .iter()
            .any(|header| header.name == "If-Match" && header.value == "\"auth-1\"")
    );
    for token in ["superseded", "newest"] {
        agent
            .command(AgentCommand::RenewAuthorization(token.into()))
            .unwrap();
    }
    assert_eq!(agent.snapshot().credential_revision, 3);
    assert!(
        agent.next_effect_after_turn().is_none(),
        "new desire cannot overlap the issued PATCH"
    );
    agent
        .handle(HostEvent::Http(HttpEvent::Failed {
            operation,
            message: "private failure must not enter state".into(),
        }))
        .unwrap();
    control.ownership(&mut agent, 1, 2, None);
    assert_eq!(agent.snapshot().authorization_expires_at, Some(10001));
    assert_eq!(agent.config.token, "newest");
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(0));
    assert_eq!(
        agent
            .snapshot()
            .credential_outcome
            .as_ref()
            .unwrap()
            .revision,
        1
    );
    assert_eq!(
        agent.snapshot().credential_outcome.as_ref().unwrap().status,
        CredentialStatus::Uncertain
    );
    assert!(!format!("{:?}", agent.snapshot()).contains("private failure"));
    let (retry_operation, retried) = retry_patch(&mut agent);
    assert_eq!(
        retried, original,
        "transport ambiguity retains the original credential and precondition"
    );
    patch_response(&mut agent, retry_operation, 412, &["\"auth-4\""], vec![]);
    assert_eq!(
        agent
            .snapshot()
            .credential_outcome
            .as_ref()
            .unwrap()
            .revision,
        1,
        "old uncertainty is not attributed to unissued newest desire"
    );
    let before = agent.snapshot().clone();
    patch_response(&mut agent, operation, 204, &["\"auth-2\""], vec![]);
    assert_eq!(
        agent.snapshot(),
        &before,
        "a superseded HTTP completion is fenced"
    );
    let (fresh_operation, fresh) = retry_patch(&mut agent);
    assert!(
        fresh
            .headers
            .iter()
            .any(|header| header.name == "If-Match" && header.value == "\"auth-4\"")
    );
    assert!(
        fresh
            .headers
            .iter()
            .any(|header| header.name == "Authorization" && header.value == "Bearer newest")
    );
    patch_response(&mut agent, fresh_operation, 204, &["\"auth-5\""], vec![]);
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(0));
    agent
        .command(AgentCommand::RenewAuthorization("newer".into()))
        .unwrap();
    let state::datagram::Request::Ownership(query) = control.next(&mut agent) else {
        panic!("HTTP acceptance must wait for its ownership grant")
    };
    assert_ne!(query.request, 1);
    control.ownership(&mut agent, 1, 5, None);
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(0));
    control.ownership(&mut agent, query.request, 5, None);
    assert_eq!(agent.config.token, "newer");
    assert_eq!(agent.snapshot().credential_revision, 4);
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(3));
    assert_eq!(
        agent
            .snapshot()
            .credential_outcome
            .as_ref()
            .unwrap()
            .revision,
        3
    );
    assert_eq!(
        agent.snapshot().credential_outcome.as_ref().unwrap().status,
        CredentialStatus::Accepted
    );
    let (denied, newer) = patch(&mut agent);
    assert!(
        newer
            .headers
            .iter()
            .any(|header| header.name == "If-Match" && header.value == "\"auth-5\"")
    );
    patch_response(&mut agent, denied, 403, &[], vec![]);
    assert_eq!(
        agent
            .snapshot()
            .credential_outcome
            .as_ref()
            .unwrap()
            .revision,
        4
    );
    assert_eq!(
        agent.snapshot().credential_outcome.as_ref().unwrap().status,
        CredentialStatus::Rejected
    );
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(3));
    control.authorize(&mut agent, 5);
    crate::tests::assert_only_data_timers(&mut agent);

    agent.config.retry.maximum_attempts = 2;
    agent
        .command(AgentCommand::RenewAuthorization("newer".into()))
        .unwrap();
    assert_eq!(
        agent.snapshot().credential_revision,
        5,
        "explicit settled retry has a fresh revision"
    );
    let (uncertain, _) = patch(&mut agent);
    crate::tests::assert_only_data_timers(&mut agent);
    patch_response(&mut agent, uncertain, 204, &[], vec![]);
    let (uncertain_retry, _) = retry_patch(&mut agent);
    agent
        .handle(HostEvent::Http(HttpEvent::Failed {
            operation: uncertain_retry,
            message: "lost".into(),
        }))
        .unwrap();
    let outcome = agent.snapshot().credential_outcome.as_ref().unwrap();
    assert_eq!(outcome.revision, 5);
    assert_eq!(outcome.status, CredentialStatus::Uncertain);
    assert_eq!(
        outcome.error.as_ref().unwrap().class,
        FailureClass::RetryExhausted
    );
    assert!(agent.next_effect_after_turn().is_none());
    agent
        .command(AgentCommand::RenewAuthorization("recover".into()))
        .unwrap();
    let (recovery, recovery_request) = patch(&mut agent);
    assert!(
        recovery_request
            .headers
            .iter()
            .any(|header| header.name == "Authorization" && header.value == "Bearer newer")
    );
    assert!(
        recovery_request
            .headers
            .iter()
            .any(|header| header.name == "If-Match" && header.value == "\"auth-5\"")
    );
    agent
        .handle(HostEvent::Http(HttpEvent::Failed {
            operation: recovery,
            message: "lost".into(),
        }))
        .unwrap();
    let Some(Effect::Timer(TimerEffect::Schedule { timer, after })) =
        agent.next_effect_after_turn()
    else {
        panic!("retry timer");
    };
    assert!(!after.is_zero());

    let mut disconnected = Agent::new(agent.config.clone()).unwrap();
    for agent in [&mut agent, &mut disconnected] {
        agent.snapshot.credential_revision = u64::MAX;
        let before = agent.snapshot().clone();
        let effects = agent.effects.clone();
        assert_eq!(
            agent.command(AgentCommand::RenewAuthorization("exhausted".into())),
            Err(AgentError::CredentialRevisionExhausted)
        );
        assert_eq!(agent.snapshot(), &before);
        assert_eq!(agent.effects, effects);
    }
    agent.command(AgentCommand::Disconnect).unwrap();
    let mut cancelled = false;
    let mut deleted = false;
    while let Some(effect) = agent.next_effect_after_turn() {
        match effect {
            Effect::Timer(TimerEffect::Cancel {
                timer: cancelled_timer,
            }) => {
                assert_eq!(cancelled_timer, timer);
                cancelled = true;
            }
            Effect::Rtc(RtcEffect::Close { generation: closed }) => assert_eq!(closed, generation),
            Effect::Http(HttpEffect::Request { request, .. }) => {
                assert_eq!(request.method, HttpMethod::Delete);
                assert!(request.headers.iter().any(
                    |header| header.name == "Authorization" && header.value == "Bearer newest"
                ));
                deleted = true;
            }
            effect => panic!("unexpected closing effect: {effect:?}"),
        }
    }
    assert!(cancelled && deleted);
    let before = agent.snapshot().clone();
    agent
        .handle(HostEvent::Timer(TimerEvent::Fired { timer }))
        .unwrap();
    patch_response(&mut agent, recovery, 204, &["\"auth-6\""], vec![]);
    control.ownership(&mut agent, query.request, 6, None);
    assert_eq!(agent.snapshot(), &before);
    assert!(agent.next_effect_after_turn().is_none());
}

#[test]
fn renewal_response_fences_preserve_issued_and_coalesce_unsent_credentials() {
    use crate::CredentialStatus;

    for (status, etags, body) in [
        (204, vec![], vec![]),
        (204, vec!["\"auth-2\""], vec![1]),
        (204, vec!["\"auth-2\"", "\"auth-3\""], vec![]),
        (204, vec!["\"auth-3\""], vec![]),
        (412, vec![], vec![]),
        (412, vec!["\"auth-+2\""], vec![]),
        (412, vec!["\"auth-1\""], vec![]),
        (412, vec!["\"auth-2\"", "\"auth-3\""], vec![]),
        (408, vec![], vec![]),
        (429, vec![], vec![]),
        (500, vec![], vec![]),
    ] {
        let (mut agent, control, operation, original) = begin_renewal("credential-not-in-state");
        agent
            .command(AgentCommand::RenewAuthorization(
                "latest-not-in-state".into(),
            ))
            .unwrap();
        patch_response(&mut agent, operation, status, &etags, body);
        control.ownership(&mut agent, 1, 2, None);
        assert_eq!(agent.snapshot().accepted_credential_revision, Some(0));
        let outcome = agent.snapshot().credential_outcome.as_ref().unwrap();
        assert_eq!(outcome.revision, 1);
        assert_eq!(outcome.status, CredentialStatus::Uncertain);
        assert!(!format!("{:?}", agent.snapshot()).contains("not-in-state"));
        let (_, request) = retry_patch(&mut agent);
        assert_eq!(
            request, original,
            "status {status} cannot resolve the original request's uncertainty"
        );
    }

    let (mut agent, control, operation, _) = begin_renewal("first");
    agent
        .command(AgentCommand::RenewAuthorization("second".into()))
        .unwrap();
    control.ownership(&mut agent, 1, 5, None);
    patch_response(&mut agent, operation, 412, &["\"auth-4\""], vec![]);
    agent
        .command(AgentCommand::RenewAuthorization("third".into()))
        .unwrap();
    let before = agent.snapshot().clone();
    agent
        .command(AgentCommand::RenewAuthorization("third".into()))
        .unwrap();
    assert_eq!(agent.snapshot(), &before);
    let (_, request) = retry_patch(&mut agent);
    assert!(
        request
            .headers
            .iter()
            .any(|header| header.name == "Authorization" && header.value == "Bearer third")
    );
    assert!(
        request
            .headers
            .iter()
            .any(|header| header.name == "If-Match" && header.value == "\"auth-4\""),
        "unmatched ownership does not change the server precondition"
    );
    assert_eq!(agent.snapshot().credential_revision, 3);
    assert_eq!(agent.snapshot().accepted_credential_revision, Some(0));
    assert_eq!(
        agent
            .snapshot()
            .credential_outcome
            .as_ref()
            .unwrap()
            .revision,
        1
    );
}

#[test]
fn received_resource_state_projects_prejoin_and_owner_local_intent() {
    let mut agent = Agent::new(crate::AgentConfig {
        endpoint: "https://sfu.test/".into(),
        token: "token".into(),
        retry: Default::default(),
        log_level: Default::default(),
    })
    .unwrap();
    let selector = crate::TrackSelector {
        room: "main".into(),
        participant_id: "alice-device".into(),
        track_id: "camera".into(),
    };
    let mut claim_video = || {
        let crate::ResourceResult::Owned { owner } = agent
            .resource(crate::ResourceCommand::ClaimVideo {
                selector: selector.clone(),
            })
            .unwrap()
        else {
            panic!("expected video subscription owner")
        };
        owner
    };
    let first = claim_video();
    let second = claim_video();
    let first_initial = agent.video_subscription_state(first).unwrap();
    let second_initial = agent.video_subscription_state(second).unwrap();
    assert_eq!(first_initial.selector.participant_id, "alice-device");
    assert_eq!(first_initial.intent_revision, 1);
    assert!(!first_initial.local_enabled);
    assert_eq!(
        first_initial.source_status,
        crate::ffi::SubscriptionSourceStatus::Pending
    );
    assert_eq!(
        first_initial.admission,
        crate::ffi::PublicationAdmissionStatus::Pending
    );
    assert!(first_initial.admission_pending);
    assert!(!second_initial.local_enabled);

    agent
        .resource(crate::ResourceCommand::ObserveVideo {
            owner: first,
            observation: crate::VideoObservation {
                visible: true,
                ..Default::default()
            },
        })
        .unwrap();
    let first_changed = agent.video_subscription_state(first).unwrap();
    let second_unchanged = agent.video_subscription_state(second).unwrap();
    assert_eq!(first_changed.intent_revision, 2);
    assert!(first_changed.local_enabled);
    assert_eq!(second_unchanged.intent_revision, 1);
    assert!(!second_unchanged.local_enabled);

    let crate::ResourceResult::Owned { owner: publication } = agent
        .resource(crate::ResourceCommand::DeclareDataPublication {
            spec: crate::TrackSpec::Data {
                track_id: "events".into(),
                delivery: crate::DataDelivery::Reliable,
            },
        })
        .unwrap()
    else {
        panic!("expected data publication owner")
    };
    let publication = agent.data_publication_state(publication).unwrap();
    assert_eq!(publication.intent_revision, 1);
    assert_eq!(
        publication.admission,
        crate::ffi::PublicationAdmissionStatus::Pending
    );
    assert!(publication.admission_pending);
    assert_eq!(
        publication.execution,
        crate::ffi::PublicationExecution::Unavailable
    );
}

#[test]
fn lookup_selects_exact_source_and_allocation_retries_only_after_release() {
    let (mut agent, control) = control::connected();
    let generation = control.generation;
    let selector = crate::TrackSelector {
        room: "room".into(),
        participant_id: "external".into(),
        track_id: "camera".into(),
    };
    let crate::ResourceResult::Owned { owner } = agent
        .resource(crate::ResourceCommand::ClaimVideo {
            selector: selector.clone(),
        })
        .unwrap()
    else {
        panic!("video owner")
    };
    agent
        .resource(crate::ResourceCommand::ObserveVideo {
            owner,
            observation: crate::VideoObservation {
                visible: true,
                ..Default::default()
            },
        })
        .unwrap();
    let Request::SourceLookup(query) = control.next(&mut agent) else {
        panic!("lookup")
    };
    assert_eq!(
        query.source,
        Some(selector.address(state::TrackKind::Video))
    );
    let track = native_media::track(
        "lookup-only-source",
        &selector.participant_id,
        &selector.track_id,
        crate::MediaKind::Video,
    );
    assert_eq!(
        selected(
            agent.active.webrtc_fixture(),
            &selector,
            state::TrackKind::Video
        ),
        None
    );
    control.lookup(&mut agent, query, Outcome::Track(track.clone()));
    let Effect::Rtc(RtcEffect::AllocateMedia {
        operation,
        allocations,
        ..
    }) = next_without_data_timer(&mut agent)
    else {
        panic!("receiver allocation")
    };
    let slot = allocations[0].slot.clone();
    let resource = Resource::LogicalReception(slot.clone());
    let active = agent.active.webrtc_fixture();
    assert_eq!(
        selected(active, &selector, state::TrackKind::Video),
        Some(track.publication_id.as_str())
    );
    assert_eq!(
        source_room_for_track(active, &agent.desired, &track.publication_id),
        Some(selector.room.clone())
    );
    assert_eq!(
        selected(
            active,
            &crate::TrackSelector {
                room: "other-room".into(),
                ..selector.clone()
            },
            state::TrackKind::Video,
        ),
        None
    );
    assert_eq!(
        selected(
            active,
            &crate::TrackSelector {
                participant_id: "other-participant".into(),
                ..selector.clone()
            },
            state::TrackKind::Video,
        ),
        None
    );

    let want = active.media_wanted[&slot].clone();
    assert!(agent.media_allocated(
        generation,
        operation,
        Vec::new(),
        crate::client_sdp::ApplyOutcome::NotApplied,
        Err(crate::client_sdp::Error::Capacity),
    ));
    let active = agent.active.webrtc_fixture_mut();
    assert!(active.media_capacity.contains(&slot));
    assert!(!active.media_blocked.contains_key(&slot));
    assert_eq!(
        selected(active, &selector, state::TrackKind::Video),
        Some(track.publication_id.as_str())
    );
    allocate_media(active, &mut agent.ids, &mut agent.effects);
    assert!(
        active.media_allocation.is_none(),
        "no retry without release"
    );
    let retiring = MediaSlot::RemoteVideo(u32::MAX - 1);
    let healthy = MediaSlot::RemoteVideo(u32::MAX);
    for (slot, retired, mid) in [(&retiring, true, "retiring"), (&healthy, false, "healthy")] {
        active.media_leases.insert(
            slot.clone(),
            MediaLease {
                resource: Resource::Reception(slot.clone()),
                mid: mid.into(),
                identity_pending: false,
                retired,
                retirement_failed: false,
                wire_retired: retired,
                source: None,
            },
        );
    }
    retire_media(active, &mut agent.ids, &mut agent.effects);
    let release = active.media_retirement.as_ref().unwrap().operation;
    agent.media_retired(
        generation,
        release,
        crate::client_sdp::ApplyOutcome::Applied,
        Ok(Default::default()),
    );
    let active = agent.active.webrtc_fixture_mut();
    assert!(!active.media_leases.contains_key(&retiring));
    assert!(!active.media_leases[&healthy].retired);
    assert_eq!(active.media_leases[&healthy].mid, "healthy");
    allocate_media(active, &mut agent.ids, &mut agent.effects);
    assert_ne!(
        active.media_allocation.as_ref().unwrap().operation,
        operation
    );
    assert_eq!(
        active.media_allocation.as_ref().unwrap().wanted[&slot],
        want
    );
    let retry = active.media_allocation.as_ref().unwrap().operation;
    let stale_generation = agent.ids.generation();
    let rejected_format = || Err(crate::client_sdp::Error::Envelope("private MID".into()));
    assert!(!agent.media_allocated(
        stale_generation,
        retry,
        Vec::new(),
        crate::client_sdp::ApplyOutcome::NotApplied,
        rejected_format(),
    ));
    assert!(receiver_preparation_error(agent.active.webrtc_fixture(), &resource).is_none());
    assert!(agent.media_allocated(
        generation,
        retry,
        Vec::new(),
        crate::client_sdp::ApplyOutcome::NotApplied,
        rejected_format(),
    ));
    let failed = agent.video_subscription_state(owner).unwrap();
    assert_eq!(
        failed.admission,
        crate::ffi::PublicationAdmissionStatus::Admitted
    );
    assert_eq!(failed.error, None);
    assert_eq!(failed.execution, crate::ffi::PublicationExecution::Failed);
    let error = failed.execution_error.unwrap();
    assert_eq!(error.code, crate::ffi::ErrorCode::Unsupported);
    assert!(!error.message.contains("private MID"));
    let matched = super::super::SelectorMatch {
        room: selector.room,
        participant_id: selector.participant_id,
        track_id: selector.track_id,
        kind: super::super::SelectorTrackKind::Video,
    };
    assert_eq!(
        super::super::subscription::collection_receiver_error(&agent, &matched),
        Some(error)
    );
    assert!(
        super::super::subscription::collection_receiver_error(
            &agent,
            &super::super::SelectorMatch {
                track_id: "other".into(),
                ..matched
            }
        )
        .is_none()
    );
    agent
        .resource(crate::ResourceCommand::Release { owner })
        .unwrap();
    assert!(agent.video_subscription_state(owner).is_err());
}
