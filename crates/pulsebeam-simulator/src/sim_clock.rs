//! Test binaries expose the selected host's virtual epoch to dependencies
//! that read libc time instead of Tokio time. The driver uses const-initialized
//! thread-local cells without destructors. This hook also runs inside allocators
//! during startup and teardown, so it must not allocate or enter a runtime.

use std::time::Duration;

/// Wall-clock epoch for the simulation: 2023-11-14T22:13:20Z, chosen only for being a plausible
/// recent date.
///
/// Leave room for callers to subtract durations from wall time without
/// crossing the Unix epoch. Monotonic time starts at zero.
const SIM_EPOCH_SECS: u64 = 1_700_000_000;

pub(crate) fn unix_time() -> Duration {
    Duration::from_secs(SIM_EPOCH_SECS).saturating_add(monotonic())
}

fn monotonic() -> Duration {
    if pulsebeam_sim_net::current_ip().is_some() {
        pulsebeam_sim_net::elapsed()
    } else {
        Duration::ZERO
    }
}

fn timespec(secs: u64, nanos: u32) -> libc::timespec {
    libc::timespec {
        // Simulated time starts at zero and never approaches the sign bit.
        tv_sec: libc::time_t::try_from(secs).unwrap_or(libc::time_t::MAX),
        tv_nsec: libc::c_long::from(nanos),
    }
}

/// # Safety
///
/// Overrides the libc symbol for the whole process. `tp` must be a valid, writable
/// `*mut libc::timespec`, per the `clock_gettime(3)` contract.
#[unsafe(no_mangle)]
#[inline(never)]
pub unsafe extern "C" fn clock_gettime(
    clockid: libc::clockid_t,
    tp: *mut libc::timespec,
) -> libc::c_int {
    let now = match clockid {
        libc::CLOCK_REALTIME | libc::CLOCK_REALTIME_COARSE => unix_time(),
        libc::CLOCK_MONOTONIC
        | libc::CLOCK_MONOTONIC_RAW
        | libc::CLOCK_MONOTONIC_COARSE
        | libc::CLOCK_BOOTTIME => monotonic(),
        _ => Duration::ZERO,
    };
    unsafe { tp.write(timespec(now.as_secs(), now.subsec_nanos())) };
    0
}
