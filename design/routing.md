# Packet routing

A packet follows an installed publication and subscriber grant. App scopes
authorized interests; Fabric resolves them as declarations change. Packet
processing does not look up a room, a route to another worker or a service's
current placement.

## Install a publication and its subscribers

1. App admits a track for a specific publisher connection in a project and
   room. Its UUID is independent of catalog revisions and hop-local declarations.
2. A watch MUST NOT read values, install a binding or create demand. Incomplete
   discovery and route loss MUST NOT imply retirement. Overlapping subscriptions
   share delivery only for the same consumer and publication. Final release
   ends that demand independently of any watch.
   Revocation MUST fence local use, including queued work, without waiting for
   discovery or remote acknowledgement.
3. The publishing endpoint reports the installed encoding and its Fabric source.
   A receiver assigns a binding only for nonzero Demand. Transit can
   retain the import without granting any local viewer access.
4. The receiving endpoint installs the source, its sink and the exact grant
   together. WHEP can take a whole base encoding. A selected receiver needs
   dependency evidence for its target.
5. The publication service accepts or refuses each encoding match. An enabled
   receiver needs a current installation and at least one live match of its own.
   Losing its last match wakes the endpoint even if no packets follow. Another
   receiver's match cannot keep this receiver ready.

A queued withdrawal is scoped to the affected connection and publication
lifetime, even when a subsequent publication reuses a key or SSRC.

## Follow a packet

The socket owner classifies input and offers it to the endpoint inbox.
The endpoint authenticates and normalizes RTP, including repair, before
publishing an immutable packet. Opaque formats retain their negotiated clock,
metadata and payload bytes. The publication service shares the payload across
viewers and owns history and the fanout cursor. A match installed after
the actor first observed a packet cannot receive it.

Each output applies its own selection, sequence projection, extension layout
and admission budget. Recheck authority at [writer submission](rtc.md#writer-acceptance-and-refusal).
Repair uses the emitted position and its original source, not the current
occupant of a reused binding.

## Socket binding lifetime

The controller assigns a fresh 64-bit serial for every reservation, even on
a failed installation. The serial and pinned socket index form a binding.
UDP and ICE-TCP read the same binding from the ICE username fragment. Only
the socket's live binding can select an endpoint inbox. Retiring an old
binding cannot remove a replacement, even if both used the same flow.

UDP affinity includes both the source and destination address. A batch that
lands on another socket owner can be forwarded to the owning inbox.
Authentication of a flow MUST still refer to the installed connection.
ICE-TCP hands off the accepted stream once. The socket owner retains the
framing cursor across partial writes.

UDP handoff preserves source, destination, arrival and ECN. Settle only the
submitted prefix of a protected batch. Endpoint close waits for outstanding
writes before binding retirement.

TCP input permits follow deferred frames. Close the flow on queue overflow
instead of dropping a middle frame. Cancellation preserves partial reads;
an empty frame is not EOF. A failed or cancelled write may have sent a prefix,
so retire the flow. Drain MUST progress even with all input slots occupied.

## Peer boundaries

The Fabric member owns peer sessions. Use mutually authenticated TLS for
ordered control and its session exporter for SRTP media and SRTCP reports
and feedback. Local handles never cross the network.

Observation MUST NOT request media. Combine authorized selections per
publication and send Demand to one eligible supply. A relay MUST recheck the
input declaration, session, output binding and current selection before
protection. Retire the old supply before installing its replacement. Preserve
original-position admission history for continuing outputs, not queued work
from the old parent. A new route is not evidence of decoder loss.
