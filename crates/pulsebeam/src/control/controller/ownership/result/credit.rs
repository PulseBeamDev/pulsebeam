use vstd::prelude::*;

verus! {
    pub(crate) fn split_credit(reserved: usize, size: usize) -> (released: Option<usize>)
        ensures
            match released {
                Some(unused) => unused <= reserved
                    && reserved as int - unused as int == size as int,
                None => size > reserved,
            },
    {
        reserved.checked_sub(size)
    }

    pub(crate) fn consume_reservation(
        used: usize,
        reserved: usize,
        size: usize,
    ) -> (charge: Option<usize>)
        ensures
            match charge {
                Some(remaining) => used >= reserved && size <= reserved && remaining <= used
                    && remaining as int == used as int - reserved as int + size as int
                    && used as int - remaining as int == reserved as int - size as int,
                None => used < reserved || size > reserved,
            },
    {
        if used < reserved {
            return None;
        }
        match split_credit(reserved, size) {
            Some(unused) => used.checked_sub(unused),
            None => None,
        }
    }

    pub enum Change {
        Start(usize),
        Commit(usize),
        Release { pending: bool, cached: usize },
    }

    pub(crate) closed spec fn cached_delta(change: Change) -> int {
        match change {
            Change::Start(_) => 0,
            Change::Commit(size) => size as int,
            Change::Release { cached, .. } => -(cached as int),
        }
    }

    proof fn one_pending(lower: int, higher: int, unit: int)
        requires higher == lower + 1,
        ensures higher * unit == lower * unit + unit,
    {
        vstd::arithmetic::mul::lemma_mul_basics(unit);
        vstd::arithmetic::mul::lemma_mul_is_distributive_add_other_way(unit, lower, 1);
    }

    // The ticket ledger supplies the actual pending counts. Reuse the proven
    // reserved-to-materialized substitution. Compare the inferred cached sum on both
    // sides, independently of the count/length of unrelated entries.
    pub(crate) fn reconcile(
        used: usize,
        reserved: usize,
        before: usize,
        after: usize,
        change: Change,
    ) -> (charge: Option<usize>)
        ensures charge is Some == match change {
            Change::Start(approved) => after as int == before as int + 1
                && approved as int == used as int + reserved as int,
            Change::Commit(size) => after as int == before as int - 1 && used >= reserved && size <= reserved,
            Change::Release { pending, cached } =>
                after as int == before as int - if pending { 1int } else { 0int }
                && used as int >= cached as int + if pending { reserved as int } else { 0int },
        },
        charge is Some ==> charge->Some_0 as int - after as int * reserved as int
            == used as int - before as int * reserved as int + cached_delta(change),
    {
        match change {
            Change::Start(approved) => {
                if before.checked_add(1)? != after || used.checked_add(reserved)? != approved {
                    return None;
                }
                proof { one_pending(before as int, after as int, reserved as int); }
                Some(approved)
            },
            Change::Commit(size) => {
                if before.checked_sub(1)? != after { return None; }
                proof { one_pending(after as int, before as int, reserved as int); }
                consume_reservation(used, reserved, size)
            },
            Change::Release { pending, cached } => {
                let rest = used.checked_sub(cached)?;
                if pending {
                    if before.checked_sub(1)? != after { return None; }
                    proof { one_pending(after as int, before as int, reserved as int); }
                    rest.checked_sub(reserved)
                } else if before == after {
                    Some(rest)
                } else {
                    None
                }
            },
        }
    }
}
