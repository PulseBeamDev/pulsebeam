# Routing

## The model

This document specifies the currently implemented node-local compiled routing
contract. The proposed **cross-node authority and room topology** are defined
in [cluster.md](cluster.md); an execution `Shard` is not a node-owned `RoomShard`.


The controller is a compiler. A shard is a packet executor.

The controller owns semantic state: rooms, participants, published tracks and
subscriptions. It resolves that state into stable participant identities,
route addresses and one forwarding plan per resident track. The destination
shard resolves participant identities to its own handles while installing the
plan, then executes it without evaluating room policy, subscription selectors
or media kind.

```text
                         control plane

  publish Track ─┐
                 ├─► indexed topology ─► reconcile one Track
  subscribe ─────┘                              │
                                               ▼
                           per-shard ordered generation
                      lifecycle + participant effects + plans
                                               │
                 ┌─────────────────────────────┼─────────────────────────┐
                 ▼                             ▼                         ▼
              shard 0                       shard 1                   shard 2


                           data plane

  packet + TrackHandle
          │
          ▼
  TrackPlan { local participants, remote routes, reverse route }
          │
          ├─► local ParticipantHandle ─► participant
          │
          └─► one envelope per destination shard
                                      │
                                      ▼
                            RouteAction::Forward
                                      │
                                      ▼
                              destination TrackHandle
                                      │
                                      ▼
                         destination-local TrackPlan
```

The invariant is:

> Routing is unified at Track and Participant level. Audio, video and data may
> have different publication and subscription policy, but they do not have
> different shard routing machinery.

## Publish Track, subscribe Track

Every routable publication has one `TrackAncestry`:

```text
TrackAncestry = RoomId + publisher ParticipantId + TrackId
```

`TrackKind` remains semantic information for signaling and participant-local
processing. The control plane uses it to select tracks; it is not compiled into
a shard route action or a forwarding-plan variant.

Subscriptions are selectors over the same track catalog:

```text
TrackSelector {
    track:     exact | any
    publisher: exact | any
    kind:      exact | any
    label:     exact | any
}
```

The room is the enclosing catalog, not a selector field. A selector can only
match publications in that room, so cross-room matching is impossible by
construction. Constraints are conjunctive and use the same indexed matcher for
every media kind.

Matching and activation are separate relations:

```text
room-local Track catalog
        │ selector matching
        ▼
participant candidates
        │ all-matches policy or participant allocator
        ▼
active participant ↔ Track bindings
        │ compile
        ▼
TrackPlan
```

This expresses the current policies without creating separate selector or
routing systems:

- audio receivers select `kind = Audio` and activate every match;
- data receivers subscribe by a topic label, optionally restricted to one
  publisher, with `kind = Data`, and activate every match;
- video receivers select `kind = Video`; every match becomes a candidate, while
  each participant's allocator chooses which tracks and layers its negotiated
  slots actively consume.

An audio wildcard cannot match a data publication because the selector includes
`TrackKind::Audio`. A data topic selector cannot accidentally match audio or
video because only data publications carry a matching publication label.

Selectors belong entirely to the controller. A shard never sees a wildcard,
topic or room id while forwarding a packet. Stable IDs cross shard boundaries
only to resolve or validate shard-local handles.

## The unified compiled plan

For each track, the controller groups candidates and active bindings by their
owning shard. It reserves a `TrackPlacement` containing `TrackId` plus
`NodeRouteAddress` on every required shard. The destination shard allocates its
own `TrackHandle` when the runtime becomes resident. A candidate-only placement
remains dormant: it has no handle, forward route, runtime, plan or origin remote
entry. Those are installed only while the shard has at least one active binding.

Controller-to-shard updates name local recipients by `ConnectionId`. Each
resident publication resolves those identities into its own Fabric state:

```text
TrackPlan {
    local:         [LocalSubscription]
    remote:        [NodeRouteAddress]
    reverse_route: optional NodeRouteAddress
}
```

- `local` contains the current subscription lifetimes on this shard. Each
  lifetime names one `ParticipantHandle`. Cross-shard ingress only authorizes
  lifetimes present at its exact source installation; revoking and re-adding
  the same recipient creates a new lifetime.
- `remote` contains one route per destination shard, not one route per remote
  participant. The destination plan performs the second-stage local fanout.
- `reverse_route` addresses feedback or reliable control toward the publisher.

