# Identity and admission

## Scope follows meaning, not representation

* An `Id` names an entity within its scope even if used for lookup. Preserve
  application spelling and case. Rooms are project-scoped and participants
  room-scoped. Neither name is a routing destination or production log ID.
* An `Address` names placement and may cross nodes. A service-local `Handle`
  names a live incarnation. A private `Key` has no independent identity,
  logging or routing contract.
* A server-minted `ConnectionId` names one physical incarnation. Replacing it
  requires a new runtime. A `PublicationId` survives disabling, not retirement
  and republication. Neither ID is derived from a logical name or media kind.
* For [migration](service-ownership.md#move-a-live-service) use the service
  lifetime ID, not a worker, connection or [socket binding](routing.md#socket-binding-lifetime).

## Admission is not discovery

Control owns authorization and declarations. WHIP/WHEP admit media from SDP
and treat the returned Location as opaque. State uses SDP for transport and
declarations for media. Installed MID and channel ownership, not the bootstrap
protocol, govern dispatch. Expiry fences negotiated ingress too.

Route WebRTC and Native creation retries and Location to the original node.
Reuse the UUID, token and body after uncertain completion. A pending retry
cannot install twice; a retained success replays without extending authority
or displacing a successor. Renewal requires the current authorization ETag.
Another node requires fresh admission.

Control datagrams can be lost. An identical retry MUST NOT repeat installation.
Loss of a required execution fact terminates only that connection. Make room
for the terminal notice by discarding an unsent ordinary reply on cutoff.

The admission model distinguishes the logical incumbent, candidate reservation,
fresh peer views and physical cutoff for the exact attempt and predecessor.
It does not establish receipt parsing, cryptography, timing, distributed
liveness or delivery.
