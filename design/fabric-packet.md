# Fabric and Link wire boundaries

A `FabricPacket` is an in-memory image, not a wire format. It holds a profile,
marker, 48-bit source position, sampling timestamp, ordered extension
values and opaque payload bytes. The publication owns the extended position.
The installed output owns the projected sequence, SSRC and payload type.

## One packet pipeline for audio, video and data

The fabric MUST use the same admission, forwarding, pacing, expiry and
repair rules for every payload type. Adapters own payload framing and
codec constraints. Routers use packet metadata and link state so that
adding an SDK convenience cannot require a new router path, control
record or per-reader state.

## Control latency independently of retransmission

Local time budgets bound how long queued packets, repairs and incomplete
units remain useful. A larger repair budget MUST NOT delay a ready primary.
A local deadline cannot establish end-to-end latency across other queues
and clocks.

The publisher controls whether a publication permits retransmission.
A hop may spend the remaining time on repair only when its binding and
capacity allow it. Permission MUST NOT extend a deadline. Time remaining
MUST NOT grant permission. The [fabric RFC](../rfcs/fabric.xml) defines
the wire fields, deadline checks and binding lifetimes.

## Keep application meaning outside the fabric

SDKs MAY offer ordering, retention or other local conveniences. Given
identical fabric inputs, changing those choices MUST leave router
decisions unchanged. A repaired packet establishes no application
receipt or promise of future delivery.

## Link RTP

The authenticated window, not the endpoint negotiation, selects the Link
profile, SSRC, sequence range and extension mask. Only one position in the
aligned half-range may match a 16-bit sequence. Reserve room for the original
two-byte sequence on repairable primaries. RTX has a separate sequence space.
The [wire vectors](../crates/pulsebeam-core/src/fabric/wan/tests.rs) pin the
layout. Passing them does not establish association authority or DD context.

Application messages use the common RTP path. A single packet can carry
a complete message without a Dependency Descriptor (DD). Fragmented
messages require DD boundaries, contiguous original positions and
satisfied dependencies. A separate message sequence or byte offset
would duplicate these coordinates. Relays do not assemble messages.

## Forwarding evidence

Extension support alone does not prove a packet is safe to discard. For a
descriptor-required encoding, validate Dependency Descriptors against the
source context and require them on every non-padding primary. Absolute Capture
Time is timing evidence, not an expiry deadline.

Video payloads keep their negotiated packetization. Spatial frames can
share a timestamp. The marker terminates the transmitted picture; DD first
and last flags delimit individual frames. A filtered projection preserves
required ancestors and rewrites DD in the destination frame-number space
rather than attaching a second descriptor.

## Time across relays

Relays preserve the encoding's wrapping RTP timestamp. Bind timing to the
source incarnation and sequence anchor. Missing or stale timing does not
invalidate media. Negotiate timing separately from the extension revision.

A continuous output epoch uses a fixed offset from canonical time. Label
the Sender Report's translated RTP timestamp and UTC/NTP value at the same
instant. Defer the report, not RTP, if UTC is unavailable. A publisher report
alone cannot establish absolute capture accuracy. Only qualified host clocks
can support that bound. Capture age and queue residence do not define playout.
