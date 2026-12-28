# Identity and admission

## Scope follows meaning, not representation

* An `Id` names an entity within its scope even if used for lookup. Preserve
  application spelling and case. A room is a project namespace, not a
  membership boundary. A participant ID names a subject within a project,
  not a connection. Neither name is a routing destination or production log ID.
* An `Address` names placement and may cross nodes. A service-local `Handle`
  names a live incarnation. A private `Key` has no independent identity,
  logging or routing contract.
* A server-minted `ConnectionId` names one physical incarnation. Replacing it
  requires a new runtime. A `PublicationId` survives disabling, not retirement
  and republication. Neither ID is derived from a logical name or media kind.
* For [migration](service-ownership.md#move-a-live-service) use the service
  lifetime ID, not a worker, connection or [socket binding](routing.md#socket-binding-lifetime).

## Admission is not discovery

App MUST authorize the room and complete predicate of each operation. A
bootstrap room supplies a default address, never membership or rights.
Applications own presence. Multiple connections for one participant MAY publish
at the same logical address. Each publication MUST have a fresh UUID; retiring
one MUST NOT withdraw another or retarget an exact binding.

WHIP/WHEP negotiate media from SDP and treat the returned Location as opaque.
State uses SDP for transport and
declarations for media. Installed MID and channel ownership, not the bootstrap
protocol, govern dispatch. Expiry fences negotiated ingress too.

Route WebRTC and Native creation retries and Location to the original node.
Reuse the UUID, token and body after uncertain completion. A pending retry
cannot install twice; a retained success replays without extending authority.
A fresh attempt MUST authenticate independently and MUST NOT displace a live attempt.
Renewal requires the same principal, exact owner and current authorization ETag.
Another node requires fresh admission.

Control datagrams can be lost. An identical retry MUST NOT repeat installation.
Loss of a required execution fact terminates only that connection. Make room
for the terminal notice by discarding an unsent ordinary reply on cutoff.
