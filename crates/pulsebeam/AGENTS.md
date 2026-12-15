# Dataplane service ownership

Read [naming boundaries](docs/naming.md) before changing identities, lookup
types or destinations. Read [service ownership](docs/service-ownership.md)
before changing scheduling, routing, fanout, packet movement or metrics.

* One service owns each socket, endpoint, publication or Link association.
  Only one worker may poll it at a time. Workers provide execution, not identity.
* Keep sockets and Link hosts pinned. Endpoints and publications can move
  independently between polls. Preserve queued work, cursors, wakeups and
  deadlines on adoption or rollback. Locality is an optimization.
* Bound every turn, including refusals and cleanup. Resume fairly. Transfer
  owned work without blocking another service. Across nodes send materialized
  values, never node-local handles.
* Review packet-rate writes, atomic operations, false sharing and reference
  counts for cache-line contention. Relaxed ordering does not restore locality.
  Publish one immutable snapshot when fields must agree.
* Treat `clippy.toml` as a review boundary. Justify narrow exceptions at the
  use site against these ownership and coherence constraints.
