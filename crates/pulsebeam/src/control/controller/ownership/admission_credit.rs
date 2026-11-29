use vstd::prelude::*;

verus! {
    pub const MAX_RESULT_BYTES: usize = 1_048_576;

    pub(crate) fn admission_credit(
        used_bytes: usize,
        byte_limit: usize,
        in_flight: usize,
        in_flight_limit: usize,
        available_permits: usize,
    ) -> (credit: Option<usize>)
        ensures
            match credit {
                Some(bytes) => bytes as int == used_bytes as int + MAX_RESULT_BYTES as int
                    && bytes <= byte_limit && in_flight < in_flight_limit
                    && available_permits >= MAX_RESULT_BYTES,
                None => used_bytes as int + MAX_RESULT_BYTES as int > byte_limit as int
                    || in_flight >= in_flight_limit || available_permits < MAX_RESULT_BYTES,
            },
    {
        match used_bytes.checked_add(MAX_RESULT_BYTES) {
            Some(bytes) if bytes <= byte_limit && in_flight < in_flight_limit
                && available_permits >= MAX_RESULT_BYTES => Some(bytes),
            _ => None,
        }
    }
}
