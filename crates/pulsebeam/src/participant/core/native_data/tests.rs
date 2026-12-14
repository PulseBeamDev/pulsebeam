use super::*;
use crate::media::ChannelId;
use crate::participant::event::test_utils::MockParticipantSink;
use pulsebeam_proto::state::{control_result::Outcome, datagram, resource_spec};
pub(in crate::participant::core) const fn resource(index: u64) -> u64 {
    datagram::WEB_RESOURCE_KEY_BIT + index
}

pub(in crate::participant::core) struct NativeParticipant {
    endpoint: Connection,
    pub(in crate::participant::core) signaling: crate::control::native::fixture::NativeControl,
    sources: BTreeMap<[u8; 16], (TrackHandle, Track)>,
}

impl std::ops::Deref for NativeParticipant {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        &self.endpoint
    }
}

impl std::ops::DerefMut for NativeParticipant {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.endpoint
    }
}

impl NativeParticipant {
    fn service_control(&mut self) {
        let sources = &self.sources;
        if let Err(error) = self
            .signaling
            .service(|source| sources.get(source.as_bytes()).map(|(_, track)| track))
        {
            self.endpoint.disconnect(
                if matches!(error, crate::control::native::InputError::Output(_)) {
                    DisconnectReason::SignalingOutput
                } else {
                    DisconnectReason::SignalingInput
                },
            );
        }
    }

    fn pump(&mut self, sink: &mut impl ParticipantSink) {
        for _ in 0..32 {
            self.service_control();
            if self.endpoint.disconnect_reason.is_some() {
                return;
            }
            if !self
                .endpoint
                .native_handoff
                .as_mut()
                .unwrap()
                .commands_pending()
            {
                return;
            }
            self.endpoint
                .begin_native_control_turn(Instant::now(), sink);
            for (handle, track) in self.sources.values() {
                if self.endpoint.native_receivers.contains_source(track.id())
                    && self.endpoint.downstream.track_candidate(*handle).is_none()
                {
                    self.endpoint.add_track_candidate(*handle, track.clone());
                }
            }
        }
        panic!("bounded controller/endpoint fixture did not quiesce");
    }

    // Exercise execution after profile resolution. Connected Fabric peers cover wire admission.
    pub(in crate::participant::core) fn submit_resolved(
        &mut self,
        index: u64,
        revision: u64,
        spec: Option<wire::ResourceSpec>,
    ) -> Result<(), crate::control::native::InputError> {
        use wire::{control_intent::Action, resource_spec::Declaration};
        let action = match spec.as_ref() {
            None => Action::Retire(wire::control_intent::Retire {}),
            Some(spec) => match spec.declaration.as_ref().unwrap() {
                Declaration::Publication(value) => Action::Publication(wire::ControlPublication {
                    name: value.track_id.clone(),
                    profile_id: 1,
                    settings: spec.settings,
                    data_delivery: match &value.kind {
                        Some(wire::publication_spec::Kind::Data(data)) => Some(data.delivery),
                        _ => None,
                    },
                    binding_id: None,
                }),
                Declaration::Subscription(value) => {
                    Action::Subscription(wire::ControlSubscription {
                        room: value.source_room.clone(),
                        publication_id: value.publication_id.clone(),
                        profile_id: 1,
                        settings: spec.settings,
                        ..Default::default()
                    })
                }
                _ => panic!("expected publication or subscription"),
            },
        };
        let request = wire::ResourceRequest {
            generation: 1,
            intent: Some(wire::ControlIntent {
                resource: resource(index),
                revision,
                action: Some(action),
            }),
            attachment: None,
        };
        let (command, _) = self
            .signaling
            .apply_control_intent(request, unix_now(), |_, _| Ok(spec.unwrap()))?;
        if let Some(command) = command {
            self.signaling.command(command);
        }
        Ok(())
    }

    pub(in crate::participant::core) fn change(
        &mut self,
        index: u64,
        revision: u64,
        spec: Option<wire::ResourceSpec>,
        sink: &mut impl ParticipantSink,
    ) {
        self.submit_resolved(index, revision, spec).unwrap();
        self.pump(sink);
    }

    pub(in crate::participant::core) fn result(
        &mut self,
        index: u64,
    ) -> Option<wire::ControlResult> {
        self.service_control();
        self.signaling
            .control_result(resource(index), unix_now())
            .unwrap()
    }

