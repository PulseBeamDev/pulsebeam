# `pulsebeam-queue`

Bounded ownership handoff for many producers and one logical receiver. Use
`try_send` on realtime paths; the caller decides what to do with a rejected
value. Acceptance means queued, not delivered or processed.

In an async task, a one-entry ring can accept a second item after prefetch:

```rust
use core::num::NonZeroUsize;
use pulsebeam_queue::{bounded, TrySendError};

let (tx, mut rx) = bounded(NonZeroUsize::MIN);
tx.try_send(42).unwrap();
assert_eq!(tx.try_send(43), Err(TrySendError::Full(43)));
assert!(rx.readable().await);
tx.try_send(43).unwrap();
assert_eq!(rx.try_recv(), Ok(42));
assert_eq!(rx.try_recv(), Ok(43));
```

`bounded(N)` sets the ring size. Budget up to `N + 1` accepted values: `N`
in the ring and one in the receiver's prefetch slot. Count any item the caller
holds after receiving separately, including a head deferred by a carrier.
`Full(T)` and `Closed(T)` return the rejected value to the caller.

`readable().await` returns true if the receiver already holds a prefetched item.
Otherwise it waits for one item and moves it into the slot before returning
true, freeing one ring entry. It is safe to cancel and rearm in select loops.
`try_recv`, `try_recv_batch` and `recv().await` take the prefetched item first,
preserving FIFO. Closing the queue leaves both the slot and ring drainable;
`readable().await` returns false only after both are empty and the queue is
closed. The slot moves with the sole receiver between workers. All receive
methods require exclusive access.

`try_recv_batch(out, max)` appends at most the caller's budget, does nothing for
zero, and allocates only if the caller's vector needs to grow.

`send().await` is a control-plane convenience that waits for capacity. Cancelling
a pending send drops its unaccepted value; closure returns it as `SendError(T)`.
It is not a realtime send policy. The crate owns no scheduling, timers, metrics,
transport semantics or saturation recovery.

## Backend and development

Build and test through the repository's [Bazel workflow](../../docs/build.md):

```sh
./bazel test //crates/pulsebeam-queue:unit_tests //crates/pulsebeam-queue:format //crates/pulsebeam-queue:clippy
```

The backend is unpatched Tachyonix 0.3.1. Warm immediate sends and receives move
values without allocation or a global lock. Async waiting uses the backend's
wakeup machinery.

Run the advisory paired benchmark separately from other CPU-heavy work:

```sh
./bazel run --config=profile //crates/pulsebeam-queue:benchmark
```

It compares the pre-extraction tachyonix mailbox hot-path shape with this queue,
alternating execution order over three rounds. It reports p50/p99.99 immediate
send/receive and cross-worker handoff times, process CPU time, construction
allocations/bytes, and warm-path allocations. The four-producer case mixes
32-byte inline and 1,200-byte owned payloads, bursts, full rejections and bounded
consumer pauses. Timing reports are not pass/fail thresholds; hardware cache
counters require separate host profiling.

SFU lane capacities and per-tick budgets remain in the SFU, not this crate.
There is no dependency on PulseBeam runtime, transports or media types.
