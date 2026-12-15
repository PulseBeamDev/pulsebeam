# `pulsebeam-runtime`

Execution resources for PulseBeam services: control
bootstrap, dataplane workers, movable services, clocks, cancellation, task joins,
TCP/HTTP adapters and host-owned network simulation. Tokio implements these APIs;
application scheduling policy does not depend on its handles or builders.
Reusable UDP socket I/O belongs to [`pulsebeam-udp`](../pulsebeam-udp/README.md),
which does not depend on this crate.

Bounded ownership handoff lives in [pulsebeam-queue](../pulsebeam-queue/README.md).
Consumers that only need a queue should depend on that crate directly.

Each service exclusively owns its mutable packet state. A socketless service
uses the same executor and deadline mechanism as a socket owner. Read the
[dataplane ownership contract](../pulsebeam/docs/service-ownership.md)
before changing an ownership or synchronization boundary.

Each native data worker owns a current-thread runtime. On multi-worker Linux
nodes, `rt::DataExecutor` publishes complete low-rate execution observations
and executes explicit placement requests; the
SFU node controller owns placement policy. Consumers borrow observations rather
than maintaining another residency registry. Poll occupancy and runnable-to-poll
delay stay local until publication. Each service observation carries its own
sampling time and migration generation: poll busy time restarts with the worker
envelope, while scheduling wait follows the pinned service lifetime. Consumers
must fence baselines across moves and rollback rather than difference unrelated
counters. No shared packet-rate polling registry is required.

`rt::ManagedService` is allocated and pinned once. Its application logic performs
one bounded poll/tick using runtime-owned UDP readiness and absolute deadlines.
Socket owners stay on their original worker. For a socketless endpoint or
publication, `ServiceLauncher::try_launch` returns a lifetime ID. Look it up
in the executor's observations. Pass the ID, destination and adoption deadline
to `MigrationHandle`. A handoff drops reactor-bound waits and transfers the
same pinned box through reserved control capacity. If the deadline passes
before adoption, the service returns to its source once, with a new generation.
A retired ID cannot address a new service, even if it uses the same worker slot.
`DataExecutor::finish` joins owned workers and accounts for queued handoffs.

Simulated workers share the host's paused runtime. Synthetic sockets never
leave the simulation thread. Only native Linux supports cross-reactor moves.

UDP implementations preserve complete-packet receive clock samples through
batching and simulated steering queues. Keep `RecvPacketBatch.received_at`
unchanged through application handoffs.

Use `net::tcp::split(stream, max_frame_bytes)` for RFC 4571 media. Empty frames
are distinct from EOF. Cancelling a read preserves partial input; check
`Reader::is_partial` to distinguish a stalled frame from an idle flow. Retire
the flow after a cancelled or failed write because it may have sent a prefix.
The server's `ice_tcp` integration owns admission and bounded flow policy.

`role::IdleRole` owns the optional low-priority executor and its joined lifecycle.
`net::tcp` binds native and simulated listeners and serves HTTP. Pass pre-bound
listeners directly to the node builder.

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
