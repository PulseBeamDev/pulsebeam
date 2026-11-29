mod replay_window;

use replay_window::ReplayWindow;

#[kani::proof]
fn replay_boundary_vectors() {
    const TOP: u64 = u64::MAX;
    const EDGE: u64 = 1 << 63;
    let case: u8 = kani::any();
    let (highest, bitmap, counter, accepted, next_highest, next_bitmap) = match case {
        0 => (0, 1, 0, false, 0, 1),
        1 => (0, 1, 1, true, 1, 3),
        2 => (0, 1, 63, true, 63, EDGE | 1),
        3 => (0, TOP, 64, true, 64, 1),
        4 => (0, TOP, TOP, true, TOP, 1),
        5 => (TOP, 1, TOP - 1, true, TOP, 3),
        6 => (TOP, 1, TOP - 63, true, TOP, EDGE | 1),
        7 => (TOP, EDGE | 1, TOP - 63, false, TOP, EDGE | 1),
        8 => (TOP, 1, TOP - 64, false, TOP, 1),
        9 => (TOP - 63, 3, TOP, true, TOP, EDGE | 1),
        10 => (TOP - 64, TOP, TOP, true, TOP, 1),
        11 => (TOP, TOP, 0, false, TOP, TOP),
        _ => return,
    };
    let mut window = ReplayWindow { highest, bitmap };
    let actual = window.accept(counter);
    kani::cover!(case == 6, "distance 63 empty bit exercised");
    kani::cover!(case == 7, "distance 63 set bit exercised");
    kani::cover!(case == 8, "distance 64 exercised");
    kani::cover!(case == 2, "advance by 63 exercised");
    kani::cover!(case == 3, "advance by 64 exercised");
    assert!(
        (actual, window.highest, window.bitmap) == (accepted, next_highest, next_bitmap),
        "boundary vector matches decision and exact next state"
    );
}
