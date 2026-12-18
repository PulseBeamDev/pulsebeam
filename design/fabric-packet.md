# Fabric and Link wire boundaries

A `FabricPacket` is an in-memory image, not a wire format. It holds a profile,
marker, low 32 bits of the source position, sampling timestamp, ordered extension
values and opaque payload bytes. The publication owns the extended position.
The installed output owns the projected sequence, SSRC and payload type.

## Link RTP

The authenticated window, not the endpoint negotiation, selects the Link
profile, SSRC, sequence range and extension mask. Only one position in the
aligned half-range may match a 16-bit sequence. Reserve room for the original
two-byte sequence on repairable primaries. RTX has a separate sequence space.
The [wire vectors](../crates/pulsebeam-core/src/fabric/wan/tests.rs) pin the
layout. Passing them does not establish association authority or DD context.

The marker is profile-specific. Topic endpoints interpret it as the end of a message. Fabric does not decode message fragments or exchange application receipts.

## Forwarding evidence

Extension support alone does not prove a packet is safe to discard. For a
descriptor-required encoding, validate Dependency Descriptors against the
source context and require them on every non-padding primary. Absolute Capture
Time is timing evidence, not an expiry deadline.

Video payloads keep their negotiated packetization: H.264 single NAL, STAP-A, or FU-A; VP8 and VP9 RTP payload descriptors; or AV1 RTP aggregation headers with OBU elements. Later spatial frames can share the same timestamp as the first. The marker terminates the transmitted picture; DD first and last flags delimit individual frames. A filtered projection preserves required ancestors and rewrites DD in the destination frame-number space rather than attaching a second descriptor.

## Time across relays

Relays preserve the encoding's wrapping RTP timestamp. Bind timing to the
source incarnation and sequence anchor. Missing or stale timing does not
invalidate media. Negotiate timing separately from the extension revision.

A continuous output epoch uses a fixed offset from canonical time. Label
the Sender Report's translated RTP timestamp and UTC/NTP value at the same
instant. Defer the report, not RTP, if UTC is unavailable. A publisher report
alone cannot establish absolute capture accuracy. Only qualified host clocks
can support that bound. Capture age and queue residence do not define playout.
