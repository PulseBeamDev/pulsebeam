use pulsebeam_webrtc_sys::{Environment, FieldTrials};
#[test]
fn native_parser_preserves_open_values() {
    assert!(FieldTrials::parse("").is_ok());
    for invalid in [
        "A/Enabled",
        "/Enabled/",
        "A//",
        "A/Enabled/A/Disabled/",
        "A/Enabled//",
    ] {
        assert!(FieldTrials::parse(invalid).is_err());
    }
    let trials = FieldTrials::parse(
        "Unregistered-Open-Token/Enabled100kbps/Unregistered-Open-Token/Enabled100kbps/",
    )
    .unwrap();
    assert!(trials.is_enabled("Unregistered-Open-Token"));
    assert_eq!(trials.lookup("missing"), "");
    let receiver = trials.with_h264_parameter_sets();
    assert!(receiver.is_enabled("WebRTC-SpsPpsIdrIsH264Keyframe"));
    assert!(receiver.clone().is_enabled("Unregistered-Open-Token"));
}

#[test]
fn native_view_outlives_environment_and_is_concurrently_readable() {
    let trials =
        FieldTrials::parse("Open/EnabledWithParameters/Off/DisabledWithParameters/").unwrap();
    let environment = Environment::builder().field_trials(trials).build().unwrap();
    let snapshot = environment.field_trials();
    let copy = snapshot.clone();
    drop(environment);
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let copy = copy.clone();
            std::thread::spawn(move || {
                for _ in 0..100 {
                    assert_eq!(copy.lookup("Open"), "EnabledWithParameters");
                    assert!(copy.is_enabled("Open"));
                    assert_eq!(copy.lookup("Off"), "DisabledWithParameters");
                    assert_eq!(copy.lookup("missing"), "");
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert!(snapshot.is_enabled("Open"));
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<FieldTrials>();
}

#[test]
fn actor_field_trials_survive_migration_and_snapshot_retirement() {
    use pulsebeam_webrtc_sys::{PeerErrorKind, Session, SessionConfig};
    let session = Session::builder(SessionConfig::default())
        .field_trials(FieldTrials::parse("Actor-Open/EnabledOwned/").unwrap())
        .build()
        .unwrap();
    let mut session = std::thread::spawn(move || {
        assert!(session.field_trials().unwrap().is_enabled("Actor-Open"));
        session
    })
    .join()
    .unwrap();
    let snapshot = session.field_trials().unwrap();
    session.shutdown().unwrap();
    assert_eq!(
        session.field_trials().err().unwrap().kind,
        PeerErrorKind::Closed
    );
    drop(session);
    std::thread::spawn(move || assert_eq!(snapshot.lookup("Actor-Open"), "EnabledOwned"))
        .join()
        .unwrap();
}