    #[track_caller]
    pub(in crate::participant::core) fn outcome(&mut self, index: u64, revision: u64) -> Outcome {
        let result = self.result(index).expect("settled control result");
        assert_eq!(
            (result.resource, result.revision),
            (resource(index), revision)
        );
        result.outcome.unwrap()
    }

    #[track_caller]
    pub(in crate::participant::core) fn live(
        &mut self,
        index: u64,
        revision: u64,
    ) -> wire::ControlLive {
        let outcome = self.outcome(index, revision);
        let Outcome::Live(live) = outcome else {
            panic!("expected live resource: {outcome:?}")
        };
        assert_eq!(live.binding_id, resource(index));
        live
    }

    #[track_caller]
    pub(in crate::participant::core) fn rejected(
        &mut self,
        index: u64,
        revision: u64,
        code: wire::FailureCode,
    ) {
        let outcome = self.outcome(index, revision);
        let Outcome::Failure(failure) = outcome else {
            panic!("expected refusal: {outcome:?}")
        };
        assert_eq!(failure.code(), code);
    }
    #[track_caller]
    pub(in crate::participant::core) fn gone(&mut self, index: u64, code: wire::FailureCode) {
        assert_eq!(
            self.outcome(index, index),
            Outcome::Gone(crate::control::native::failure(code))
        );
    }

    pub(in crate::participant::core) fn add_track_candidate(
        &mut self,
        handle: TrackHandle,
        track: Track,
    ) {
        self.sources
            .insert(*track.id().as_bytes(), (handle, track.clone()));
        self.endpoint.add_track_candidate(handle, track);
    }

    pub(in crate::participant::core) fn remove_track_candidate(
        &mut self,
        handle: TrackHandle,
        track: PublicationKey,
    ) {
        self.sources.remove(track.as_bytes());
        self.endpoint.remove_track_candidate(handle, track);
    }

    pub(in crate::participant::core) fn advance_native_source(
        &mut self,
        sink: &mut impl ParticipantSink,
    ) -> bool {
        self.pump(sink);
        let progressed = self.endpoint.advance_native_source(sink);
        self.service_control();
        progressed
    }

    pub(in crate::participant::core) fn execute_native_command(
        &mut self,
        command: ExecutionCommand,
        sink: &mut impl ParticipantSink,
    ) {
        self.signaling.command(command);
        self.pump(sink);
    }

    pub(in crate::participant::core) fn retire_native_resource(
        &mut self,
        reference: u64,
        sink: &mut impl ParticipantSink,
    ) {
        let command = self.signaling.retirement_command(reference).unwrap();
        self.execute_native_command(command, sink);
    }

    fn complete_native_preparation(
        &mut self,
        work: Preparation,
        result: Result<ResourceExecution, ExecutionFailure>,
    ) {
        self.endpoint.complete_native_preparation(work, result);
        self.service_control();
    }
}

fn participant() -> NativeParticipant {
    participant_with_capabilities(crate::control::rtp::capabilities())
}
pub(in crate::participant::core) fn participant_with_capabilities(
    capabilities: wire::RtpCapabilities,
) -> NativeParticipant {
    let expiry = unix_now() + 60;
    let (mut rtc, mut resources, _) =
        crate::control::application_only_test_connection_and_binding();
    crate::control::rtp::initialize(&mut rtc.connection, &capabilities).unwrap();
    let channel = crate::participant::signaling::web_resource_config().unwrap();
    resources.web_resource_channel = Some(channel.clone());
    let mut config = ConnectionConfig {
        scope: crate::entity::ProjectRoomKey::fixture(entity::RoomId::new("native-data").unwrap())
            .into(),
        participant_id: crate::entity::fixture_participant_id(),
        connection_id: entity::ConnectionId::new(),
        profile: SignalingProtocol::State,
        authorization_expiry: Some(
            pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(expiry),
        ),
        rtc: rtc.into(),
        resources,
    };
    let (mut signaling, endpoint) = crate::control::native::fixture::NativeControl::new(
        config.participant_id,
        config.connection_id,
        config.scope.room.unwrap(),
        Some(capabilities),
        expiry,
    );
    signaling.web_profiles(Vec::new());
    config.resources.native_handoff = Some(endpoint);
    let mut participant = NativeParticipant {
        endpoint: Connection::new(config, ShardId::new(0), 8),
        signaling,
        sources: BTreeMap::new(),
    };
    participant.handle_event(
        Instant::now(),
        Event::DataChannel(DataChannelEvent::Opened {
            channel: channel.id.unwrap(),
            config: channel,
        }),
        &mut MockParticipantSink::new(),
    );
    participant.service_control();
    participant
}

