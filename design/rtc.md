# RTC integration

## Policy stays outside transport

One connection owns negotiation, bindings, protocol timers, pacing, feedback,
repair and the irrevocable send commit. Transport owns ICE paths, protection
and replay. The caller owns source and layer selection, receiver continuity,
frame dependencies, keyframe recovery and playout. Protocol progress is explicit
and per connection. A due-now wakeup requires a bounded continuation, not a
busy loop on blocked sends.

## Native is independently composable

PulseBeam Native MUST remain independently usable as a caller-driven packet
engine. The host owns execution, I/O, time and scheduling.

Media processing MUST be composable. Applications MUST be able to send and
receive admitted packets without mandatory jitter buffering, frame assembly,
codecs or device integration.

Managed native SDKs and deterministic simulation MUST drive the same production
engine. Higher-level conveniences MUST preserve direct packet access and
explicit resource ownership.

This lets embedded applications, custom media pipelines and managed clients
share one implementation without imposing their execution or media processing
requirements on one another.

## Authentication and paths

Use fresh entropy per client association. DTLS requires handshake completion, the expected
fingerprint and a usable SRTP export before installing protection. Never log
key material. DTLS cipher choice does not select the SRTP profile.

Classify a shared UDP port by first byte and installed association. TURN
ChannelData wins overlapping ranges only for known TURN sources. Classification
is not authentication. Keep the original local/remote tuple and receive time
until consuming authenticated path evidence. Neither the latest input nor
connection establishment proves a route. Inter-router media requires a
[qualified Fabric path](cluster.md#regional-paths).

## Binding lifetime

Admission considers every offered section, including rejected and inactive
ones. Keep bootstrap snapshots immutable. Ongoing typed updates use declared
capabilities, not renegotiation. Compilation validates static constraints but
reserves nothing. The single runtime owner validates the complete change
against live identities and capacity before applying any of it. Fence revisions
and incarnations at the caller. Discovery is not typed admission.

Inactivation drops queued originals but preserves primary and repair indices.
It cannot retract committed bytes. Omission retires both declared and observed
identities, even if the MID is reused. Replacements need fresh SSRCs. Keep
pending storage charged until reclaimed. Never evict an identity or reset
indices to admit work under pressure.

## Writer acceptance and refusal

* Returning `Transmit` commits the send. Submit promptly; socket failure is
  local loss. Protocol and SCTP output keep this rule even in handoff mode.
* Protected media and Sender Reports returned as `Handoff` are not committed.
  Recheck the selected path, socket incarnation, deadline and grant before
  submission. Resolve the exact ID before polling again. Once submitted to an
  asynchronous writer, even a refused enqueue requires resolution. Withdrawal
  cannot stand in for the writer result.
* Only acceptance on the current path commits sent history and RTP flight
  bytes. Refusal or stale path earns no departure credit and cannot restore
  spent protection indices. Retry only a retained image before final resolution,
  never an accepted prefix. A successful write does not prove remote delivery.

The caller owns stream admission, socket incarnations, framing, and retirement.
RTC input/output carries socket tuples, not public flow IDs. Snapshot the chosen
socket incarnation when accepting output for adapter submission. Later output at
the same tuple does not authorize moving saved bytes to a different socket.

A pending or partially written frame MUST finish on its original socket or cause
that socket to close. Never drop a suffix and continue with a later frame, append
old bytes to a replacement stream, or feed stale closed-socket input into RTC.
The adapter MUST filter retired incarnations before receive and preserve any
required ordering around replacement. These are socket ownership obligations,
not an RTC registry or retry service.

## Numbering and timing

The caller supplies extended primary indices below 2^48. Gaps, wrap and late
holes are legal. Never reuse an admitted original index under the same sender
and key, even after discard. A rejected application write consumes no index.
RTC owns RTX and TWCC numbering. Address extensions by negotiated URI, not
wire ID. RTC supplies transport identity; the caller rewrites media semantics.
Absent extensions stay absent.

Preserve actual arrival through delayed processing. Use monotonic time for
feedback, not capture time or NTP. The caller supplies the current projection
for [Sender Reports](fabric-packet.md#time-across-relays). Receiver Reports
measure wrapping 32-bit sequence progress, not send count or playout.

## Data channel reuse

[Negotiated streams](resource-control.md#carrier-boundaries) are binary,
unordered and without retransmission. SCTP has independent congestion and
acknowledgment state. Do not credit RTP feedback for SCTP traffic.

`install_data_channel` accepts an exact explicitly identified negotiated config
with prepaid storage for channel state, resets and notifications. RTC owns waiting
through connection establishment and the previous SID's reset barrier. Its
association- and lifetime-fenced token is not an application resource reference.
Ordinary channel events wake the caller, which correlates actual state using
`data_channel_installation`; `Open { at }` records the runtime activation time.
`InstallationFailed` retains the exact token for a pre-admission terminal result,
without depending on an older physical occupant's callback eligibility. Stopped
associations reclaim pending requests and publish those facts in bounded turns.
Cancellation before admission releases the request; cancellation after admission
fences delivery while preserving the complete physical reuse barrier. Old tokens
cannot close a replacement. Pending work yields within existing SCTP service
quanta and cannot retain an unrelated ordered application command.

A close notification fences delivery, not SID reuse. Complete the reset and
receive-FIFO drain barrier first. Fence callbacks against the original lifetime.

## Evidence limits

A controlled native peer exercises whole-frame TCP interoperation, not partial
writes or stale sockets. Component RFC 8888 checks do not demonstrate a native
peer using that mode. Neither stored SDP nor native loopback proves browser
or Pion compatibility. RTC metadata alone cannot prove SFU selection, recovery,
or media quality. See [congestion control](congestion-control.md).
