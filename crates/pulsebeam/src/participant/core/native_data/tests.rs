use super::*;
use crate::media::ChannelId;

use pulsebeam_proto::state::{control_result::Outcome, datagram, resource_spec};
pub(in crate::participant::core) const fn resource(index: u64) -> u64 {
    datagram::WEB_RESOURCE_KEY_BIT + index
}

pub(in crate::participant::core) struct NativeParticipant {
    endpoint: Connection,
    pub(in crate::participant::core) signaling: crate::control::fixture::NativeControl,
    sources: BTreeMap<[u8; 16], (PublicationLifetime, Track)>,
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
                if matches!(
                    error,
                    pulsebeam_endpoint::client::native::InputError::Output(_)
                ) {
                    DisconnectReason::SignalingOutput
                } else {
                    DisconnectReason::SignalingInput
                },
            );
        }
    }

    pub(in crate::participant::core) fn pump(&mut self, sink: &mut PipelineSinkRef<'_>) {
        for _ in 0..32 {
            self.service_control();
            if self.endpoint.client.reason().is_some() {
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
        }
        panic!("bounded controller/endpoint fixture did not quiesce");
    }

    // Exercise execution after profile resolution. Connected Fabric peers cover wire admission.
    pub(in crate::participant::core) fn submit_resolved(
        &mut self,
        index: u64,
        revision: u64,
        spec: Option<wire::ResourceSpec>,
    ) -> Result<(), pulsebeam_endpoint::client::native::InputError> {
        use wire::{control_intent::Action, resource_spec::Declaration};
        let action = match spec.as_ref() {
            None => Action::Retire(wire::control_intent::Retire {}),
            Some(spec) => match spec.declaration.as_ref().unwrap() {
                Declaration::Publication(value) => Action::Publication(wire::ControlPublication {
                    name: value.track_id.clone(),
                    profile_id: 1,
                    settings: spec.settings,
                    opaque: match &value.kind {
                        Some(wire::publication_spec::Kind::Data(data)) => data.opaque,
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
        sink: &mut PipelineSinkRef<'_>,
    ) {
        self.submit_resolved(index, revision, spec).unwrap();
        self.pump(sink);
    }

    pub(in crate::participant::core) fn result(
        &mut self,
        index: u64,
    ) -> Option<wire::ControlResult> {
        self.service_control();
        self.signaling.control_result(resource(index), unix_now())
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
            Outcome::Gone(pulsebeam_endpoint::client::native::failure(code))
        );
    }

    pub(in crate::participant::core) fn expose(&mut self, track: Track) {
        self.sources
            .insert(*track.id().as_bytes(), (PublicationLifetime(1), track));
    }

    pub(in crate::participant::core) fn execute_native_command(
        &mut self,
        command: ExecutionCommand,
        sink: &mut PipelineSinkRef<'_>,
    ) {
        self.signaling.command(command);
        self.pump(sink);
    }

    pub(in crate::participant::core) fn retire_native_resource(
        &mut self,
        reference: u64,
        sink: &mut PipelineSinkRef<'_>,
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
    participant_with_capabilities(pulsebeam_endpoint::client::rtp::capabilities())
}
pub(in crate::participant::core) fn participant_with_capabilities(
    capabilities: wire::RtpCapabilities,
) -> NativeParticipant {
    let expiry = unix_now() + 60;
    let (mut rtc, mut resources, _) =
        crate::control::application_only_test_connection_and_binding();
    pulsebeam_endpoint::client::rtp::admission::initialize(&mut rtc.connection, &capabilities)
        .unwrap();
    let channel = pulsebeam_endpoint::client::webrtc::web_resource_config().unwrap();
    resources.slots.web_resource_channel = Some(
        rtc.connection
            .install_data_channel(Instant::now().into(), channel)
            .unwrap(),
    );
    let mut config = ConnectionConfig {
        scope: crate::entity::ProjectRoomKey::fixture(entity::RoomId::new("native-data").unwrap())
            .into(),
        participant_id: crate::entity::fixture_participant_id(),
        connection_id: entity::ConnectionId::new(),
        profile: SignalingProtocol::State,
        authorization_expiry: pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(expiry),
        rtc: rtc.into(),
        resources,
    };
    let (signaling, endpoint) = crate::control::fixture::NativeControl::new(
        config.participant_id,
        config.connection_id,
        config.scope.room.unwrap(),
        Some(capabilities),
        expiry,
    );
    config.resources.native_handoff = Some(endpoint);
    let mut participant = NativeParticipant {
        endpoint: Connection::new(config, std::task::Waker::noop().clone()).0,
        signaling,
        sources: BTreeMap::new(),
    };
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
                    opaque: Some(wire::OpaqueOptions::topic(wire::DataDelivery::Latest)),
                    binding: Some(
                        wire::SctpRtpInstance {
                            stream_id: 2,
                            primary: 1,
                            rtcp_sender: 99,
                        }
                        .install(90_000, 1058)
                        .track_binding(),
                    ),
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
    let channel = crate::media::ChannelId::from_value(2);
    // Exercise the retained runtime receipt directly, not SCTP admission or an Installed claim.
    participant
        .native_data
        .channels
        .insert(channel, work.reference);
    let parameters = wire::SctpRtpInstance {
        stream_id: 2,
        primary: 1,
        rtcp_sender: 99,
    };
    let parameters = parameters.install(90_000, 1058).rtp_scope().unwrap();
    let installation = participant
        .transport
        .install_fabric_data(pulsebeam_rtc::RtpDirection::Receive, parameters)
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
            authority: pulsebeam_core::fabric::cutoff::Lease::new(
                crate::entity::fixture_authorization_expiry(),
            ),
            channel,
            parameters,
            direct: None,
            admitted: false,
            meta,
            facts: wire::DataTrack::topic(wire::DataDelivery::Lossy),
            enabled: false,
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
fn sctp_publisher_does_not_stage_or_acknowledge_a_pending_sctp_installation() {
    let mut participant = participant();
    let mut reports = std::collections::VecDeque::new();
    let mut sink = PipelineSinkRef::new(&mut reports, &participant);
    let mut spec = declaration();
    let Some(resource_spec::Declaration::Publication(publication)) = &mut spec.declaration else {
        panic!("publication")
    };
    let Some(wire::publication_spec::Kind::Data(data)) = &mut publication.kind else {
        panic!("DATA publication")
    };
    let parameters = wire::SctpRtpInstance {
        stream_id: 2,
        primary: 7,
        rtcp_sender: 99,
    };
    data.opaque = Some(wire::OpaqueOptions::topic(wire::DataDelivery::Latest));
    data.binding = Some(parameters.install(90_000, 1058).track_binding());
    let parameters = parameters.install(90_000, 1058).rtp_scope().unwrap();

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

    let installation = pending.installation;
    participant.native_data_opened(
        installation,
        crate::participant::transport::fabric_data_config(
            pulsebeam_rtc::RtpDirection::Receive,
            parameters,
        )
        .unwrap(),
        &mut sink,
    );
    assert!(!sink.has_sources());
    assert!(sink.published().is_empty());
    assert!(participant.result(1).is_none());
}

#[test]
fn bootstrap_failure_belongs_to_the_exact_reserved_installation() {
    let stale = participant().client.slots.web_resource_channel.unwrap();
    let mut participant = participant();
    let current = participant.client.slots.web_resource_channel.unwrap();
    assert_eq!(current.channel(), stale.channel());
    assert_ne!(current, stale);
    let mut reports = Default::default();
    let mut sink = PipelineSinkRef::new(&mut reports, &participant);
    for event in [
        DataChannelEvent::InstallationFailed {
            installation: stale,
        },
        DataChannelEvent::Closed {
            installation: stale,
        },
        DataChannelEvent::Opened {
            installation: stale,
            config: pulsebeam_endpoint::client::webrtc::web_resource_config().unwrap(),
        },
    ] {
        participant.handle_event(Instant::now(), Event::DataChannel(event), &mut sink);
    }
    assert!(participant.client.reason().is_none());
    assert!(participant.client.control_channel().is_none());
    assert_eq!(
        participant.transport.data_channel_installation(current),
        Some(pulsebeam_rtc::DataChannelInstallationState::Pending)
    );
    participant.handle_event(
        Instant::now(),
        Event::DataChannel(DataChannelEvent::InstallationFailed {
            installation: current,
        }),
        &mut sink,
    );
    assert!(matches!(
        participant.client.reason(),
        Some(DisconnectReason::SignalingClosed)
    ));
}

#[test]
fn declaration_without_a_usable_binding_is_not_invented_execution() {
    let mut participant = participant();
    let mut reports = std::collections::VecDeque::new();
    let mut sink = PipelineSinkRef::new(&mut reports, &participant);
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
    assert!(participant.client.reason().is_none());
    assert!(participant.native_data.publications.is_empty());
    assert!(participant.native_data.channels.is_empty());
    assert!(participant.native_data.deadlines.is_empty());
    assert!(sink.published().is_empty());
    participant.rejected(1, 1, wire::FailureCode::InvalidConfiguration);
}

#[test]
fn full_tcp_writer_keeps_preparation_deadlines_live() {
    let mut participant = participant();
    participant
        .submit_resolved(1, 1, Some(declaration()))
        .unwrap();
    let work = participant.signaling.take_preparation().unwrap().unwrap();
    assert!(participant.admit_native_preparation(work));
    let now = Instant::now();
    let deadline = now + Duration::from_millis(1);
    retain_publication(&mut participant, work, Some(deadline));
    let local = "127.0.0.1:6000".parse().unwrap();
    let remote = "127.0.0.1:5000".parse().unwrap();
    let (flow, outgoing, _drain) = crate::ice_tcp::fixture_with_drain(
        crate::SocketBinding::new(crate::SocketId::new(0), 7),
        local,
        remote,
    );
    assert!(participant.transport.bind_tcp_flow(flow));
    participant.transport.send_tcp(local, remote, vec![1]);
    let mut reports = std::collections::VecDeque::new();
    let mut sink = PipelineSinkRef::new(&mut reports, &participant);
    assert_eq!(participant.turn(now, &mut sink).deadline, Some(deadline));
    let next = participant.turn(deadline, &mut sink);
    assert!(next.deadline.is_none_or(|at| at > deadline));
    assert!(participant.native_data.deadline().is_none());
    assert!(participant.native_data.publications.is_empty());
    let (mut wakes, wake) = pulsebeam_runtime::rt::EndpointWake::pair();
    assert!(!participant.transport.poll_tcp_capacity(&wake));
    drop(outgoing);
    assert!(wakes.take());
    assert!(participant.transport.poll_tcp_capacity(&wake));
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
        let mut reports = std::collections::VecDeque::new();
        let mut sink = PipelineSinkRef::new(&mut reports, &participant);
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
        participant.observe_native_authority();
        if let Some(installation) = retained {
            assert!(
                participant
                    .transport
                    .data_channel_installation(installation)
                    .is_none()
            );
        }
        participant.signaling.replace_grant(100, u64::MAX);
        participant.observe_native_authority();
        assert!(participant.client.terminal());
        assert_eq!(participant.client.expiry().unix_seconds(), 0);
        assert!(!participant.native_scope_authorized(work.scope(), unix_now()));
        assert!(participant.native_data.publications.is_empty());
        assert!(participant.native_data.channels.is_empty());
        assert!(participant.native_data.deadline().is_none());
        assert!(participant.native_receivers.deadline().is_none());
        assert!(sink.published().is_empty());
        assert!(participant.client.reason().is_none());
        let terminal = participant
            .native_handoff
            .as_mut()
            .unwrap()
            .output_datagram()
            .unwrap();
        let result =
            datagram::decode_session_result(&terminal, datagram::MAX_CONTROL_BYTES).unwrap();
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
                source: crate::entity::fixture_publication(
                    participant.connection_id,
                    TrackKind::Data,
                    "contradiction",
                ),
                enabled: true,
                ready: true,
            },
        )),
    );
    assert!(participant.native_execution.pending.is_empty());
    assert!(matches!(
        participant.client.reason(),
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
    assert!(participant.client.reason().is_none());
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
    let mut reports = std::collections::VecDeque::new();
    let mut sink = PipelineSinkRef::new(&mut reports, &participant);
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
        installation,
        crate::participant::transport::fabric_data_config(
            pulsebeam_rtc::RtpDirection::Receive,
            parameters,
        )
        .unwrap(),
        &mut sink,
    );
    let pending = participant
        .native_data
        .publications
        .get_mut(&resource(1))
        .unwrap();
    assert!(!pending.admitted && !pending.retiring && pending.preparation.is_some());
    assert!(pending.admit());
    pending.enabled = true;
    let track = Track::opaque(pending.meta.clone(), pending.facts, None);
    assert_eq!(track.meta().track_id.unwrap().as_str(), "camera-updates");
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
            Err(pulsebeam_endpoint::client::native::InputError::Resource(
                pulsebeam_endpoint::client::native::replay::Refusal::Settling
            ))
        ));
        assert!(participant.native_data.publications[&resource(1)].retiring);
        assert!(!participant.native_data.publications[&resource(1)].enabled);
        assert!(participant.native_data.channels.is_empty());
        assert!(participant.result(1).is_none());
    }
    assert_eq!(sink.unpublished(), vec![id]);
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
    assert!(participant.client.reason().is_none());
    participant.client.set_fixture_expiry(
        pulsebeam_core::auth::AuthorizationExpiry::from_unix_seconds(unix_now()),
    );
    assert!(!participant.fabric_io_authorized());
    assert!(participant.client.reason().is_none());
}
