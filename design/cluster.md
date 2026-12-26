# Cluster authority

## Membership cannot grant access

Gossip is unauthenticated and unencrypted. Restrict it to trusted networks.
Cluster IDs and seeds confer no authority. Multi-node Native admission needs
provisioned ownership channels and fresh peer authority even without seeds.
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

Use [Fabric v0](../rfcs/fabric.xml) for discovery and delivery. Provision
router IDs independently of membership IDs. A gateway MUST keep separate
router identities and routing state on each side of a regional boundary.
A member boot advances the incarnation of its routers before they advertise.

An authenticated ownership channel establishes receipt and boot authority,
not a media route. Its loss MUST fence dependent grants even if Fabric stays
connected. Transit MUST NOT require ownership of an application endpoint.
Keep receipt keys and router credentials separate from tenant signing keys.

## Capacity and failure

Qualify both directions for the common protected payload ceiling. Reserve
normal and failover capacity against the actual shared bottleneck, including
feedback and repair. A healthy sibling MUST NOT supply evidence of progress
for a silent receiver. A connected control session alone proves neither
usable UDP nor spare capacity.

Use [one live supply](routing.md#peer-boundaries) rather than overlapping
standby media. Rebuild affected paths from surviving inputs. A path failure
does not retire a publication or change the ownership of a client connection.
Application handoff still requires the successor to establish ownership
before its predecessor drains.

Simulation and installed loopback do not establish fleet availability or capacity.
