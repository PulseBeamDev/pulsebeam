# PulseBeam Agent Core

The Web and Native SDKs share these delivery and reception contracts.
See [client ownership and recovery](../../design/client.md) for the shared agent lifecycle.

## Packet and message delivery

Choose packet handles when the application owns encoding, loss handling and
framing. Choose topics to receive complete messages. Both use `TrackKind::Data`
permissions and literal, case-sensitive labels. Neither consumes a camera or
microphone slot. A catalog result describes admitted packet capabilities, not
a codec agreement or a grant to subscribe.

`PacketEvent::Ready` reports the negotiated clock, packet ceiling and required
metadata. `Primary` carries the extended position, arrival time and payload.
`Write` reports local host acceptance or refusal. Reports, refresh and BYE are
separate events. The portable ceiling includes the RTP header,
extensions and application bytes. See [Lite packet budgets](../pulsebeam-agent-lite/README.md#agree-on-an-application-format).

Only `message` interprets the ten-byte topic prefix: a network-order 64-bit
message sequence and 16-bit byte offset. Each message uses one 90 kHz
sampling timestamp and a final marker. Empty messages have offset zero and
the marker set. A message can contain up to 65,536 application bytes. Neither
a missing pre-join prefix nor silence after the last complete message proves
loss. A proven unrecoverable gap ends the affected Reliable reader, is
reported to Unreliable readers and can be superseded for Latest readers.
There is no whole-message retransmission or remote receipt.

## Prepared reception

Core owns receive policy and chooses within the exact source format and the
server's advertised support. Native and Web adapters prepare the local receiver
through the existing per-peer SDP executor before Core submits its complete RTP
binding. Bootstrap HTTP capabilities describe server support, not an installed
endpoint receiver.

Successful description completion establishes local configuration, correlated to
its generation, operation and owner. Core then requests admission. The server
validates source compatibility, authorization, identities and limits. On
`Waiting`, Core keeps the prepared receiver and its readers but suspends
delivery. A current `Live` result restores the same binding without preparing
it again. A lost route can return to `Waiting` without ending the publication.

Configured and receiving are distinct: packets, frames and track unmuting are
observations, not prerequisites for forwarding. Exhaustive parameter readback is
not a readiness gate. Later receiver failures remain scoped execution reports,
independent of application intent and desired settings evaluation.

Cancellation retains actual applied identity history. Hosts retain owned
transceivers and tracks until stop/description repair completes. New source
incarnations require fresh receiver lifetimes, never silent retargeting.
See the [wire receive contract](../../crates/pulsebeam-proto/README.md#prepared-media-reception-and-failure).
