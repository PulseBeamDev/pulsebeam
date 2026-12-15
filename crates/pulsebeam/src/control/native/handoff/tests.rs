use super::*;

fn activity(binding: u64) -> Fact {
    Fact::Resource(ResourceObservation::Activity {
        binding,
        active: false,
    })
}

#[test]
fn pressure_and_terminal_failure_are_counted_once_with_bounded_labels() {
    let recorder = crate::shard::recorder::ShardRecorder::new();
    metrics::with_local_recorder(&recorder, || {
        let (sender, _ready) = mailbox::bounded(NonZeroUsize::MIN);
        let (controller, endpoint) = pair(ConnectionId::new(), sender);
        let mut model = super::super::NativeSession::default();
        for _ in 0..COMMANDS {
            assert!(
                controller
                    .command(model.retirement_command(1).unwrap())
                    .is_ok()
            );
        }
        assert!(
            controller
                .command(model.retirement_command(1).unwrap())
                .is_err()
        );
        for _ in 0..FACTS {
            assert!(endpoint.fact(activity(1)));
        }
        assert!(!endpoint.fact(activity(2)));
        assert!(!endpoint.fact(activity(3)));
    });
    let report = recorder.snapshot(crate::id::ShardId::new(0));
    let schema = report.schema.unwrap();
    let value = |name: &str, lane: &str| {
        schema
            .counters
            .iter()
            .zip(&report.counters)
            .find_map(|(series, value)| {
                (series.name == name && series.labels == [("lane".to_owned(), lane.to_owned())])
                    .then_some(*value)
            })
    };
    assert_eq!(
        value("native_signaling_handoff_pressure", "command"),
        Some(1)
    );
    assert_eq!(value("native_signaling_handoff_failure", "fact"), Some(1));
    assert_eq!(schema.counters.len(), 2);
}

#[test]
fn datagram_pressure_preserves_independent_execution_and_connection_local_failure() {
    let (ready, mut notices) = mailbox::bounded(const { NonZeroUsize::new(2).unwrap() });
    let connection = ConnectionId::new();
    let (mut controller, mut endpoint) = pair(connection, ready.clone());
    let mut wakes = pulsebeam_runtime::rt::EndpointWakes::new(NonZeroUsize::MIN);
    endpoint.bind_wake(&wakes.register(connection).unwrap());
    let packet =
        |index| [u8::try_from(index).unwrap(); pulsebeam_proto::state::datagram::MAX_CONTROL_BYTES];
    for index in 0..INPUT_FRAMES {
        assert!(endpoint.input_datagram(&packet(index)));
    }
    assert!(endpoint.input_datagram(&[255]));
    assert!(controller.output_datagram(vec![1]));
    assert_eq!(wakes.try_next(), Some(connection));
    assert!(!controller.output_datagram(vec![2]));
    assert_eq!(wakes.try_next(), None);
    assert!(!controller.failed());
    assert!(endpoint.fact(activity(1)));
    assert_eq!(notices.try_recv().unwrap(), connection);
    assert!(matches!(
        notices.try_recv(),
        Err(mailbox::TryRecvError::Empty)
    ));
    assert!(matches!(
        controller.fact(),
        Some(Fact::Resource(ResourceObservation::Activity {
            binding: 1,
            active: false
        }))
    ));
    assert!(controller.rearm_for(false));
    assert!(matches!(
        notices.try_recv(),
        Err(mailbox::TryRecvError::Empty)
    ));
    let mut model = super::super::NativeSession::default();
    assert!(
        controller
            .command(model.retirement_command(1).unwrap())
            .is_ok()
    );
    assert_eq!(wakes.try_next(), Some(connection));
    assert!(endpoint.command().is_some());
    assert_eq!(notices.try_recv().unwrap(), connection);
    assert!(controller.rearm_for(false));
    assert!(matches!(
        notices.try_recv(),
        Err(mailbox::TryRecvError::Empty)
    ));
    assert!(controller.rearm());
    assert_eq!(notices.try_recv().unwrap(), connection);
    for index in 0..INPUT_FRAMES {
        assert_eq!(controller.datagram().unwrap(), packet(index));
    }
    assert!(controller.datagram().is_none());
    assert!(controller.rearm());
    assert!(matches!(
        notices.try_recv(),
        Err(mailbox::TryRecvError::Empty)
    ));

    assert_eq!(endpoint.output_datagram().unwrap(), [1]);
    assert!(endpoint.output_datagram().is_none());
    assert!(controller.output_datagram(vec![2]));
    assert_eq!(endpoint.output_datagram().unwrap(), [2]);

    for index in 0..FACTS {
        assert!(endpoint.fact(activity(index as u64)));
    }
    assert!(!endpoint.fact(activity(u64::MAX)));
    assert!(controller.failed() && endpoint.failed());
    let other = ConnectionId::new();
    let (mut independent, peer) = pair(other, ready);
    assert!(peer.input_datagram(&[42]));
    assert!(!independent.failed());
    assert_eq!(notices.try_recv().unwrap(), connection);
    assert_eq!(notices.try_recv().unwrap(), other);
    assert_eq!(independent.datagram().unwrap(), [42]);
    assert!(independent.rearm());
    for index in 0..FACTS {
        assert!(
            matches!(controller.fact(),Some(Fact::Resource(ResourceObservation::Activity{binding,..})) if binding==index as u64)
        );
    }
    assert!(!controller.rearm());
}
