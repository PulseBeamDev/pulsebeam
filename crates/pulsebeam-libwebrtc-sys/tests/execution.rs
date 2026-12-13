use pulsebeam_webrtc_sys::{
    BuildEnvironmentError, ControlledPeerDriver, Environment, MAX_CONTROLLED_TIME, ManualClock,
    TaskQueueFactory,
};
use std::time::Duration;

#[test]
fn mismatched_clock_fails_without_consuming_dependencies() {
    let first = ManualClock::new(Duration::ZERO).unwrap();
    let second = ManualClock::new(Duration::ZERO).unwrap();
    let factory = TaskQueueFactory::cooperative(&first).unwrap();
    assert!(
        Environment::builder()
            .clock(&second)
            .task_queue_factory(&factory)
            .build()
            .is_err()
    );

    let environment = Environment::builder()
        .task_queue_factory(&factory)
        .build()
        .unwrap();
    first.advance(Duration::from_millis(2)).unwrap();
    assert_eq!(environment.now(), Duration::from_millis(2));
}

#[test]
fn shared_clock_rejects_foreign_queue_creators_without_stalling_driver() {
    let clock = ManualClock::new(Duration::ZERO).unwrap();
    let factory = TaskQueueFactory::cooperative(&clock).unwrap();
    let driver = ControlledPeerDriver::new(&clock, 731).unwrap();
    let other_factory = factory.clone();
    let other_clock = clock.clone();
    std::thread::spawn(move || {
        assert!(matches!(
            Environment::builder()
                .task_queue_factory(&other_factory)
                .build(),
            Err(BuildEnvironmentError::WrongThread)
        ));
        assert!(matches!(
            TaskQueueFactory::cooperative(&other_clock),
            Err(BuildEnvironmentError::NativeConstructionFailed)
        ));
    })
    .join()
    .unwrap();
    assert_eq!(driver.pump(1).dispatched, 0);
    assert_eq!(driver.next_deadline(), None);
    drop(factory);
    drop(driver);

    // A pre-existing foreign factory must also reject driver acquisition,
    // without taking global hooks. Once it is gone, acquisition works again.
    let other_clock = clock.clone();
    let foreign = std::thread::spawn(move || TaskQueueFactory::cooperative(&other_clock).unwrap())
        .join()
        .unwrap();
    assert!(ControlledPeerDriver::new(&clock, 732).is_err());
    drop(foreign);
    let driver = ControlledPeerDriver::new(&clock, 733).unwrap();
    assert_eq!(driver.pump(1).dispatched, 0);
}

#[test]
fn clock_range_rejects_before_mutation() {
    assert!(matches!(
        ManualClock::new(MAX_CONTROLLED_TIME + Duration::from_micros(1)),
        Err(BuildEnvironmentError::TimestampOutOfRange)
    ));
    let clock = ManualClock::new(MAX_CONTROLLED_TIME).unwrap();
    assert_eq!(
        clock.advance(Duration::from_micros(1)),
        Err(BuildEnvironmentError::TimestampOutOfRange)
    );
    assert_eq!(clock.now(), MAX_CONTROLLED_TIME);
}
