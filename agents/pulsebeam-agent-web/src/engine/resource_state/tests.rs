use super::*;
use agent_core::{
    Agent, AgentConfig, DataDelivery, ResourceCommand, ResourceResult, TrackSelector, TrackSpec,
};

fn config() -> AgentConfig {
    AgentConfig {
        endpoint: "https://example.com".into(),
        token: "token".into(),
        retry: Default::default(),
        log_level: Default::default(),
    }
}

fn selector(track_id: &str) -> TrackSelector {
    TrackSelector {
        room: "room".into(),
        participant_id: "alice".into(),
        track_id: track_id.into(),
    }
}

fn owner(agent: &mut Agent, command: ResourceCommand) -> u64 {
    let ResourceResult::Owned { owner } = agent.resource(command).unwrap() else {
        panic!("expected owned resource");
    };
    owner
}

#[test]
fn named_resources_project_their_own_prejoin_configuration() {
    let mut agent = Agent::new(config()).unwrap();
    let video = owner(
        &mut agent,
        ResourceCommand::ClaimVideo {
            selector: selector("camera"),
        },
    );
    let other_video = owner(
        &mut agent,
        ResourceCommand::ClaimVideo {
            selector: selector("camera"),
        },
    );
    let audio = owner(
        &mut agent,
        ResourceCommand::ClaimAudioSubscription {
            selector: selector("microphone"),
        },
    );
    let data = TrackSpec::Data {
        track_id: "chat".into(),
        delivery: DataDelivery::Reliable,
    };
    let publication = owner(
        &mut agent,
        ResourceCommand::DeclareDataPublication {
            spec: data.clone(),
            capture_clock: None,
            record_dd: false,
        },
    );
    let subscription = owner(
        &mut agent,
        ResourceCommand::ReceiveData {
            spec: data,
            source: selector("chat"),
        },
    );

    agent
        .resource(ResourceCommand::ObserveVideo {
            owner: video,
            observation: agent_core::VideoObservation {
                visible: true,
                height: 720,
                ..Default::default()
            },
        })
        .unwrap();

    let Some(ResourceState::Video(state)) = ResourceKind::Video.state(&agent, video) else {
        panic!("expected video projection")
    };
    assert_eq!(
        (
            state.selector.room.as_str(),
            state.selector.participant_id.as_str(),
            state.selector.track_id.as_str()
        ),
        ("room", "alice", "camera")
    );
    assert!(state.local_enabled);
    assert_eq!(state.configuration.height, 720);
    assert!(!state.closed);
    let Some(ResourceState::Video(other)) = ResourceKind::Video.state(&agent, other_video) else {
        panic!("expected other video projection")
    };
    assert!(!other.local_enabled);
    let Some(ResourceState::Audio(state)) = ResourceKind::Audio.state(&agent, audio) else {
        panic!("expected audio projection")
    };
    assert_eq!(
        (
            state.selector.room.as_str(),
            state.selector.participant_id.as_str(),
            state.selector.track_id.as_str()
        ),
        ("room", "alice", "microphone")
    );
    assert!(!state.closed);
    let Some(ResourceState::DataPublication(state)) =
        ResourceKind::DataPublication.state(&agent, publication)
    else {
        panic!("expected data publication projection")
    };
    assert_eq!(state.track_id, "chat");
    assert_eq!(state.delivery, agent_core::ffi::DataDelivery::Reliable);
    assert!(!state.closed);
    let Some(ResourceState::DataSubscription(state)) =
        ResourceKind::DataSubscription.state(&agent, subscription)
    else {
        panic!("expected data subscription projection")
    };
    let selector = state.selector.unwrap();
    assert_eq!(
        (
            selector.room.as_str(),
            selector.participant_id.as_str(),
            selector.track_id.as_str()
        ),
        ("room", "alice", "chat")
    );
    assert_eq!(
        state.delivery,
        Some(agent_core::ffi::DataDelivery::Reliable)
    );
    assert!(!state.closed);
    assert!(ResourceKind::Video.state(&agent, audio).is_none());
    assert!(ResourceKind::Audio.state(&agent, video).is_none());
    assert!(
        ResourceKind::DataPublication
            .state(&agent, subscription)
            .is_none()
    );
    assert!(
        ResourceKind::DataSubscription
            .state(&agent, publication)
            .is_none()
    );
}

struct TestHost;

impl super::super::Host for TestHost {
    fn monotonic_time(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }

    fn publish_turn(&self, _: &super::super::Turn) {}
    fn execute_effect(&self, _: agent_core::Effect) {}
    fn host_failed(&self, _: &agent_core::Failure) {}
    fn shutdown(&self) {}
}

