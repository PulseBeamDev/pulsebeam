use crate::{Error, domain::*, time::*};

mod adversarial;
mod exact_arithmetic_qa;
mod lifecycle;

pub(super) const CONFIG: Config = Config {
    track_capacity: 2,
    nominal_delay_ns: 20_000_000,
    max_past_ns: 5_000_000_000,
    max_future_ns: 100_000_000,
    observation_max_age_ns: 1_000_000_000,
    max_drift_ppm: 1_000,
    reorder_ns: 3_000_000_000,
    history_capacity: 16,
    slew_ppm: 10_000,
    max_phase_error_ns: 150_000_000,
};

fn at(ns: u64) -> MonotonicTime {
    MonotonicTime::from_nanos(ns)
}

fn domain(id: u64) -> ClockDomain {
    ClockDomain::new(
        CONFIG,
        Binding {
            domain: DomainId(id),
            generation: Generation(7),
        },
        LocalOrigin {
            at: at(0),
            global: GlobalInstant::from_nanos(100_000_000_000),
        },
    )
    .unwrap()
}

fn sample(binding: RtpBinding, tick: i128) -> RtpSample {
    RtpSample { binding, tick }
}

fn sr(sample: RtpSample, ns: i64, received_at: u64) -> SenderReport {
    SenderReport {
        sample,
        source: SourceTime::from_nanos(ns),
        uncertainty_ns: 0,
        received_at: at(received_at),
    }
}

#[test]
fn passive_start_is_read_only_and_has_no_source_alignment_claim() {
    let mut clock = domain(6);
    let audio = clock.bind_track(0, ClockRate::OPUS).unwrap();
    let video = clock.bind_track(1, ClockRate::VIDEO).unwrap();
    let receipt = at(100_000_000);
    let first = sample(audio, 4_294_967_280);
    assert_eq!(clock.project_rtp(first, receipt), Err(Error::Unresolved));
    clock.bootstrap_track(first, receipt, receipt).unwrap();
    clock
        .bootstrap_track(sample(video, 900), at(115_000_000), at(115_000_000))
        .unwrap();
    let latest = sample(audio, 4_294_969_680);
    let later = at(170_000_000);
    let forward = clock.project_rtp(latest, later).unwrap();
    let reorder = clock.project_rtp(first, later).unwrap();
    assert_eq!(forward.global.as_nanos(), 100_130_000_000);
    assert_eq!(reorder.global.as_nanos(), 100_080_000_000);
    assert_eq!(forward, clock.project_rtp(latest, at(180_000_000)).unwrap());
    assert_eq!(reorder.provenance, Provenance::ArrivalEstimate);
    assert_eq!(reorder.source, None);
    assert_eq!(
        crate::deadline::Timing::from(reorder).absolute_uncertainty_ns,
        None
    );
    assert_eq!(
        clock.project_rtp(sample(video, 900), later).unwrap().source,
        None
    );
    assert_eq!(clock.bind_track(0, ClockRate::OPUS), Err(Error::Invalid));
    assert_eq!(
        clock.bind_track(2, ClockRate::OPUS),
        Err(Error::OutOfWindow)
    );
}

#[test]
fn reports_establish_relative_timing_without_global_authority() {
    let mut clock = domain(1);
    let audio = clock.bind_track(0, ClockRate::OPUS).unwrap();
    let video = clock.bind_track(1, ClockRate::VIDEO).unwrap();
    let a1 = sr(sample(audio, 0), 10_000_000_000, 1_000_000_000);
    let v1 = sr(sample(video, 9_000), 9_900_000_000, 1_015_000_000);
    clock
        .observe_sender_report(a1, a1.sample.tick, a1.received_at)
        .unwrap();
    clock
        .observe_sender_report(v1, v1.sample.tick, v1.received_at)
        .unwrap();
    let a2 = sr(sample(audio, 48_000), 11_000_500_000, 2_000_000_000);
    clock
        .observe_sender_report(a2, a1.sample.tick, a2.received_at)
        .unwrap();
    let now = at(2_100_000_000);
    let a0 = clock.project_rtp(a1.sample, now).unwrap();
    let v0 = clock.project_rtp(sample(video, 18_000), now).unwrap();
    assert_eq!(a0.source, Some(SourceTime::from_nanos(10_000_000_000)));
    assert_eq!(a0.source, v0.source);
    assert_eq!(a0.global, v0.global);
    assert_eq!(a0.quality, Quality::Acquiring);
    assert_eq!(
        crate::deadline::Timing::from(a0).absolute_uncertainty_ns,
        None
    );
    assert_eq!(
        clock.project_rtp(a2.sample, now).unwrap().source,
        Some(a2.source)
    );
    let bad = sr(sample(audio, 96_000), 20_000_000_000, 3_000_000_000);
    assert_eq!(
        clock.observe_sender_report(bad, a2.sample.tick, bad.received_at),
        Err(Error::OutOfWindow)
    );
    assert_eq!(
        clock.project_rtp(a2.sample, now).unwrap().source,
        Some(a2.source)
    );

    let mut other = domain(2);
    let other_audio = other.bind_track(0, ClockRate::OPUS).unwrap();
    assert_eq!(
        other.observe_sender_report(a1, a1.sample.tick, a1.received_at),
        Err(Error::WrongBinding)
    );
    let unrelated = sr(sample(other_audio, 0), 10_000_000_000, 1_050_000_000);
    other
        .observe_sender_report(unrelated, unrelated.sample.tick, unrelated.received_at)
        .unwrap();
    assert_ne!(
        other.project_rtp(unrelated.sample, now).unwrap().global,
        a0.global
    );
    assert_eq!(
        clock.project_rtp(unrelated.sample, now),
        Err(Error::WrongBinding)
    );
}
