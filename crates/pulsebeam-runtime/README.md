# `pulsebeam-runtime`

Owned execution underneath PulseBeam's dataplane: control bootstrap, local
workers, pinned services, movable runnables, clocks, cancellation, task joins,
TCP/HTTP adapters and host-owned network simulation. Tokio implements these APIs;
application scheduling policy does not depend on its handles or builders.
Reusable UDP socket I/O belongs to [`pulsebeam-udp`](../pulsebeam-udp/README.md),
which does not depend on this crate.

Bounded ownership handoff lives in [pulsebeam-queue](../pulsebeam-queue/README.md).
Consumers that only need a queue should depend on that crate directly.

This crate provides execution and handoff primitives, not packet or room policy.
A worker runs exclusively owned application services, including shards and
registered transport owners. Read the
[dataplane ownership contract](../pulsebeam/docs/shard-owned-dataplane.md)
before changing an ownership or synchronization boundary.

`rt::ExecutionConfig` sets the worker count and per-worker resident capacity.
Each production worker owns a local Tokio runtime. Simulated workers use
`ExecutionConfig::on_current_runtime` to drive independent local task scopes on
the host's virtual-time runtime. Workers exchange owned messages through bounded
Tachyonix lanes.

`rt::ManagedService` stays on the worker that starts it. It may own UDP readiness
and other worker-local resources. Pinned services have separate capacity and
cannot be moved. Startup can register typed worker-local state; that state is
only accessible synchronously from the worker driving the operation.

A `RunnableService` can transfer to a different worker at a poll boundary.
The runtime reserves destination capacity before transfer and retains the source
slot for one rollback. Installation re-arms runtime waits against the same
absolute deadlines. If rollback fails, the executor stops rather than creating a
second owner. `DataExecutor::finish` joins the workers and drains queued handoffs.

UDP implementations preserve complete-packet receive clock samples through
batching and simulated steering queues. Keep `RecvPacketBatch.received_at`
unchanged through application handoffs. Media TCP is not a UDP batch backend:
[`pulsebeam-tcp`](../pulsebeam-tcp/README.md) owns RFC 4571 framing, and the
server's private `ice_tcp` integration owns admission and bounded flow policy.
`role::IdleRole` owns the optional low-priority executor and its joined lifecycle;
`net::tcp` owns native/simulated listener binding, framing adaptation and optional
HTTP serving. Core's legacy listener can transfer into the runtime adapter
without a reverse dependency.

The simulation adapter supplies UDP device I/O to `pulsebeam-udp`. It owns
reuseport membership, routing classification, and network shaping. Entries are
submitted synchronously and atomically before network loss, duplication, delay
or reordering, without an extra task queue ahead of the modeled link. A notified
release task drives delayed traffic without idle polling.
Simulated receives retain the envelope's actual destination and original arrival
time, including wildcard binds. Host identity, receive metadata and flow keys do
not depend on advertised addresses. Scalar mode has no simulated GSO/GRO. Batch mode models
segment boundaries, not kernel syscalls or hardware offload.

Run `./bazel test //crates/pulsebeam-runtime:unit_tests //crates/pulsebeam-runtime:steering_tests`
for runtime and host steering contracts. Raw Linux socket conformance belongs to
`//crates/pulsebeam-udp:transport_conformance`; the production node's complementary
[SDK witness](../pulsebeam/README.md) proves concurrent ICE selection and
application delivery, which raw packet tests do not.
