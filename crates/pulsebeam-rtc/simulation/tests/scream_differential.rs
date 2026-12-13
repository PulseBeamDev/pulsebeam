use std::time::Duration;

use pulsebeam_cc::{Config, Controller, EcnMark, EcnValidation, FeedbackSample, Observation};
use pulsebeam_webrtc_sys as sys;
use sys::{ReplayAction as Action, ReplayStep};

// The SDK logger ABI requires shared Send+Sync callbacks. Keep that test-only
// ownership and synchronization inside the native observation boundary.
#[allow(clippy::disallowed_types)]
mod native_log {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Events(Mutex<Vec<(sys::RtcEventKind, sys::RtcEventData)>>);
    impl sys::RtcEventLogger for Events {
        fn start(&self, _: sys::EventLogOutput, _: sys::EventLogOutputPeriod) -> bool {
            false
        }
        fn stop(&self) {}
        fn log(&self, event: sys::RtcEvent) {
            self.0.lock().unwrap().push((event.kind(), event.data()));
        }
    }

    #[derive(Default)]
    pub(super) struct Log(Arc<Events>);
    impl Log {
        pub(super) fn environment(&self, trials: &str) -> sys::Environment {
            let clock = sys::ManualClock::new(Duration::ZERO).unwrap();
            let queues = sys::TaskQueueFactory::cooperative(&clock).unwrap();
            sys::Environment::builder()
                .clock(&clock)
                .task_queue_factory(&queues)
                .field_trials(sys::FieldTrials::parse(trials).unwrap())
                .event_log(self.0.clone())
                .build()
                .unwrap()
        }

        pub(super) fn has_scream(&self) -> bool {
            self.0
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|(kind, _)| *kind == sys::RtcEventKind::BweUpdateScream)
        }

        pub(super) fn has_ce(&self) -> bool {
            self.0.0.lock().unwrap().iter().any(|(_, data)| {
                matches!(data,
                sys::RtcEventData::BweUpdateScream { l4s_marked_permille, .. }
                    if *l4s_marked_permille > 0)
            })
        }
    }
}

fn duration(ms: u32) -> Duration {
    Duration::from_millis(ms.into())
}

fn step(action: Action, at_ms: u32) -> ReplayStep {
    ReplayStep {
        action,
        at_ms,
        sent_ms: 0,
        arrival_ms: 0,
        ce: false,
        has_loss: false,
        lost_ms: 0,
    }
}
fn observe(epoch: u64, feedback: &[FeedbackSample], fresh: bool, hold: u32) -> Observation<'_> {
    Observation {
        path_epoch: Some(epoch),
        path_available: true,
        feedback,
        feedback_hold: duration(hold),
        fresh_network_feedback: fresh,
        bytes_in_flight: 0,
        paced_queue_bytes: 0,
        desired_media_rate: 1_000_000,
        ecn: EcnValidation {
            l4s: true,
            ..Default::default()
        },
    }
}

