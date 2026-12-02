use pulsebeam_fabric::media::MediaGaps;
use pulsebeam_runtime::time::{Duration, Instant};

const REORDER_GRACE: Duration = Duration::from_millis(25);
const MAX_REPAIR_LIFETIME: Duration = Duration::from_secs(2);

#[test]
fn media_gap_hint_tolerates_reordering_and_other_branches_without_reopening() {
    let now = Instant::now();
    let mut gaps = MediaGaps::default();
    assert_eq!(
        gaps.observe(0x18000, None, now, MAX_REPAIR_LIFETIME, |_| false),
        None
    );
    assert_eq!(
        gaps.observe(0x18004, None, now, MAX_REPAIR_LIFETIME, |_| false),
        None
    );
    assert_eq!(
        gaps.observe(0x18001, None, now, MAX_REPAIR_LIFETIME, |_| false),
        None
    );
    assert_eq!(
        gaps.observe(
            0x18005,
            None,
            now + REORDER_GRACE,
            MAX_REPAIR_LIFETIME,
            |position| position == 0x18002
        ),
        Some((0x18003, now + MAX_REPAIR_LIFETIME))
    );
    assert_eq!(
        gaps.observe(
            0x18006,
            None,
            now + REORDER_GRACE,
            MAX_REPAIR_LIFETIME,
            |_| false
        ),
        None
    );
    assert_eq!(
        gaps.observe(
            0x1ffff,
            None,
            now + REORDER_GRACE,
            MAX_REPAIR_LIFETIME,
            |_| false
        ),
        None
    );
    assert_eq!(
        gaps.observe(
            0x1ffff,
            None,
            now + Duration::from_secs(1),
            MAX_REPAIR_LIFETIME,
            |_| false
        ),
        None
    );
}

#[test]
fn only_actual_holes_are_requested_after_an_omission_run() {
    let now = Instant::now();
    let mut gaps = MediaGaps::default();
    assert_eq!(
        gaps.observe(100, None, now, MAX_REPAIR_LIFETIME, |_| false),
        None
    );
    assert_eq!(
        gaps.observe(104, None, now, MAX_REPAIR_LIFETIME, |_| false),
        None
    );
    assert_eq!(
        gaps.observe(103, Some(102..103), now, MAX_REPAIR_LIFETIME, |_| false),
        None
    );
    assert_eq!(
        gaps.observe(
            108,
            Some(106..108),
            now + REORDER_GRACE,
            MAX_REPAIR_LIFETIME,
            |_| false
        ),
        Some((101, now + MAX_REPAIR_LIFETIME))
    );
    assert_eq!(
        gaps.observe(
            109,
            None,
            now + REORDER_GRACE * 2,
            MAX_REPAIR_LIFETIME,
            |_| false
        ),
        Some((105, now + REORDER_GRACE + MAX_REPAIR_LIFETIME))
    );
    assert_eq!(
        gaps.observe(
            110,
            None,
            now + REORDER_GRACE * 2,
            MAX_REPAIR_LIFETIME,
            |_| false
        ),
        None
    );
}
