# Cluster topology and ownership

**Status:** broader cluster coordination and the room coordinator described
here are proposed. The server implements worker residence reservations, gossip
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
| **RoomShard** | Proposed node-local projection of a room's authoritative live connection facts. It is not a placement group. |
| **Route partition** (`RoutePartition`) | Node-local address prefix. The partition resolves the address even if the connection moves to a different worker. |
| **Node** (`NodeId`) | Process owning its own connections, room shards, and execution shards. |
| **RoomCoordinator** | Rendezvous-selected node maintaining an eventually consistent *derived* view of a room's RoomShards and coordinating cross-node topology. It does not own remote connections or their desired state. |
| **Publication** | One live incarnation of a publisher's named audio, video, or data track, identified by a server-issued `PublicationId`. A subscription selector uses the application `TrackId` (the topic name for data), not a routing label or another RoomShard. |

The word *shard* without a qualifier means the execution `Shard` in
[the dataplane contract](shard-owned-dataplane.md). A RoomShard is not an
execution shard.

```text
Room (logical identity)
  ├── RoomShard (owned by Node A)
  └── RoomShard (owned by Node B)

RoomCoordinator (rendezvous-selected; may be A, B, or another node)
    derives room-wide topology from the RoomShards.
```

## Authority: desired state versus live facts

| Owner | Authoritative for | Must not own |
| --- | --- | --- |
| **Client** | Desired publishing, receiving, and media preferences; reapplies them on reconnection. | Server transport state, current route placements, or other participants' connections. |
| **Connection-owning node** | Accepted connection incarnation, actual live publications, subscription intent received, and transport. | Connections on another node. |
| **RoomCoordinator** | Its derived room-wide view, reconciliation, and cross-node forwarding decisions based on owner reports. | Mutable connection state on participant-owning nodes; a permanent room session. |
| **Execution Shard** | Its participant, transport, route, packet and fanout runtime. | Global discovery, subscriptions as selectors, coordinator election. |

A RoomShard is authoritative for **actual** connections and publications on its
node, not for a client's desired state. The RoomCoordinator assembles owner
reports. It must not mutate or impersonate another RoomShard to make its own
eventually consistent view appear strongly consistent.

## Local connection admission

The executor reserves initial capacity on a least-occupied eligible worker,
using round-robin order to break ties. Rooms and participant names do not
influence this choice. Remove any room-size or room-spill overrides from
programmatic node configuration. A replacement can reserve a different worker
while the exact predecessor drains. It stays muted until the cutoff completes.

Each native QUIC bootstrap endpoint limits its outstanding placement leases.
The lease binds redemption to that bootstrap; issuance does not establish
presence, authorize a media route, or use a connection slot. The node
connection limit counts pending, installed, and retiring connections.

## Proposed cross-node topology

1. A node owns each accepted connection and maintains its own RoomShard
   projection.
2. Participating nodes send versioned, full RoomShard snapshots to the
   rendezvous-selected RoomCoordinator. Incremental changes may optimize the
   steady state but cannot be required for recovery.
3. The RoomCoordinator reconciles publications, subscribers and their *owner
   nodes* into the room-wide view. It computes the needed cross-node fanout,
   not arbitrary multi-hop publication discovery.
4. A node's controller translates its authorized forwarding assignments into
   [compiled TrackPlans](routing.md) on its execution shards. The dataplane
   never calls the coordinator on a packet path.
5. Media travels directly from the publishing node to each destination node
   that needs it, then fans out to local subscribers. There is no
   forward-a-remote-arrival-again relay chain.

Publication identity and discovery remain room scoped. Selectors (including
data-topic labels) are resolved by control; media packets use compiled route
addresses, not publication IDs or topic names. The existing
[route envelope and epoch rules](routing.md#addresses-and-stale-route-safety)
remain the node-local forwarding contract. Cross-node routes additionally
need the destination node and a restart-safe incarnation/freshness check;
a `NodeRouteAddress` alone cannot locate an endpoint on another node.

## Coordinator selection and consistency limits

Rendezvous hashing deterministically names a **preferred** coordinator for
`RoomId` from a common membership view. This is separate from the
process-local hashing that places RoomPartitions. Membership views can differ
during failures or partitions: rendezvous hashing does **not** grant an
exclusive lease or guarantee exactly one active coordinator.

Every RoomShard report must identify its node incarnation and monotonically
increasing fragment revision. The receiver accepts only fresh reports from
the same incarnation; a new incarnation replaces old fragment state through
a complete snapshot, never by replaying arbitrary missed deltas. The
coordinator is reconstructable from current RoomShard owners.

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
- **Coordinator failure or membership change:** current RoomShard owners
  provide complete snapshots to the newly selected coordinator; plans
  converge from current live facts instead of replaying a durable event log.
- **Delayed traffic / node restarts:** destination route slot epochs protect
  local slot reuse. Cross-node forwarding also needs restart-safe node
  incarnation checks so a reused node ID or route slot cannot accept stale
  packets or control decisions.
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
client reconnection. Assert actual room and per-shard projection convergence,
publication uniqueness after reconciliation, correct local fanout and
absence of delivery to retired owners—not merely that a packet was received.

For existing implemented packet behavior, use [routing.md](routing.md).
For canonical identity/address naming, use [naming.md](naming.md).
For execution ownership and scheduler behavior, use
[shard-owned-dataplane.md](shard-owned-dataplane.md).