#[test]
fn actual_sdk_and_rust_replay() {
    let log = native_log::Log::default();
    let mut events = vec![step(Action::Available, 0), step(Action::Restart, 1)];
    // One new receipt per feedback, plus at most one first-time loss. Never
    // replay recovered or duplicate records: host ACK-edge normalization differs.
    // (send, arrival, feedback, CE, optional earlier lost send)
    let trace = [
        (10, 30, 40, false, None),
        (60, 90, 100, false, None),
        (110, 150, 160, true, None),
        (170, 195, 205, false, None),
        (220, 260, 270, true, None),
        (500, 520, 530, false, None),
        (600, 620, 630, false, Some(570)),
        (700, 720, 730, false, Some(670)),
        (800, 820, 830, false, Some(770)),
        (900, 920, 930, false, Some(870)),
        (1000, 1020, 1030, false, None),
        (1100, 1120, 1130, false, None),
        (1200, 1220, 1230, false, None),
        (1300, 1320, 1330, false, None),
        (1410, 1430, 1440, false, None),
    ];
    for (sent_ms, arrival_ms, at_ms, ce, lost) in trace {
        if sent_ms == 500 {
            events.push(step(Action::Timer, 400));
        }
        if sent_ms == 1410 {
            // Match native's no-restart route change, not its safe restart policy.
            events.push(step(Action::Route, 1400));
        }
        events.push(ReplayStep {
            action: Action::Feedback,
            at_ms,
            sent_ms,
            arrival_ms,
            ce,
            has_loss: lost.is_some(),
            lost_ms: lost.unwrap_or_default(),
        });
    }
    let environment = log.environment("WebRTC-Bwe-ScreamV2/mode:always/");
    let native = sys::replay_bwe(&environment, &events).unwrap();
    assert!(log.has_scream(), "SCReAM was not selected");
    let gcc_log = native_log::Log::default();
    let gcc_env = gcc_log.environment("WebRTC-Bwe-ScreamV2/mode:disabled/");
    sys::replay_bwe(&gcc_env, &events).unwrap();
    assert!(!gcc_log.has_scream(), "GCC control selected SCReAM");

    let mut rust = Controller::new(Config::default()).unwrap();
    let mut envelope = rust
        .update(Duration::ZERO, observe(1, &[], false, 10))
        .unwrap();
    let mut epoch = 1;
    let mut references = Vec::new();
    let mut rates = Vec::new();
    let mut reasons = Vec::new();
    let mut queues = Vec::new();
    let mut restarts = 0;
    assert_eq!(native.len(), events.len());
    for (i, (event, update)) in events.iter().zip(&native).enumerate() {
        let now = duration(event.at_ms);
        match event.action {
            Action::Available => {}
            Action::Restart | Action::Route => {
                if event.action == Action::Route {
                    assert!(envelope.target_media_payload_rate > 300_000);
                    assert_ne!(envelope.reference_window, 1_000);
                    restarts += 1;
                }
                epoch += 1;
                envelope = rust.update(now, observe(epoch, &[], false, 10)).unwrap();
            }
            Action::Timer => {
                envelope = rust.update(now, observe(epoch, &[], false, 10)).unwrap();
            }
            Action::Feedback => {
                let mut samples = Vec::new();
                let sends = event
                    .has_loss
                    .then_some((event.lost_ms, true))
                    .into_iter()
                    .chain([(event.sent_ms, false)]);
                for (index, (sent, lost)) in sends.enumerate() {
                    let sent_at = duration(sent);
                    let flight = index as u64 * 1200;
                    assert_eq!(
                        rust.ready(sent_at, flight, 1200),
                        pulsebeam_cc::Readiness::Ready,
                        "send {index} at step {i}"
                    );
                    rust.commit_send(sent_at, 1200, flight + 1200, false);
                    samples.push(FeedbackSample {
                        sent_at,
                        received_at: now,
                        transport_bytes: 1200,
                        received: !lost,
                        newly_acked: true,
                        lost,
                        recovered: false,
                        receiver_arrival_micros: (!lost)
                            .then_some(i64::from(event.arrival_ms) * 1000),
                        ecn: (!lost).then_some(if event.ce { EcnMark::Ce } else { EcnMark::Ect1 }),
                    });
                }
                let hold = event.at_ms - event.arrival_ms;
                envelope = rust
                    .update(now, observe(epoch, &samples, true, hold))
                    .unwrap();
                references.push(envelope.reference_window);
                rates.push(envelope.target_media_payload_rate);
                reasons.push(envelope.reason);
                queues.push(envelope.queue_delay);
            }
            _ => panic!("unexpected replay step {event:?}"),
        }
        assert_eq!(
            update.target_bps, envelope.target_media_payload_rate as i64,
            "target at step {i}: {event:?}, Rust {envelope:?}"
        );
        assert_eq!(
            update.flight_bytes, envelope.max_rtp_bytes_in_flight as i64,
            "window at step {i}: {event:?}"
        );
        let window = envelope.pacing_window.as_micros();
        assert_eq!(update.window_us, window as i64, "pacing window at step {i}");
        // Native pacer windows round to the nearest whole byte.
        let bytes = |bps: u64| ((u128::from(bps) * window + 4_000_000) / 8_000_000) as i64;
        assert_eq!(
            update.data_bytes,
            bytes(envelope.nominal_pacing_transport_rate),
            "pacing data at step {i}: {event:?}"
        );
        assert_eq!(
            update.pad_bytes,
            bytes(envelope.padding_transport_rate),
            "padding at step {i}"
        );
    }
    assert_eq!(restarts, 1);
    assert_ne!(envelope.reference_window, 1_000);
    assert_eq!(envelope.smoothed_rtt, duration(20));
    assert_eq!(envelope.queue_delay, Duration::ZERO);
    assert!(
        references.windows(2).any(|w| w[0] != w[1]),
        "reference window did not change: {references:?}"
    );
    assert!(
        rates.windows(2).any(|w| w[0] != w[1]),
        "target rate did not change: {rates:?}"
    );
    assert!(
        queues.windows(2).any(|w| w[0] < w[1]) && queues.windows(2).any(|w| w[0] > w[1]),
        "queue trend not exercised: {queues:?}"
    );
    assert!(
        reasons
            .iter()
            .filter(|&&r| r == pulsebeam_cc::ControllerReason::L4s)
            .count()
            >= 2,
        "CE reactions: {reasons:?}"
    );
    assert!(
        reasons.contains(&pulsebeam_cc::ControllerReason::Loss),
        "loss reaction: {reasons:?}"
    );
    assert!(log.has_ce(), "native CE signal absent");
}