fn declaration() -> wire::ResourceSpec {
    wire::ResourceSpec {
        settings: Some(wire::ResourceSettings {
            enabled: Some(true),
            receive: None,
        }),
        declaration: Some(resource_spec::Declaration::Publication(
            wire::PublicationSpec {
                track_id: "camera-updates".into(),
                kind: Some(wire::publication_spec::Kind::Data(wire::DataPublication {
                    delivery: wire::DataDelivery::Latest as i32,
                    binding: Some(wire::TrackBinding {
                        transport: Some(wire::track_binding::Transport::SctpDataV1(
                            wire::SctpDataV1Parameters {
                                stream_id: Some(1),
                                packet_format: pulsebeam_proto::data_endpoint::FABRIC_PACKET,
                                channel_incarnation: 1,
                                rtp_ssrc: 1,
                                delivery: wire::DataDelivery::Latest as i32,
                            },
                        )),
                    }),
                })),
            },
        )),
    }
}

fn retain_publication(
    participant: &mut NativeParticipant,
    work: Preparation,
    deadline: Option<Instant>,
) -> (ChannelId, pulsebeam_rtc::DataChannelInstallation) {
    let channel = crate::media::ChannelId::from_value(1);
    // Exercise the retained runtime receipt directly, not SCTP admission or an Installed claim.
    participant
        .native_data
        .channels
        .insert(channel, work.reference);
    let parameters = wire::SctpDataV1Parameters {
        stream_id: Some(1),
        packet_format: pulsebeam_proto::data_endpoint::FABRIC_PACKET,
        channel_incarnation: 1,
        rtp_ssrc: 1,
        delivery: wire::DataDelivery::Latest as i32,
    };
    let installation = participant
        .transport
        .install_fabric_data(parameters)
        .unwrap();
    let meta = track::TrackMeta {
        room: participant.scope.joined_room().unwrap(),
        id: PublicationKey::Data(entity::PublicationId::mint()),
        origin: participant.participant_id,
        connection_id: participant.connection_id,
        track_id: Some(entity::TrackId::new("camera-updates").unwrap()),
    };
    participant.native_data.publications.insert(
        work.reference,
        DataPublication {
            channel,
            parameters,
            direct: None,
            admitted: false,
            meta,
            lane: DataLane::Lossy,
            enabled: false,
            opened: false,
            installation,
            retiring: false,
            preparation: Some(work),
            storage_sequence: work.scope().sequence,
            deadline,
        },
    );
    if let Some(deadline) = deadline {
        participant
            .native_data
            .deadlines
            .insert((deadline, work.reference));
    }
    (channel, installation)
}

#[test]
fn data_v1_publisher_does_not_stage_or_acknowledge_a_pending_sctp_installation() {
    let mut participant = participant();
    let mut sink = MockParticipantSink::new();
    let mut spec = declaration();
    let Some(resource_spec::Declaration::Publication(publication)) = &mut spec.declaration else {
        panic!("publication")
    };
    let Some(wire::publication_spec::Kind::Data(data)) = &mut publication.kind else {
        panic!("DATA publication")
    };
    let parameters = wire::SctpDataV1Parameters {
        stream_id: Some(1),
        packet_format: pulsebeam_proto::data_endpoint::FABRIC_PACKET,
        channel_incarnation: 7,
        rtp_ssrc: 7,
        delivery: wire::DataDelivery::Latest as i32,
    };
    data.delivery = wire::DataDelivery::Latest as i32;
    data.binding = Some(wire::TrackBinding {
        transport: Some(wire::track_binding::Transport::SctpDataV1(parameters)),
    });

    participant.change(1, 1, Some(spec), &mut sink);
    let pending = participant
        .native_data
        .publications
        .get(&resource(1))
        .unwrap();
    assert_eq!(
        participant
            .transport
            .data_channel_installation(pending.installation),
        Some(pulsebeam_rtc::DataChannelInstallationState::Pending)
    );

    participant.native_data_opened(
        ChannelId::from_value(1),
        crate::participant::transport::fabric_data_config(parameters).unwrap(),
        &mut sink,
    );
    assert!(sink.fabric_publications.is_empty());
    assert!(sink.publish_track_calls.is_empty());
    assert!(participant.result(1).is_none());
}

