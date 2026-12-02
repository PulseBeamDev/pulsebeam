use pulsebeam_fabric::media::{
    expectation::{DataExpectation, HopExpectations, Path, PropagationOutcome, Step},
    repair::RepairFragment,
};
use pulsebeam_runtime::time::{Duration, Instant};

#[derive(Clone)]
struct Route(Instant, u8);

impl Path for Route {
    fn matches(&self, other: &Self) -> bool {
        self.1 == other.1
    }
    fn deadline(&self) -> Instant {
        self.0
    }
}

#[test]
fn replay_does_not_add_or_confirm_a_replacement_hop() {
    let now = Instant::now();
    let expires = now + Duration::from_secs(1);
    let original = Route(expires, 1);
    let replacement = Route(expires, 2);
    let data = DataExpectation {
        unit_seq: 12,
        fragment_count: 2,
    };
    let fragment = RepairFragment {
        unit_seq: data.unit_seq,
        index: 1,
    };
    let mut publisher = HopExpectations::default();
    assert!(publisher.seed(now, (), data, expires, std::iter::once(&original)));
    assert!(!publisher.observe(now, &original, data, PropagationOutcome::Confirmed));
    assert!(publisher.seed(now, (), data, expires, std::iter::once(&replacement)));
    assert!(
        matches!(publisher.tick(now, |_| true), Some(Step::Send(notice)) if notice.route.matches(&original))
    );
    assert!(!publisher.observe(now, &replacement, data, PropagationOutcome::Confirmed));
    assert!(publisher.observe(now, &original, data, PropagationOutcome::Confirmed));
    assert_eq!(
        publisher.confirmed_window(&original, fragment, now),
        Some((expires, 2))
    );
    assert_eq!(
        publisher.confirmed_window(&replacement, fragment, now),
        None
    );
    assert!(publisher.deadline().is_none());
}