#[test]
fn driver_release_projects_final_state_and_retires_only_that_owner() {
    use super::super::{Actor, channel::mpsc};

    let mut actor = Actor::new(config(), TestHost).unwrap();
    let (sender, _receiver) = mpsc::channel(4);
    let handle = actor.handle(sender);
    let claim = |actor: &mut Actor<TestHost>, track_id: &str| {
        let (result, _) = actor.driver.resource(ResourceCommand::ClaimVideo {
            selector: selector(track_id),
        });
        let ResourceResult::Owned { owner } = result.unwrap() else {
            panic!("expected video owner");
        };
        owner
    };
    let first = claim(&mut actor, "camera");
    let second = claim(&mut actor, "screen");
    assert!(matches!(
        handle.observe_resource(first, ResourceKind::Video),
        Some(ResourceState::Video(_))
    ));
    assert!(matches!(
        handle.observe_resource(second, ResourceKind::Video),
        Some(ResourceState::Video(_))
    ));

    let (result, turn) = actor.driver.resource(ResourceCommand::ObserveVideo {
        owner: first,
        observation: agent_core::VideoObservation {
            visible: true,
            height: 720,
            ..Default::default()
        },
    });
    result.unwrap();
    let (_, ResourceState::Video(before), closing) = turn
        .resources
        .iter()
        .find(|(owner, _, _)| *owner == first)
        .expect("updated owner projected")
    else {
        panic!("expected video state");
    };
    assert!(!closing);
    assert!(before.local_enabled);
    assert_eq!(before.configuration.height, 720);

    let (result, turn) = actor
        .driver
        .resource(ResourceCommand::Release { owner: first });
    result.unwrap();
    let states: Vec<_> = turn
        .resources
        .iter()
        .filter(|(owner, _, _)| *owner == first)
        .collect();
    assert_eq!(states.len(), 1, "release must emit one final state");
    let (_, ResourceState::Video(final_state), closing) = states[0] else {
        panic!("expected final video state")
    };
    assert!(*closing);
    assert!(final_state.closed);
    assert_eq!(final_state.selector.track_id, "camera");
    assert!(final_state.local_enabled);
    assert_eq!(final_state.configuration.height, 720);
    assert!(handle.observed_resource_state(first).is_none());
    assert!(
        turn.resources
            .iter()
            .any(|(owner, state, closing)| *owner == second
                && matches!(state, ResourceState::Video(_))
                && !closing)
    );

    let (result, turn) = actor.driver.resource(ResourceCommand::ObserveVideo {
        owner: second,
        observation: Default::default(),
    });
    result.unwrap();
    assert!(turn.resources.iter().all(|(owner, _, _)| *owner != first));
}

#[test]
fn owned_data_mailbox_pressure_projects_the_same_error_as_admission() {
    use super::super::{Actor, channel::mpsc};

    let mut actor = Actor::new(config(), TestHost).unwrap();
    let (sender, _receiver) = mpsc::channel(2);
    let handle = actor.handle(sender);
    let ResourceResult::Owned { owner } = handle
        .resource_now(ResourceCommand::DeclareDataPublication {
            capture_clock: None,
            record_dd: false,
            spec: TrackSpec::Data {
                track_id: "chat".into(),
                delivery: DataDelivery::Reliable,
            },
        })
        .unwrap()
    else {
        panic!("expected data publication");
    };
    handle
        .observe_resource(owner, ResourceKind::DataPublication)
        .unwrap();
    handle.join("room".into()).unwrap();
    let _pending = handle.send_owned_data(owner, vec![0], None).unwrap();
    let info = handle.send_owned_data(owner, vec![1], None).unwrap_err();
    assert_eq!(info.code, agent_core::ffi::ErrorCode::CapacityExceeded);
    let turn = actor.driver.finish_turn(None);
    let [(_, ResourceState::DataPublication(state), false)] = turn.resources.as_slice() else {
        panic!("expected the current owner projection");
    };
    assert_eq!(state.send_error.as_ref(), Some(&info));
    assert!(state.error.is_none() && state.execution_error.is_none());
}

#[test]
fn queued_owned_data_send_cannot_outlive_its_owner_or_join() {
    use super::super::{Actor, DataSendError, Input, channel::mpsc};
    use agent_core::ffi::{ErrorCode, ErrorInfo};

    for released in [false, true] {
        let mut actor = Actor::new(config(), TestHost).unwrap();
        let (sender, receiver) = mpsc::channel(4);
        let handle = actor.handle(sender);
        let ResourceResult::Owned { owner } = handle
            .resource_now(ResourceCommand::DeclareDataPublication {
                capture_clock: None,
                record_dd: false,
                spec: TrackSpec::Data {
                    track_id: "chat".into(),
                    delivery: DataDelivery::Reliable,
                },
            })
            .unwrap()
        else {
            panic!("expected data publication");
        };
        let mut pending = handle.send_owned_data(owner, vec![0, 255], None).unwrap();
        if released {
            handle
                .resource_now(ResourceCommand::Release { owner })
                .unwrap();
        } else {
            actor.turn(Input::Command(agent_core::AgentCommand::Join(
                "other-room".into(),
            )));
        }
        while let Some(message) = receiver.try_recv() {
            actor.process(message);
        }
        let Some(Err(DataSendError::Admission(error))) = pending.try_recv().unwrap() else {
            panic!("queued payload must be fenced before admission");
        };
        assert_eq!(
            ErrorInfo::from(&error).code,
            if released {
                ErrorCode::Closed
            } else {
                ErrorCode::NotReady
            }
        );
    }
}
