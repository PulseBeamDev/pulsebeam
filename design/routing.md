# Packet routing

A packet follows an installed publication and subscriber grant. The controller
resolves names, permissions and subscription intent when these change. Packet
processing does not look up a room, a route to another worker or a service's
current placement.

## Install a publication and its subscribers

1. The controller admits a track for a specific publisher connection in a
   project and room. The catalog revision at admission identifies this
   publication lifetime inside the node. Later catalog changes do not change
   that lifetime.
2. Discovery can identify a source but cannot grant delivery. The controller
   binds a receive reference to one publication lifetime. It reconciles enabled,
   authorized targets with existing grants. Withdrawal closes a grant before
   queued changes reach the endpoint. Disabled references still learn when the
   publication ends.
3. The publishing endpoint reports the installed encoding and its Fabric source.
   For a peer import, Link supplies the source for an authenticated receive
   window. A transit demand can retain the import without granting any local
   viewer access.
4. The receiving endpoint installs the source, its sink and the exact grant
   together. WHEP can take a whole base encoding. A selected receiver needs
   dependency evidence for its target.
5. The publication service accepts or refuses each encoding match. An enabled
   receiver needs a current installation and at least one live match of its own.
   Losing its last match wakes the endpoint even if no packets follow. Another
   receiver's match cannot keep this receiver ready.

A change names the affected
connection and publication lifetime. A later publication cannot inherit a
queued withdrawal just because a key or SSRC matches.

## Follow a packet

The socket owner classifies input and offers it to the endpoint inbox.
The endpoint authenticates and normalizes RTP, including repair, before
publishing an immutable packet. Opaque formats retain their negotiated clock,
metadata and payload bytes. The publication service shares the payload across
viewers and owns history and the fanout cursor. A match installed after the actor first observed a packet cannot
receive it. A blocked sink can lose its copy without blocking other viewers.

Each output applies its own selection, sequence projection, extension layout
and admission budget. The writer checks authority again at submission.
Admission is not a successful write, and a write is not proof of application
delivery. Repair uses the emitted position and its original source, not the
current occupant of a reused binding.

## Socket binding lifetime

The controller assigns a fresh 64-bit serial for every reservation, even on
a failed installation. The serial and pinned socket index form a binding.
UDP and ICE-TCP read the same binding from the ICE username fragment. Only
the socket's live binding can select an endpoint inbox. Retiring an old
binding cannot remove a replacement, even if both used the same flow.

UDP affinity includes both the source and destination address. A batch that
lands on another socket owner can be forwarded to the owning inbox.
Authentication of a flow must still refer to the installed connection.
ICE-TCP hands off the accepted stream once. The socket owner retains the
framing cursor across partial writes.

UDP handoff preserves source, destination, arrival and ECN. Settle only the
submitted prefix of a protected batch. Endpoint close waits for outstanding
writes before binding retirement.

TCP input permits follow deferred frames. Close the flow on queue overflow
instead of dropping a middle frame. Cancellation preserves partial reads;
an empty frame is not EOF. A failed or cancelled write may have sent a prefix,
so retire the flow. Drain must progress even with all input slots occupied.

## Peer boundaries

A peer window binds a source and direction to a live association. Link exports
projected RTP and imports authenticated packets as a publisher. A relay must
hold both the ingress authority and its own outgoing grant. Replacing a
parent cannot renew the authority of packets already held for that parent.

Media uses SRTP. Feedback and small peer control messages use SRTCP.
Regional stream control uses TLS. Local handles never cross the network.
