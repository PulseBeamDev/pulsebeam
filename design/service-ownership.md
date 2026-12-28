# Dataplane ownership and movement

A worker runs services. It does not own a room or decide which packets may
cross a connection. Exactly one worker may poll a service at a time.

The server composes workers, routers and sockets. App binds authority and
resource lifetimes to one connection. Endpoint runs one client lifecycle
and media path; Native and WebRTC adapt negotiation and wire state. Fabric
owns matching, discovery, demand and routing. These boundaries MUST NOT add
a worker, queue hop or policy callback to packet forwarding.

| Service | Owns | Placement |
| --- | --- | --- |
| Socket | UDP demux, flow aliases, endpoint inbox registrations and protected writes | One fixed owner per data worker |
| Endpoint | One connection's protocol state, applied bindings, receiver selection, pacing and outstanding writer receipts | Movable |
| Publication | One source's packet history, eligibility frontier and resumable fanout | Movable independently of the endpoint |
| Fabric member | Regional projections, neighbor sessions, bindings and protected hop I/O | One host per member |

ICE-TCP keeps framing and the partial-write cursor at the socket. Control
and optional TCP I/O run separately from packet processing. Simulation
runs the service logic on the host's virtual clock.

## Run a bounded turn

Use `pulsebeam-runtime` for readiness, clocks, task lifetime and absolute
deadlines. An endpoint wakes for input, a control operation, writer progress
or a deadline. After a bounded turn, yield with a continuation if work remains.
If progress needs another owner, wait for readiness or expiry instead of
polling a refusal. Never park a worker on another service, a lock, a full
queue or blocking I/O.

A publication visits only eligible live subscriptions. Charge every visit
against the turn budget, including full or closed sinks. Resume at the saved
cursor rather than restarting at the first subscriber. Dropping one sink's
copy MUST NOT delay its siblings.

## Install and retire work

The controller owns topology, authorization, native signaling and placement.
It installs scoped capabilities and immutable policy. The endpoint validates
the binding against its live RTC state. A rejected replacement leaves the
incumbent usable. Forwarding MUST NOT consult a placement map or synchronously
ask the controller for permission.

A socket binding identifies a transport reservation, not the endpoint's worker.
Reuseport can select another socket for the entire flow. Redirect at most once
through the bounded sibling queue. A cached address or STUN username is not
proof of ownership. Retire aliases with their exact binding.

Deliver input to the registered inbox with its arrival and path facts. On output,
revalidate the exact authority at submission. Distinguish queue admission,
actual writer submission, transport feedback and application delivery. A cutoff
fences unsent work. A started TCP frame MUST settle or the stream MUST close
before retirement. See [packet routing](routing.md).

## Move a live service

The controller borrows complete, low-rate execution observations. Busy time
is normalized by each service's actual sampling interval. Admission prefers
a quieter worker, using occupied socket reservations, including pending installs,
when measurements are unavailable or comparable. Pinned work counts toward
load but cannot move.

On multi-worker Linux nodes the controller selects one persistent move at a
time. Overload relief takes priority over reuniting a publication with its
publishing endpoint. Both require destination headroom. Each attempt starts a
settling interval and requires fresh measurements before another decision.

1. Address the service by its lifetime ID. Reserve destination capacity and a
   return path before transferring ownership.
2. Between polls, detach reactor waits and transfer the same pinned allocation.
   Keep queued input, held output, fanout cursors and absolute deadlines.
3. On adoption, poll with the new worker's waker, including already queued work
   and elapsed deadlines. If adoption fails, return once or close that lifetime.
   Rollback preserves the same work and wakeup obligations as adoption.
4. Fence old wakes and observations by generation. A retired ID cannot address
   a replacement. Shutdown joins resident and in-flight work.

## Review sharing and synchronization

Mutable packet state stays with its service. Transfer owned work through bounded
ports. Share immutable snapshots when one writer publishes complete versions.
Several independent atomic reads cannot establish a coherent version. Across
nodes send materialized values, never local handles or pointers.

Review every shared primitive for its writers, readers, update frequency and
cache-line traffic. Relaxed ordering does not eliminate contention. Account for
false sharing and for reference counts touched when a different worker releases
a packet. Keep packet-rate counters local and publish observations at low rate.
Check costs under fanout and worker changes, not only single-core throughput.

## Observation boundaries

Only native Linux supports cross-reactor moves. Simulation shares a paused
runtime; synthetic sockets stay on the simulation thread. Worker busy time
restarts with the worker envelope, while scheduling wait follows the pinned
service. Fence counter baselines across moves and rollback. Do not subtract
observations from unrelated generations.

The concurrent SDK loopback witness covers ICE selection and application
delivery across handoff, not deployed interface discovery. Raw socket
conformance alone proves neither selection nor delivery.
