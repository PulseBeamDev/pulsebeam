# Dataplane execution and ownership

When changing a dataplane path, identify who may mutate the state, what exact
identity addresses it, and which event makes an operation final. Sharing a
worker can make a handoff cheaper. It does not change these answers.

| Owner | Responsibility |
| --- | --- |
| `pulsebeam-runtime` | Local worker loops, runnable registration, readiness, timers, and physical network submission. |
| `pulsebeam-fabric` | Canonical media retention, exact branch positions, per-branch delivery policy, and handoff receipts. |
| Connection drivers | RTC or QUIC protocol state, framing, output acceptance, and transport feedback. |
| Controller | Identity, authorization, publication and receiver lifecycle, replacement, and native signaling. |

The node still pins the shard service to its initial worker. That service
applies compiled topology, adapts existing shard and peer routes, and drives
some delivery turns. It calls the Fabric store directly rather than keeping
another payload queue. Registered connection drivers can move at a quiescent
poll boundary independently of the shared socket service. The remaining shard
adapters are not the ownership model for new work.

## Media and delivery

The publishing adapter validates and normalizes protocol input before offering
canonical media. Fabric retains the immutable packet and the delivery evidence
qualified at admission. Each installed branch advances a cursor over that
retained data. A blocked receiver keeps its exact position while other receivers
can progress. Replacing the branch does not transfer the predecessor's pending
work or authorize its old receipt.

Receiver readiness comes from binding installation, not from attempting the
first write. RTC and native QUIC install and withdraw bindings on resource or
source lifecycle changes. Native QUIC output polling visits installed branches
and does not create them. Existing shard routing still supplies the local
membership used to notify receivers when a source or authorization changes.

Keep these outcomes distinct:

1. Fabric retains a packet.
2. The local protocol driver accepts a specific delivery.
3. The physical writer reports the kernel-accepted datagram or prefix.
4. The peer or receiving application reports its own receipt, when required.

Synchronous borrowed views stay inside the local handoff. A driver that must
stage owned output does so with a bounded transport buffer. A deferred or
rejected handoff does not move the Fabric cursor. Registered RTC replacement
fences the predecessor's permits and waits for outstanding physical tickets to
settle before acknowledging removal.

## Execution boundaries

Each worker runs a local runtime. A registered service has at most one executor
at a time, including during movement. Runtime movement reserves capacity at the
destination before cutting over, re-arms runtime waits using their original
deadlines, and retains the original slot for rollback until installation settles.
Simulation drives the same worker loop with virtual time.

Use bounded, non-blocking messages or owned transfers across execution domains.
Define what happens when capacity is exhausted. Never park a worker on a peer's
progress, which would stall unrelated connections on that worker. Between nodes,
materialize values: a wire route, token, or packet is not an in-process handle.

The controller supplies authorization and lifecycle inputs without participating
in packet-rate decisions. Mandatory disable, expiry, and revocation gates remain
effective locally. Signaling uses a bounded handoff with distinct inputs, resource
facts, and actual send-admission progress.

## Review checklist

* Name the sole writer of every hot field. Explain the lifetime and placement of
  readers, especially across movement and retirement.
* Avoid packet-rate cross-core writes, shared refcount churn, false sharing, and
  lock or atomic contention between otherwise independent owners.
* Publish one coherent snapshot when fields must agree. Multiple relaxed loads
  are not a snapshot, and relaxed ordering does not remove coherence costs.
* Keep observations local at packet rate and aggregate at a lower rate.
* For a narrow lint exception, explain why the access pattern is safe and local.
  Check many-core tail behavior, not just uncontended throughput.

See [identity conventions](naming.md) for names at the boundaries and
[cluster behavior](cluster.md) for the remaining distributed routing adapters.
