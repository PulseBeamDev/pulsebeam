spec fn marked(bits: u64, distance: u64) -> bool {
    bits & (1u64 << distance) != 0
}

spec fn machine_step(h: u64, bits: u64, index: u64, next: u64, next_bits: u64, ok: bool) -> bool {
    if index > h {
        let shift = (index as int - h as int) as u64;
        ok && next == index && next_bits == (if shift >= 64 { 1 } else { (bits << shift) | 1 })
    } else {
        let distance = (h as int - index as int) as u64;
        next == h
            && ok == (distance < 64 && !marked(bits, distance))
            && next_bits == (if ok { bits | (1u64 << distance) } else { bits })
    }
}

// The abstract state keeps the entire admitted history. Aging is an arithmetic
// condition on counters, not a shift or deletion in the abstract model.
spec fn permits(h: u64, seen: Set<int>, index: u64) -> bool {
    (h as int - index as int) < 64 && !seen.contains(index as int)
}

spec fn represents(h: u64, bits: u64, seen: Set<int>) -> bool {
    seen.contains(h as int)
    && (forall|x: int| #[trigger] seen.contains(x) ==> 0 <= x <= h as int)
    && (forall|d: u64| d < 64 ==> #[trigger] marked(bits, d) == seen.contains(h as int - d as int))
}

proof fn shifted_mark(bits: u64, shift: u64, d: u64)
    requires 0 < shift < 64, d < 64,
    ensures marked((bits << shift) | 1, d)
        == (d == 0 || (d >= shift && marked(bits, (d as int - shift as int) as u64))),
{
    assert(marked((bits << shift) | 1, d)
        == (d == 0 || (d >= shift && marked(bits, (d as int - shift as int) as u64))))
        by(bit_vector) requires 0 < shift < 64, d < 64;
}

proof fn single_mark(d: u64)
    requires d < 64,
    ensures marked(1, d) == (d == 0),
{
    assert(marked(1, d) == (d == 0)) by(bit_vector) requires d < 64;
}

proof fn inserted_mark(bits: u64, at: u64, d: u64)
    requires at < 64, d < 64,
    ensures marked(bits | (1u64 << at), d) == (d == at || marked(bits, d)),
{
    assert(marked(bits | (1u64 << at), d) == (d == at || marked(bits, d)))
        by(bit_vector) requires at < 64, d < 64;
}

proof fn initial_refinement(first: u64)
    ensures represents(first, 1, Set::<int>::empty().insert(first as int)),
{
    assert forall|d: u64| d < 64 implies #[trigger] marked(1, d)
        == Set::<int>::empty().insert(first as int).contains(first as int - d as int) by {
        single_mark(d);
    }
}

proof fn step_refinement(
    h: u64, bits: u64, index: u64, next: u64, next_bits: u64, ok: bool, seen: Set<int>,
)
    requires represents(h, bits, seen), machine_step(h, bits, index, next, next_bits, ok),
    ensures
        ok == permits(h, seen, index),
        next == if index > h { index } else { h },
        !ok ==> next == h && next_bits == bits,
        represents(next, next_bits, if ok { seen.insert(index as int) } else { seen }),
{
    if index > h {
        assert(!seen.contains(index as int));
        let shift = (index as int - h as int) as u64;
        let extended = seen.insert(index as int);
        assert forall|d: u64| d < 64 implies #[trigger] marked(next_bits, d)
            == extended.contains(next as int - d as int) by {
            if d < shift {
                assert(!seen.contains(next as int - d as int));
            }
            if shift >= 64 {
                single_mark(d);
            } else {
                shifted_mark(bits, shift, d);
                if d >= shift {
                    let previous = (d as int - shift as int) as u64;
                    assert(marked(bits, previous) == seen.contains(h as int - previous as int));
                }
            }
        }
    } else {
        let distance = (h as int - index as int) as u64;
        if distance < 64 {
            assert(marked(bits, distance) == seen.contains(index as int));
        }
        if ok {
            let extended = seen.insert(index as int);
            assert forall|d: u64| d < 64 implies #[trigger] marked(next_bits, d)
                == extended.contains(next as int - d as int) by {
                inserted_mark(bits, distance, d);
                assert(marked(bits, d) == seen.contains(h as int - d as int));
            }
        }
    }
}

spec fn history(first: u64, counters: Seq<u64>) -> (u64, Set<int>)
    decreases counters.len(),
{
    if counters.len() == 0 {
        (first, Set::empty().insert(first as int))
    } else {
        let (highest, seen) = history(first, counters.drop_last());
        let index = counters.last();
        (if index > highest { index } else { highest },
         if permits(highest, seen, index) { seen.insert(index as int) } else { seen })
    }
}

spec fn matches_history(first: u64, counters: Seq<u64>, window: ReplayWindow) -> bool {
    let (highest, seen) = history(first, counters);
    window.highest == highest && represents(window.highest, window.bitmap, seen)
}

// The loop invariant is the induction hypothesis for every finite prefix.
fn apply_history(first: u64, counters: &[u64]) -> (window: ReplayWindow)
    ensures matches_history(first, counters@, window),
{
    let mut window = ReplayWindow { highest: first, bitmap: 1 };
    proof { initial_refinement(first); }
    let mut i = 0;
    while i < counters.len()
        invariant
            i <= counters@.len(),
            window.highest == history(first, counters@.take(i as int)).0,
            represents(window.highest, window.bitmap, history(first, counters@.take(i as int)).1),
        decreases counters@.len() - i,
    {
        let ghost highest = window.highest;
        let ghost bits = window.bitmap;
        let ghost seen = history(first, counters@.take(i as int)).1;
        let index = counters[i];
        let ok = window.accept(index);
        proof {
            step_refinement(highest, bits, index, window.highest, window.bitmap, ok, seen);
            let prefix = counters@.take(i as int + 1);
            assert(prefix.len() == i + 1);
            assert(prefix.drop_last() =~= counters@.take(i as int));
            assert(prefix.last() == index);
            reveal_with_fuel(history, 2);
        }
        i += 1;
    }
    assert(counters@.take(i as int) =~= counters@);
    window
}

// Keep the calibrated final postcondition in its own SMT query, separate
// from the induction loop's invariant and termination queries.
fn refine_history(first: u64, counters: &[u64]) -> (window: ReplayWindow)
    ensures
        window.highest == history(first, counters@).0,
        represents(window.highest, window.bitmap, history(first, counters@).1),
{
    apply_history(first, counters)
}