There is no generic destination type and no audio, video, realtime-data or
reliable-data plan image. Fabric stores the installed plan on the publication
runtime. The shard route table has only two endpoint actions:

```text
RouteAction::Forward { target: TrackHandle }
RouteAction::Reverse { target: TrackHandle }
```

`Forward` maps an arriving envelope to the destination shard's local track
handle. `Reverse` maps feedback to the publisher-side track handle, whose runtime
already identifies the publishing participant. Both actions are `Copy` values
containing dense keys; neither ends in a hash lookup by a stable name.

The participant boundary owns the remaining semantics. A routed packet is
delivered as a track packet plus `TrackHandle`. Participant-local state maps that
handle to negotiated audio/video slots or data channels and performs allocation,
codec handling and reliability work. The shard does not need those decisions
to fan out the track.

## Forwarding

### Local origin

When a participant emits a packet, the shard pipeline already carries its
compiled `TrackHandle`. It resolves the track plan, offers the packet to local
subscribers, and sends any compiled same-node copies to the destination shards.
The receiving shard validates the publication against its installed route.

### Network arrival

Forward network packets require an explicitly selected Fabric association and
an acknowledged receive binding that accepts the publication's full emission
set. The authenticated association and route label select the installed
children. An eligible compiled relay may forward the image again if its hop
budget permits. Repair-only receives are separately bound to an acknowledged
request and an exact branch; they are not live fanout routes.

### Reverse traffic

Keyframe requests and reliable data acknowledgements use the same reverse
shape. The route identifies the publisher-side `TrackHandle`; the small body
carries only information that cannot be derived from the track, such as an
encoding index or acknowledgement bytes.

Reverse messages are best-effort and idempotent. A consumer repeats a request
while it still needs the result. One reverse route can therefore be shared by
all destination shards instead of allocating one per sender.

## Publishing plans to shards

Routing plans are not shared-memory snapshots. The controller sends owned
`ShardUpdate` values through a bounded mailbox. Each update has a strictly
increasing generation and contains three kinds of work:

```text
ShardUpdate {
    participant_effects
    lifecycle
    plans
}
```

Application is ordered for safety:

1. insert participants and install new transports, track runtimes and routes;
2. apply participant effects;
3. replace or remove track plans in bounded chunks;
4. retire old routes, transports, participants and track runtimes;
5. advance the shard generation.

This is an ordered generation transaction, not an atomic whole-shard swap.
Plan entries may become visible incrementally. Installs happen before any plan
can reference them, and retirements happen only after the plan phase, so a
partially applied generation can drop a racing packet but cannot reinterpret it
as another participant or route incarnation.

The controller never waits for the packet path. If the update mailbox is full,
the writer retains ordered generations in its own backlog and retries. The
shard applies only a bounded amount of plan work per tick. Forwarding never
takes a control-plane lock, waits for a generation or helps compile topology.

Large lifecycle batches must remain exceptional. Plan replacement is chunked,
but lifecycle operations in one update are currently applied as a batch; a
change that can generate an unbounded lifecycle vector must split it before
publication or extend the shard's lifecycle cursor. This is a forwarding-tail
requirement, not merely a control-plane throughput concern.

## Complexity contracts

Let:

- `M` be the number of subscriptions matching one track;
- `L` be the number of local recipients in a resident plan;
- `D` be the number of remote destination shards for the origin plan;
- `C` be the number of plan entries changed by one topology event.

The forwarding path is:

| Operation | Cost | Reason |
| --- | ---: | --- |
| resolve `TrackHandle` | O(1) | dense slot-map lookup |
| resolve route and epoch | O(1) | dense route-table index |
| local fanout | O(L) | one delivery per required recipient |
| remote fanout | O(D) | one copy per required destination shard |
| topology interpretation | O(0) | absent from the shard hot path |

`O(L + D)` is output-sensitive and unavoidable: forwarding to a recipient or a
destination requires producing that output. Work unrelated to the track's
actual fanout is not allowed on this path.

The control plane uses room-local hash indexes for exact track ids, publishers,
kinds and publication labels. Matching a known track is expected O(M), plus the
work required to compile and materialize its candidates and active bindings.
Reason sets deduplicate overlapping subscriptions. Route and track-key
allocation are amortized O(1).

An operation may enumerate a room only when the requested result itself is
room-wide, such as applying a new kind selector to existing publications.
Global scans whose output is not global are defects. In particular, cleanup and
secondary indexes must evolve so track removal, subscription removal and
destination allocation do not scan all rooms, all subscriptions or all
allocations as the node grows.

