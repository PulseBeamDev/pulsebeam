# Distributed proof boundaries

## Branch leases

Each staged child retains the shared upstream receive. The last release removes
it unless a local subscriber still needs it. Protected overlap is different:
the old authorized leg stays live until the alternate qualifies. Loss of the
old leg or demand does not prove continuity.

Staging is not a send grant. Match the exact hop and generation before ACK
acceptance, even after release or crash. Pressure blocks new stages and ACKs,
not existing grants. A relay needs both upstream and downstream authority.
Compare guards and effects, not step counts or wire fields: production can
stutter on pending receipts and require observed media before switching.

The finite model's eventual stable eligibility assumes continuous demand,
availability, absence of pressure and weak fairness for eligible stages and
exact ACKs. It does not guarantee restart. Owner checks and the two-viewer
replay cover reached histories, not arbitrary interleavings, signing correctness
or general wire copy counts.

## Catalog watch

Only a complete, non-regressing revision in the current watch and permission
scope replaces the visible cut. Count fresh finalized-empty evidence from
each expected owner. Reject mixed, partial or stale pages without disturbing
the pending read or visible view. Overflow, disconnect, permission revocation
and coverage loss fence both. A watch generation is not a wire counter.

The two-owner model assumes authentic pages. Recovery after a lost notification
requires periodic requery, stable permission and coverage, no further changes,
at most three post-bootstrap invalidations and weakly fair query progress.
It does not promise reconnect, receive entitlement or a retry deadline.
The owner replay maps two model pages to staging and delivering one datagram
around publication. It tests missed-change recovery, not distributed pagination.

## Mesh exchange

An observer admits an edge only when both live reports name each other's exact
generations. Expiry removes the edge, not the enrollment stamp. An equal stamp
cannot revive it. Reboot resets only the local view. After lane replacement
a newer revision MUST fence delayed work even from the same sender.

Conditional convergence assumes a stable timely renewal round with weakly fair
publication, enqueue and service. Fairness alone cannot overcome expiry or
indefinite partitions. The finite one-step refinement compares directed edges,
not installed routes. Queue-only refusal projects to stutter. A pinned relay
cannot attest an arbitrary origin's current boot. This comparison does not
prove authentication, flooding, weighted search or transport timing.
