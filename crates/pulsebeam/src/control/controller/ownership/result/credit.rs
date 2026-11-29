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
                Some(remaining) => remaining <= used
                    && remaining as int == used as int - reserved as int + size as int,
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
}
