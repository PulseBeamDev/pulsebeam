use super::*;

#[test]
fn extreme_report_tick_cannot_replace_a_working_track_model() {
    let mut clock = domain(54);
    let track = clock.bind_track(0, ClockRate::OPUS).unwrap();
    let first = sr(sample(track, 0), 1_000_000_000, 1_000_000_000);
    clock
        .observe_sender_report(first, first.sample.tick, first.received_at)
        .unwrap();
    let now = at(1_400_000_000);
    let before = clock.project_rtp(first.sample, now).unwrap();
    for tick in [i128::MIN, i128::MAX] {
        let extreme = sr(sample(track, tick), 1_200_000_000, 1_200_000_000);
        assert!(clock.observe_sender_report(extreme, 0, now).is_err());
        assert!(clock.project_rtp(extreme.sample, now).is_err());
        assert_eq!(clock.project_rtp(first.sample, now).unwrap(), before);
    }
    let valid = sr(sample(track, 9_600), 1_200_000_000, 1_200_000_000);
    clock.observe_sender_report(valid, 0, now).unwrap();
    assert_eq!(
        clock.project_rtp(valid.sample, now).unwrap().source,
        Some(valid.source)
    );
}

#[test]
fn repeated_loss_fences_reordered_reference_restoration() {
    let mut clock = domain(53);
    let binding = clock.binding();
    clock
        .set_reference_state(binding, at(1_000_000_000), ReferenceState::Lost)
        .unwrap();
    clock
        .set_reference_state(binding, at(1_200_000_000), ReferenceState::Lost)
        .unwrap();
    assert_eq!(
        clock.set_reference_state(binding, at(1_100_000_000), ReferenceState::Usable),
        Err(Error::Stale),
        "an older restoration cannot override a later loss observation"
    );
    assert_eq!(
        clock.set_reference_state(binding, at(1_200_000_000), ReferenceState::Usable),
        Err(Error::Stale)
    );
    clock
        .set_reference_state(binding, at(1_300_000_000), ReferenceState::Usable)
        .unwrap();
}