#[test]
fn reserved_channel_uses_control_contract_without_label_grammar() {
    let mut participant = participant();
    let mut sink = MockParticipantSink::new();
    let mut config = crate::participant::signaling::web_resource_config().unwrap();
    let channel = config.id.unwrap();
    config.label = "opaque control channel".into();
    config.protocol = "opaque transport protocol".into();
    participant.negotiated.web_resource_channel = Some(config.clone());
    config.priority = pulsebeam_rtc::DataChannelPriority::HIGH;
    participant.handle_event(
        Instant::now(),
        Event::DataChannel(DataChannelEvent::Opened {
            channel,
            config: config.clone(),
        }),
        &mut sink,
    );
    assert!(participant.disconnect_reason.is_none());
    assert_eq!(participant.web_resource_channel, Some(channel));
    config.protocol = "wrong protocol".into();
    participant.handle_event(
        Instant::now(),
        Event::DataChannel(DataChannelEvent::Opened { channel, config }),
        &mut sink,
    );
    assert!(matches!(
        participant.disconnect_reason,
        Some(DisconnectReason::SignalingInput)
    ));
}

#[test]
fn declaration_without_a_usable_binding_is_not_invented_execution() {
    let mut participant = participant();
    let mut sink = MockParticipantSink::new();
    let mut spec = declaration();
    let Some(resource_spec::Declaration::Publication(publication)) = spec.declaration.as_mut()
    else {
        panic!("publication");
    };
    let Some(wire::publication_spec::Kind::Data(data)) = publication.kind.as_mut() else {
        panic!("data");
    };
    data.binding = None;
    participant.change(1, 1, Some(spec), &mut sink);
    assert_eq!(participant.native_execution.sequence, 0);
    assert!(participant.native_execution.pending.is_empty());
    assert!(participant.disconnect_reason.is_none());
    assert!(participant.native_data.publications.is_empty());
    assert!(participant.native_data.channels.is_empty());
    assert!(participant.native_data.deadlines.is_empty());
    assert!(sink.publish_track_calls.is_empty());
    participant.rejected(1, 1, wire::FailureCode::InvalidConfiguration);
}

#[test]
fn terminal_handoff_fences_prefetched_and_in_flight_work_without_blocking_output() {
    for in_flight in [false, true] {
        let mut participant = participant();
        participant
            .submit_resolved(1, 1, Some(declaration()))
            .unwrap();
        let work = participant.signaling.take_preparation().unwrap().unwrap();
        let queued = participant
            .signaling
            .prepare_execution(&work, unix_now(), None, |_| panic!("publication context"))
            .unwrap()
            .unwrap();
        let delayed = participant
            .signaling
            .prepare_execution(&work, unix_now(), None, |_| panic!("publication context"))
            .unwrap()
            .unwrap();
        participant.signaling.command(queued);
        assert!(
            participant
                .native_handoff
                .as_mut()
                .unwrap()
                .commands_pending()
        );
        let remaining = participant
            .signaling
            .prepare_execution(&work, unix_now(), None, |_| panic!("publication context"))
            .unwrap()
            .unwrap();
        participant.signaling.command(remaining);
        let mut sink = MockParticipantSink::new();
        assert!(participant.native_scope_authorized(work.scope(), unix_now()));
        let retained = if in_flight {
            assert!(participant.admit_native_preparation(work));
            let (_, installation) = retain_publication(
                &mut participant,
                work,
                Some(Instant::now() + Duration::from_secs(1)),
            );
            assert!(
                participant
                    .transport
                    .data_channel_installation(installation)
                    .is_some()
            );
            assert_eq!(participant.native_data.publications.len(), 1);
            assert!(participant.native_data.deadline().is_some());
            Some(installation)
        } else {
            None
        };
        participant
            .signaling
            .begin_terminal(wire::CloseReason::AuthorizationRevoked)
            .unwrap();
        assert!(!participant.native_handoff.as_ref().unwrap().failed());
        assert!(
            !participant
                .native_handoff
                .as_mut()
                .unwrap()
                .commands_pending()
        );
        assert!(
            participant
                .native_handoff
                .as_mut()
                .unwrap()
                .command()
                .is_none()
        );
        assert!(!participant.native_execution_current(work.scope(), unix_now()));
        assert!(participant.native_callback_fenced(work.scope().binding));
        participant
            .endpoint
            .execute_native_command(delayed, &mut sink);
        participant.native_ready();
        if let Some(installation) = retained {
            assert!(
                participant
                    .transport
                    .data_channel_installation(installation)
                    .is_none()
            );
        }
        participant.input(ParticipantInput::Authorization {
            revision: 100,
            expiry: Some(i64::MAX),
        });
        assert!(participant.native_terminal);
        assert_eq!(participant.authorization_expiry.unwrap().unix_seconds(), 0);
        assert!(!participant.native_scope_authorized(work.scope(), unix_now()));
        assert!(participant.native_data.publications.is_empty());
        assert!(participant.native_data.channels.is_empty());
        assert!(participant.native_data.deadline().is_none());
        assert!(participant.native_receivers.deadline().is_none());
        assert!(sink.publish_track_calls.is_empty());
        assert!(participant.disconnect_reason.is_none());
        let terminal = participant
            .native_handoff
            .as_mut()
            .unwrap()
            .output_datagram()
            .unwrap();
        let result =
            datagram::decode_ownership_result(&terminal, datagram::MAX_CONTROL_BYTES).unwrap();
        assert_eq!(
            result.closed,
            Some(wire::CloseReason::AuthorizationRevoked as i32)
        );
    }
}

