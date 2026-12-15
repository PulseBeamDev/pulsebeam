use agent_core::observer::ResourceObservers;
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
        ResourceCommand::DeclareDataPublication { spec: data.clone() },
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

    let mut observers = ResourceObservers::default();
    let state = observers.video(&agent, video).unwrap().state();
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
    let other = observers.video(&agent, other_video).unwrap().state();
    assert!(!other.local_enabled);
    let state = observers.audio(&agent, audio).unwrap().state();
    assert_eq!(
        (
            state.selector.room.as_str(),
            state.selector.participant_id.as_str(),
            state.selector.track_id.as_str()
        ),
        ("room", "alice", "microphone")
    );
    assert!(!state.closed);
    let state = observers
        .data_publication(&agent, publication)
        .unwrap()
        .state();
    assert_eq!(state.track_id, "chat");
    assert_eq!(state.delivery, agent_core::ffi::DataDelivery::Reliable);
    assert!(!state.closed);
    let state = observers
        .data_subscription(&agent, subscription)
        .unwrap()
        .state();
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
    assert!(observers.video(&agent, audio).is_err());
    assert!(observers.audio(&agent, video).is_err());
    assert!(observers.data_publication(&agent, subscription).is_err());
    assert!(observers.data_subscription(&agent, publication).is_err());
}

struct TestHost;

impl super::Host for TestHost {
    fn monotonic_time(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }

    fn publish_agent_state(&self, _: u64, _: agent_core::ffi::AgentState) {}
    fn publish_turn(&self, _: &super::Turn) {}
    fn execute_effect(&self, _: agent_core::Effect) {}
    fn host_failed(&self, _: &agent_core::Failure) {}
    fn shutdown(&self) {}
}

#[test]
fn driver_release_projects_final_state_and_retires_only_that_owner() {
    use super::{Actor, channel::mpsc};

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
    let video = handle
        .observe_resource(first, ResourceObservers::video)
        .unwrap();
    let sibling = handle
        .observe_resource(second, ResourceObservers::video)
        .unwrap();
    let second_handle = handle
        .observe_resource(first, ResourceObservers::video)
        .unwrap();

    let (result, turn) = actor.driver.resource(ResourceCommand::ObserveVideo {
        owner: first,
        observation: agent_core::VideoObservation {
            visible: true,
            height: 720,
            ..Default::default()
        },
    });
    result.unwrap();
    actor.publish_turn(turn);
    let before = video.state();
    assert!(!before.closed);
    assert!(before.local_enabled);
    assert_eq!(before.configuration.height, 720);

    let (result, turn) = actor
        .driver
        .resource(ResourceCommand::Release { owner: first });
    result.unwrap();
    assert_eq!(turn.resources.len(), 1, "release must emit one final state");
    actor.publish_turn(turn);
    let final_state = video.state();
    assert!(final_state.closed);
    assert_eq!(second_handle.state(), final_state);
    assert_eq!(final_state.selector.track_id, "camera");
    assert!(final_state.local_enabled);
    assert_eq!(final_state.configuration.height, 720);
    assert!(
        handle
            .observe_resource(first, ResourceObservers::video)
            .is_err()
    );
    assert!(!sibling.state().closed);

    let (result, turn) = actor.driver.resource(ResourceCommand::ObserveVideo {
        owner: second,
        observation: Default::default(),
    });
    result.unwrap();
    actor.publish_turn(turn);
    assert_eq!(video.state(), final_state);
    assert!(!sibling.state().closed);
}

#[test]
fn owned_data_mailbox_pressure_projects_the_same_error_as_admission() {
    use super::{Actor, channel::mpsc};

    let mut actor = Actor::new(config(), TestHost).unwrap();
    let (sender, _receiver) = mpsc::channel(2);
    let handle = actor.handle(sender);
    let ResourceResult::Owned { owner } = handle
        .resource_now(ResourceCommand::DeclareDataPublication {
            spec: TrackSpec::Data {
                track_id: "chat".into(),
                delivery: DataDelivery::Reliable,
            },
        })
        .unwrap()
    else {
        panic!("expected data publication");
    };
    let observer = handle
        .observe_resource(owner, ResourceObservers::data_publication)
        .unwrap();
    handle.join("room".into()).unwrap();
    let _pending = handle.send_owned_data(owner, vec![0]).unwrap();
    let info = handle.send_owned_data(owner, vec![1]).unwrap_err();
    assert_eq!(info.code, agent_core::ffi::ErrorCode::CapacityExceeded);
    let turn = actor.driver.finish_turn(None);
    actor.publish_turn(turn);
    let state = observer.state();
    assert!(!state.closed);
    assert_eq!(state.send_error.as_ref(), Some(&info));
    assert!(state.error.is_none() && state.execution_error.is_none());
}

#[test]
fn queued_owned_data_send_cannot_outlive_its_owner_or_join() {
    use super::{Actor, DataSendError, Input, channel::mpsc};
    use agent_core::ffi::{ErrorCode, ErrorInfo};

    for released in [false, true] {
        let mut actor = Actor::new(config(), TestHost).unwrap();
        let (sender, receiver) = mpsc::channel(4);
        let handle = actor.handle(sender);
        let ResourceResult::Owned { owner } = handle
            .resource_now(ResourceCommand::DeclareDataPublication {
                spec: TrackSpec::Data {
                    track_id: "chat".into(),
                    delivery: DataDelivery::Reliable,
                },
            })
            .unwrap()
        else {
            panic!("expected data publication");
        };
        let mut pending = handle.send_owned_data(owner, vec![0, 255]).unwrap();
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
