use super::*;

fn activity(binding: u64) -> Fact {
    Fact::Resource(ResourceObservation::Activity {
        binding,
        active: false,
    })
}

#[test]
fn pressure_and_terminal_failure_are_counted_once_with_bounded_labels() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    metrics::with_local_recorder(&recorder, || {
        let (sender, mut ready) = mailbox::bounded(NonZeroUsize::MIN);
        let connection = ConnectionId::new();
        let (mut controller, mut endpoint) = pair(
            connection,
            sender,
            AuthorizationExpiry::from_unix_seconds(i64::MAX as u64),
        );
        let mut model = super::super::NativeSession::new(
            super::super::fixture::STORAGE,
            std::num::NonZeroU64::MIN,
            std::num::NonZeroUsize::MIN,
            pulsebeam_proto::native::ResourceCarrier::Web,
        );
        for _ in 0..COMMANDS {
            assert!(
                controller
                    .command(model.retirement_command(1).unwrap())
                    .is_ok()
            );
        }
        assert!(controller.schedule());
        assert_eq!(ready.try_recv().unwrap(), connection);
        let retained = controller
            .command(model.retirement_command(1).unwrap())
            .unwrap_err();
        // Capacity became available while the current wake was coalesced.
        assert!(endpoint.command().is_some());
        assert!(controller.rearm_for(false));
        assert!(controller.command(retained).is_ok());
        assert!(matches!(
            ready.try_recv(),
            Err(mailbox::TryRecvError::Empty)
        ));
        assert!(endpoint.command().is_some());
        assert_eq!(ready.try_recv().unwrap(), connection);
        for _ in 0..FACTS {
            assert!(endpoint.fact(activity(1)));
        }
        assert!(!endpoint.fact(activity(2)));
        assert!(!endpoint.fact(activity(3)));
    });
    let report = recorder.handle().render();
    let mut samples = report
        .lines()
        .filter(|s| !s.starts_with('#') && !s.is_empty())
        .collect::<Vec<_>>();
    samples.sort_unstable();
    assert_eq!(
        samples,
        [
            r#"native_signaling_handoff_failure{lane="fact"} 1"#,
            r#"native_signaling_handoff_pressure{lane="command"} 1"#
        ]
    );
}

#[test]
fn datagram_pressure_preserves_independent_execution_and_connection_local_failure() {
    let (ready, mut notices) = mailbox::bounded(const { NonZeroUsize::new(2).unwrap() });
    let connection = ConnectionId::new();
    let (mut controller, mut endpoint) = pair(
        connection,
        ready.clone(),
        AuthorizationExpiry::from_unix_seconds(i64::MAX as u64),
    );
    let (mut wakes, wake) = pulsebeam_runtime::rt::EndpointWake::pair();
    endpoint.bind_wake(&wake);
    let packet =
        |index| [u8::try_from(index).unwrap(); pulsebeam_proto::state::datagram::MAX_CONTROL_BYTES];
    for index in 0..INPUT_FRAMES {
        assert_eq!(endpoint.input_datagram(&packet(index)), InputStatus::Queued);
    }
    assert_eq!(endpoint.input_datagram(&[255]), InputStatus::Dropped);
    assert!(controller.output_datagram(vec![1]));
    assert!(wakes.take());
    assert!(!controller.output_datagram(vec![2]));
    assert!(!wakes.take());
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
    let mut model = super::super::NativeSession::new(
        super::super::fixture::STORAGE,
        std::num::NonZeroU64::MIN,
        std::num::NonZeroUsize::MIN,
        pulsebeam_proto::native::ResourceCarrier::Web,
    );
    assert!(
        controller
            .command(model.retirement_command(1).unwrap())
            .is_ok()
    );
    assert!(wakes.take());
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
    let (mut independent, peer) = pair(
        other,
        ready,
        AuthorizationExpiry::from_unix_seconds(i64::MAX as u64),
    );
    assert_eq!(peer.input_datagram(&[42]), InputStatus::Queued);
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