#[test]
fn contradictory_execution_fact_terminates_its_connection() {
    let mut participant = participant();
    participant
        .submit_resolved(1, 1, Some(declaration()))
        .unwrap();
    let work = participant.signaling.take_preparation().unwrap().unwrap();
    let _command = participant
        .signaling
        .prepare_execution(&work, unix_now(), None, |_| panic!("publication context"))
        .unwrap()
        .unwrap();
    assert!(participant.admit_native_preparation(work));
    participant.complete_native_preparation(
        work,
        Ok(ResourceExecution::Receiver(
            crate::participant::policy::ReceiverExecution {
                source: participant
                    .connection_id
                    .fixture_publication(TrackKind::Data, "contradiction"),
                enabled: true,
                ready: true,
            },
        )),
    );
    assert!(participant.native_execution.pending.is_empty());
    assert!(matches!(
        participant.disconnect_reason,
        Some(DisconnectReason::SignalingOutput)
    ));
}

#[test]
fn repeated_retirement_keeps_the_receipt_and_does_not_erase_a_reused_channel_index() {
    let mut participant = participant();
    participant
        .submit_resolved(1, 1, Some(declaration()))
        .unwrap();
    let work = participant.signaling.take_preparation().unwrap().unwrap();
    let in_flight_duplicate = participant
        .signaling
        .prepare_execution(&work, unix_now(), None, |_| panic!("publication context"))
        .unwrap()
        .unwrap();
    assert_eq!(participant.native_execution.sequence, 0);
    assert!(!participant.native_execution.contains(work.scope()));
    assert!(participant.admit_native_preparation(work));
    assert!(!participant.admit_native_preparation(work));
    assert!(participant.native_execution.contains(work.scope()));
    assert!(
        participant
            .signaling
            .preparation_current(&work, unix_now())
            .unwrap()
    );
    assert!(participant.disconnect_reason.is_none());
    let delayed = participant
        .signaling
        .prepare_execution(&work, unix_now(), None, |_| panic!("publication context"))
        .unwrap()
        .unwrap();
    let duplicate = participant
        .signaling
        .prepare_execution(&work, unix_now(), None, |_| panic!("publication context"))
        .unwrap()
        .unwrap();
    let (channel, installation) = retain_publication(&mut participant, work, None);
    let mut sink = MockParticipantSink::new();
    participant.execute_native_command(in_flight_duplicate, &mut sink);
    assert!(participant.native_execution.contains(work.scope()));
    assert!(
        participant
            .signaling
            .preparation_current(&work, unix_now())
            .unwrap()
    );
    assert!(
        participant.native_data.publications[&resource(1)]
            .preparation
            .is_some()
    );
    assert!(!participant.native_data.publications[&resource(1)].retiring);
    let sequence = participant.native_execution.sequence;
    participant.native_data_closed(channel, &mut sink);
    assert_eq!(participant.native_execution.sequence, sequence);
    let parameters = participant.native_data.publications[&resource(1)].parameters;
    participant.native_data_opened(
        channel,
        crate::participant::transport::fabric_data_config(parameters).unwrap(),
        &mut sink,
    );
    let pending = participant
        .native_data
        .publications
        .get_mut(&resource(1))
        .unwrap();
    assert!(!pending.opened && !pending.retiring && pending.preparation.is_some());
    assert!(!pending.admitted);
    pending.opened = true;
    assert!(pending.admit());
    pending.enabled = true;
    let track = Track::data_publication(pending.meta.clone(), pending.lane);
    assert_eq!(track.publication_label().as_deref(), Some("camera-updates"));
    assert!(!track.requires_reverse_route());
    let id = track.id();
    assert!(!pending.admit());
    assert_eq!(pending.meta.id, id);
    let sequence = participant.native_execution.sequence;
    assert!(!participant.native_callback_fenced(resource(1)));
    participant.fence_native_resource(resource(1));
    assert!(participant.native_callback_fenced(resource(1)));
    assert!(
        participant
            .signaling
            .preparation_current(&work, unix_now())
            .unwrap()
    );
    assert_eq!(participant.native_execution.sequence, sequence);
    assert!(!participant.native_data.can_write(channel));
    assert!(!participant.native_execution.contains(work.scope()));
    participant.defer_native_preparation(work);
    participant.service_control();
    participant
        .endpoint
        .begin_native_control_turn(Instant::now(), &mut sink);
    assert!(participant.native_execution.sequence > sequence);
    assert!(matches!(
        participant.native_execution.pending.get(&resource(1)),
        Some(NativeExecutionState::Fenced)
    ));
    assert!(!participant.native_data.publications[&resource(1)].enabled);
    assert_eq!(
        participant.native_data.publications[&resource(1)].storage_sequence,
        work.scope().sequence
    );
    participant
        .transport
        .cancel_data_channel_installation(installation)
        .unwrap();
    let sequence = participant.native_execution.sequence;
    participant.native_data_closed(channel, &mut sink);
    participant.pump(&mut sink);
    assert_eq!(participant.native_execution.sequence, sequence + 1);
    assert!(participant.native_execution.pending.is_empty());
    assert!(participant.native_data.publications[&resource(1)].retiring);
    assert!(participant.current_native_preparation(work).is_none());
    let sequence = participant.native_execution.sequence;
    participant.execute_native_command(delayed, &mut sink);
    assert_eq!(participant.native_execution.sequence, sequence);
    assert!(participant.native_data.publications[&resource(1)].retiring);
    assert!(!participant.native_data.publications[&resource(1)].enabled);
    for revision in [2, 3] {
        assert!(matches!(
            participant.submit_resolved(1, revision, None),
            Err(crate::control::native::InputError::Resource(
                wire::resource::Refusal::Settling
            ))
        ));
        assert!(participant.native_data.publications[&resource(1)].retiring);
        assert!(!participant.native_data.publications[&resource(1)].enabled);
        assert!(participant.native_data.channels.is_empty());
        assert!(participant.result(1).is_none());
    }
    assert_eq!(sink.unpublish_track_calls, vec![id]);
    // A replacement SID owner can exist after reset while the old graph receipt is pending.
    participant.native_data.channels.insert(channel, 5);
    participant.complete_native_data_cutoff(resource(1), true);
    assert_eq!(participant.native_data.channels.get(&channel), Some(&5));
    participant.execute_native_command(duplicate, &mut sink);
    assert_eq!(participant.native_data.channels.get(&channel), Some(&5));
    assert!(
        !participant
            .native_data
            .publications
            .contains_key(&resource(1))
    );
    assert!(matches!(participant.outcome(1, 1), Outcome::Gone(_)));
    participant.change(1, 3, None, &mut sink);
    assert!(matches!(participant.outcome(1, 3), Outcome::Retired(_)));
    assert!(participant.disconnect_reason.is_none());
    assert!(
        participant
            .transport
            .enqueue_mutation(TransportMutation::Keyframe {
                mid: Mid::from("fenced"),
                encoding: SourceEncoding::Rid(None),
                kind: KeyframeRequestKind::Pli,
            })
    );
    participant.authorization_expiry =
        Some(pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(unix_now()));
    assert!(!participant.apply_one_rtc_mutation(Instant::now()));
    assert!(participant.disconnect_reason.is_none());
    assert!(participant.transport.apply_next_mutation().is_none());
}