On the shard, applying C plan changes costs O(C) in total and is spread across
ticks. Lifecycle work has the batching caveat above. The latency requirement is
not that churn completes in O(1); it is that churn cannot monopolize a shard
long enough to damage forwarding P99.99 residence time.

The retired shard microbenchmark is intentionally not a routing benchmark.
Forwarding performance must be measured through a production node and real
agents, including socket, signaling, negotiation, delivery validation, and
route churn. Those measurements are informational and environment-dependent;
their setup and delivery checks are correctness failures.

## Addresses and stale-route safety

Stable names are control-plane identities. Packets use compiled addresses.

```text
31                    20 19                     0
+-----------------------+------------------------+
| shard: 12 bits        | slot: 20 bits          |
+-----------------------+------------------------+
```

The packed layout supports 4096 shard ids and 1,048,576 slots per shard. Two
semantic route families wrap it and use separate allocator namespaces:

- `NodeTransportAddress = TransportRoute + epoch` addresses client ICE, DTLS and
  SRTP state;
- `NodeRouteAddress = RouteId + epoch` addresses a forwarded or reverse track
  endpoint.

The types are intentionally not interchangeable even though their packed bits
match.

Every live address includes a 16-bit epoch. A destination accepts a handle only
when both slot and epoch match. Retired slots are quarantined before reuse, and
their epoch advances when reused. A delayed packet therefore fails closed
instead of reaching the next occupant. A route never changes shard; migration
allocates a new handle and retires the old one.

Endpoint routes are allocated by the control plane from the destination
shard's namespace. The destination owns the table entry and packet accounting.
The shard does not allocate routes or ask for one while processing a packet.

## Client ingress

The transport route is encoded in the ICE ufrag. A first STUN packet or a flow
miss may land on an admitting shard selected by `SO_REUSEPORT`; userspace
decodes the ufrag and forwards the packet once to the transport owner when
needed. The owner still performs ICE, DTLS and SRTP authentication. A ufrag is
a steering hint, not a credential.

After authentication, the controller installs a 5-tuple-to-shard entry in the
eBPF `FLOWS` map when eBPF steering is available. Established packets then land
on the owner directly. If the eBPF object is unavailable, the userspace path
remains authoritative and correct.

The owner reports authentication with the shard that admitted the flow. The
controller installs kernel affinity and sends that admitting shard an explicit
authentication command so its userspace demux cache protects the established
entry. NAT rebinding returns through the same STUN bootstrap path. ICE-TCP uses
the ufrag to hand the whole accepted connection to its owner once.

## Link wire boundaries

Same-node transfers use typed messages in bounded shard mailboxes. Network
forwarding carries one Fabric image per protected datagram. There is no
normalized media or DATA envelope on a network peer and no decoder fallback.
A peer without Fabric carries only the separate reverse-control envelope and
the peer control lane.

## Invariants

A change that breaks one of these is an architectural regression even when its
tests pass:

1. The controller owns rooms, track identities, selectors and placement.
2. The shard routes only by `TrackHandle`, `ParticipantHandle` and node route address.
3. Every track kind uses the same `TrackPlan` and `Forward` action.
4. A plan contains exact outputs, never selectors or stable application ids.
5. A remote origin sends one copy per destination shard; that shard performs
   local fanout and never forwards the packet again.
6. Forwarding does no control-plane work, blocking or shared mutable access.
7. Plan application is bounded; installs precede plans and retirements follow
   them.
8. Transport and endpoint routes use separate namespaces.
9. Every route reference carries an epoch and the destination validates it.
10. A route never changes shard; migration mints a new route.
11. The packed route and envelope offsets are shared by production and
    simulation implementations.
12. Any O(N) control-plane operation is output-sensitive or has an explicit,
    documented reason.

## Code map

- `control/topology.rs` owns track identities, selectors and indexed matching.
- `control/controller.rs` reconciles a track and compiles per-shard plans.
- `shard_update.rs` defines the unified plan and ordered update message.
- `shard/core.rs` applies updates and owns the packet loop.
- `shard/router.rs` executes local, remote and reverse track forwarding.
- `route.rs` defines packed routes, epochs, actions and the envelope.
- `participant` owns audio/video/data interpretation after track delivery.

The wire constants in code are authoritative. The invariants in this document
are the architecture; a disagreement there must be resolved deliberately.
