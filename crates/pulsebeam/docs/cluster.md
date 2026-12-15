# Cluster topology and ownership

Use [regional adjacencies](../README.md#regional-adjacencies) to connect nodes
that may exchange publications. Gossip reports membership. It does not grant
access to a room, elect a room owner or authorize a media path.

## Local socket placement

A node owns the connections it accepts. Admission counts pending installs and
live transports. Each reservation has a fresh serial and a pinned socket owner.
Before replacing an incumbent, the controller checks the exact connection,
live reservation, authorization and installation result. Releasing capacity
does not make the old [socket binding](routing.md#socket-binding-lifetime)
valid again.

An endpoint and its publications can run together or on different workers.
Only one worker executes each service at a time. Moving one service does not
move a socket, change a grant or issue a new wire identity. The room registry
indexes members for discovery. It does not dispatch packets.

## Follow a subscription across nodes

1. The client requests a source. Control resolves the publication and checks
   the subscription grant independently of the discovery result. A label or
   a previous lookup does not identify a live installation.
2. Controllers choose authorized adjacencies and reserve each direction.
   Regional TLS carries topology, discovery and ownership exchanges. A
   provisioned pair can use the small protected peer control lane. Neither
   control path needs a live media window to make progress.
3. A peer needs a verified pin and usable DTLS-SRTP exporter, agreed packet
   capabilities, a qualified path and an authorized live window. A handshake
   alone grants no media access. The full-size probe tests a 1,232-byte
   protected UDP datagram. A failed probe limits that path, not a sibling.
4. Each export is a subscriber. Each import is a publisher. A transit node
   can connect them even when the endpoints have no direct adjacency.
   [Hop boundaries](routing.md#peer-boundaries) retain the original parent,
   expiry and lineage. The writer checks both inbound and outbound authority.
5. The receiving endpoint projects the selected stream for its local carrier.
   Feedback and repair refer to actual emitted positions on that hop. They do
   not establish application delivery, membership or authority.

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

Route an admission attempt and its HTTP `Location` to the same node. Recovery
on another node requires fresh admission. Preserve the node's data directory
across restarts as described in [cluster configuration](../README.md#experimental-cluster-membership).

Use `//crates/pulsebeam-simulator:regional_path_histories` and
`//crates/pulsebeam-simulator:regional_discovery_reconnect` to check simulated
recovery. Installed-binary checks use `//release:regional_media_contract`.
These tests do not establish a fleet availability or capacity guarantee.
