# Cluster topology and ownership

**Status:** broader cluster coordination and the room coordinator described
here are proposed. The server implements local socket placement, gossip
observations, and an optional [two-node Native ownership Link](../README.md#provision-a-two-node-native-ownership-link).
The provisioned Link does not elect a coordinator or learn ownership from
gossip. This design is not an availability guarantee.

The goal is to let one logical room span nodes while keeping WebRTC
connections and packet processing locally owned. Clients reconstruct desired
state after failures; the cluster reconstructs only the derived room view and
forwarding topology.

## Terminology

| Term | Scope and meaning |
| --- | --- |
| **Room** (`RoomId`) | Logical room spanning zero or more nodes. Identity, not an execution or leadership unit. |
| **Node** (`NodeId`) | Process owning its connections. |
| **Room snapshot** | The live connection and publication facts one node reports for a project and room. |
| **RoomCoordinator** | Proposed rendezvous-selected node deriving a room-wide view from owner snapshots. It does not own remote connections. |
| **Publication** | One incarnation of a publisher's named track. The server issues the `PublicationId`. Neither a track name nor a subscription selector is a routing coordinate. |

## Authority: desired state versus live facts

| Owner | Authoritative for | Must not own |
| --- | --- | --- |
| **Client** | Desired publishing, receiving, and media preferences; reapplies them on reconnection. | Server transport state, current route placements, or other participants' connections. |
| **Connection-owning node** | Accepted connection incarnation, live publications, subscription intent, transport and service placement. | Connections on another node. |
| **RoomCoordinator** | Its derived room-wide view and cross-node forwarding decisions based on owner reports. | Mutable connection state on participant-owning nodes. |

## Local socket placement

The node chooses a socket owner independently for each transport. Its allocator
counts both pending and committed transports. Admission uses these counts and
recent runtime load. Closing a connection releases its contribution immediately.
The retired slot remains in quarantine to protect against stale traffic.

A pending install carries its exact transport and connection. Before replacing
an incumbent, the controller checks ownership, authority, the install receipt
and the live transport reservation. The transport epoch fences stale work.
Changing the service's worker changes none of those identities.

The room registry indexes accepted members for discovery. It neither reserves
worker capacity nor participates in packet dispatch.

## Proposed cross-node topology

1. Each node owns the connections it accepts and reports their live room state.
2. Participating nodes send versioned, full room snapshots to the
   rendezvous-selected RoomCoordinator. Incremental changes may optimize the
   steady state but cannot be required for recovery.
3. The RoomCoordinator reconciles publications, subscribers and their *owner
   nodes* into the room-wide view. It computes the needed cross-node fanout,
   not arbitrary multi-hop publication discovery.
4. A node's controller translates its authorized forwarding assignments into
   [publication and subscriber installations](routing.md). The dataplane
   never calls the coordinator on a packet path.
5. Media travels directly from the publishing node to each destination node
   that needs it, then fans out to local subscribers. There is no
   forward-a-remote-arrival-again relay chain.

Publication identity and discovery remain room scoped. Selectors (including
data-topic labels) are resolved by control. [Peer windows](routing.md#peer-boundaries)
identify the authenticated hop. A node-local transport slot cannot identify
an endpoint on another node.

## Coordinator selection and consistency limits

Rendezvous hashing deterministically names a **preferred** coordinator for
a project and room from a common membership view. Membership views can differ
during failures or partitions: rendezvous hashing does **not** grant an
exclusive lease or guarantee exactly one active coordinator.

Each room snapshot must identify its node incarnation and monotonically
increasing fragment revision. The receiver accepts only fresh reports from
the same incarnation; a new incarnation replaces old fragment state through
a complete snapshot, never by replaying arbitrary missed deltas. The
coordinator is reconstructable from current owner snapshots.

A RoomCoordinator must not install a stale forwarding plan over the current
connection owner's plan. Commands need explicit author/origin, target, and
incarnation checks; exact wire representation and conflict-resolution rules
are design work, **not implemented guarantees**. In particular, `ConnectionId`
ordering is a local replacement discriminator, not an across-node exclusive
lease. During a membership split, competing coordinators and duplicate
participant identities are possible unless an explicit admission/fencing
protocol prevents them. Eventual convergence alone cannot promise globally
unique participants *at every instant*.

## Failure and reconstruction

- **Client disconnect or connection replacement:** the connection owner
  retires that incarnation's publications and routes. The client reconnects
  and resubmits its complete desired state; stale prior-incarnation events
  must not resurrect old publications.
- **Owning node failure:** affected clients establish new WebRTC connections
  and reapply their desired state. No server promises to move live ICE, DTLS,
  SRTP, RTP or congestion-control state across nodes.
- **Coordinator failure or membership change:** connection owners
  provide complete snapshots to the newly selected coordinator; plans
  converge from current live facts instead of replaying a durable event log.
- **Delayed traffic / node restarts:** transport epochs guard local socket
  reuse. A peer also needs a fresh boot identity, association and authorized
  window before media can resume.
- **Network split:** local owners may continue maintaining their own live
  connections. The room-wide view may be incomplete; global uniqueness and
  admission behavior under split membership need an explicit contract before
  declaring cluster support production ready.

Recovery is **reconnection and reconstruction**, not transparent media
resumption. A catalog or mapping delivered to a client is an observed
snapshot/assignment, not the client's source of desired state. See the
[simulation signaling contract](../../pulsebeam-simulator/docs/sim.md#signaling-contract-under-test).

## Required clustering proof before production

Adversarial simulation must cover membership disagreement, competing
coordinators, stale room-fragment snapshots, revision reordering,
node-incarnation reuse, duplicate participant admission, cross-node track
publication/withdrawal, lost plan updates, failed node recovery and repeated
client reconnection. Assert that each node converges on the authorized
publications, delivers to live viewers and excludes retired owners.

For existing implemented packet behavior, use [routing.md](routing.md).
For canonical identity/address naming, use [naming.md](naming.md).
For execution ownership and scheduler behavior, use
[shard-owned-dataplane.md](shard-owned-dataplane.md).
