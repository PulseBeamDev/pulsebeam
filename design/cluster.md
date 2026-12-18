# Cluster authority

## Membership cannot grant access

Gossip is unauthenticated and unencrypted. Restrict it to trusted networks.
Cluster IDs and seeds confer no authority. Multi-node Native admission needs
provisioned ownership Link and fresh peer authority even without seeds.
Single-node successor receipts are process-local.

Allocate a durable generation under the node identity lock before gossip.
Fail closed on corruption, exhaustion or persistence failure. Join the
service before unlocking. Local locking cannot fence cloned or rolled-back
state across hosts. Fatal membership failure shuts down the node.

Reconcile complete snapshots because notifications coalesce. Use only live,
supported, non-conflicting current incarnations. Suspicion or bad metadata
cannot promote an older generation. Same-generation address conflicts persist
until a newer generation or forgotten history. Neither restart nor history
expiry preserves replay protection. Node identity alone is not fencing.

## Regional paths

Keep pinned DTLS credentials, receipt keys and regional TLS credentials
separate from tenant signing keys. Controllers choose authorized adjacencies and reserve each direction. Regional TLS carries topology, discovery and ownership exchanges. A provisioned pair can use the small protected peer control lane. Neither control path needs a live media window to make progress.

A peer needs a verified pin and usable DTLS-SRTP exporter, agreed packet capabilities, a qualified path and an authorized live window. A handshake alone grants no media access. The full-size probe tests a 1,232-byte protected UDP datagram. A failed probe limits that path, not a sibling.

Each export is a subscriber and each import a publisher. Retain original
parent, expiry and lineage at [hop boundaries](routing.md#peer-boundaries).

## Capacity, standby and handoff

Capacity follows real resources: service slots, bounded queues, writer space
and regional reservations. Admission can fail before a new endpoint or branch
becomes live. It must release partial reservations without evicting unrelated
work. A slow subscriber can lose its own copy without blocking another sink.

Keep protected standby capacity independent of the active path. Retain a
usable base until the replacement entry is proved and admitted. During an
authorized overlap, both legs remain subject to their own grants and deadlines.
A rejected entry cannot displace the incumbent. The successor must establish
ownership before its predecessor drains.

## Failure and reconstruction

On a peer boot change, invalidate that peer's read cut, ingress and branch
authority together. Rebuild from current declarations and leases. Reusing a
name, alias or SSRC does not make a late packet or response current. A new
parent cannot adopt work held under the old parent's grant. Other memberships
remain independent.

Regional recovery simulations and installed-binary checks do not establish
fleet availability or capacity.
