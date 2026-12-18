# Client ownership and recovery

Core owns portable types, desired state, signaling, reconciliation and retry
policy without performing I/O. Hosts execute effects, own platform resources
and return completion events. A host failure is an input, not a snapshot edit.

## Ordered subscription recovery

A temporary empty discovery view during reconnect does not establish
publication retirement. Transport replacement clears queued payloads while
retaining frontiers for still-owned logical subscriptions. Unsubscribe and
session close release frontiers. New source IDs start live without inheriting
another source's cursor; ordered gaps keep their bounded-history semantics.

A new transport MUST install a fresh receiver for the selected source. A
catalog page is neither required for installation nor proof of delivery.

Applications do not manage internal ownership generations or wire cursors.

## Reconciliation

Validate intent and revoke unsafe exposure immediately. Coalesce ordinary
planning at the next runnable actor boundary without a wall-clock debounce.
One pending wakeup suffices. A pass cannot schedule itself without new facts,
intent, a matching completion or a bounded retry. Returning to a still-valid
applied target requires no new work and cannot revive a retired lifetime.
Coalesce topic registrations, not ordered sends or completion results.

Retry missing replies with the same encoded request. A local send or a reply
for a different generation, revision, binding or source cannot settle it.
Rejection preserves prior accepted resources, siblings and application intent.
Keep discovery, receiver preparation and execution failures distinct.
Server capabilities do not prove a local receiver exists. Before requesting
admission, Core MUST wait for the adapter to complete local SDP preparation
for the exact owner, generation and operation.

## Track ownership

Each declaration or replay needs a fresh owner. A stale release cannot affect
a successor. Relabeling replaces the physical publication. Slot intent cannot
replace live owned resources. Never mix owned audio interests with raw audio
intent. Global playback reservation is separate from source demand.

Deduplicate named and policy-selected audio. Non-adaptive delay requires
exclusive ownership because names and IDs can overlap. Never merge delays.
Hidden video removes display demand; visible height zero is unbounded even
when another consumer requests a finite ceiling.

Observation adds no demand. Bind completions once to the authorized owner,
source and installed receiver, not an allocation operation. Removing selection
authority ends that owner's observation even when other owners still subscribe.
Acquisition may wait through absence. A delivered observation cannot follow
a replacement, but its parent policy can request another.

## Data lifetimes

Readers may share assembly, not delivery policy. Message success means local
queue acceptance, not a host write or remote receipt. Later failure cannot
reverse it. A logical callback channel is not a physical stream ID. Reuse
requires cutoff, proven bidirectional reset on the original healthy association,
settled sends and fenced old callbacks. Neither failure nor silence proves reset.

## Local SDP

Serialize one candidate at a time per connection. Use explicit capabilities,
never inferred from a data-only answer. ICE restart, DTLS identity change or
SCTP replacement requires higher-level recovery. Reconnect starts a new context.

Retain issued identities through cancellation. Release sender ownership at
retirement without forgetting the terminal veto. Reject exhaustion rather
than evict safety history. Storage allowances do not bound process memory.

An RID alone cannot complete a binding. Use actual sender encodings, not slot
positions. Require agreement on primary and repair identities and RTCP mode.
Use the applied CNAME if the host cannot expose one. Absence from both leaves
the binding incomplete. Reject conflicting observations atomically. Continuing
answers preserve CNAME and mode. Submit only complete bindings.

Distinguish cancellation before application from cancellation after application.
The latter preserves actual SDP history while suppressing declaration. Hosts
own cleanup and stale-completion fencing. Errors MUST NOT expose SDP or ICE
credentials.
