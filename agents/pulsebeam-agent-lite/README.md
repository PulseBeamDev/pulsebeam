# PulseBeam Lite

Use Lite to send and receive protected RTP in Rust when your application owns
the network, clock and encoded media. It does not capture, decode or render.
For a client that runs a WebRTC peer for you, use [Web](../pulsebeam-agent-web/README.md)
or [Native](../pulsebeam-agent-native/README.md).

## Build a packet client

From the workspace root:

```sh
./bazel build //agents/pulsebeam-agent-lite:packet_client
./bazel test //agents/pulsebeam-agent-lite:unit_tests //crates/pulsebeam:transport_conformance
```

[The example](examples/packet_client.rs) is a library. It imports only the
public Lite API. The conformance target runs a real edge and checks protected
traffic. See the [Linux host prerequisites](../../docs/build.md#required-linux-transport-host).

| Task | Example | Application responsibility |
| --- | --- | --- |
| Forward a primary immediately | `forward` | Map sampling time and supply a live destination sender |
| Release in order | `Ordered` | Poll on input and on the buffer deadline, even during silence |
| Receive encoded units | `Encoded` | Choose the payload format and handle discontinuities |
| Reassemble descriptor-framed pictures | `Pictures` | Supply valid dependencies and decode only complete output |
| Use an application codec | `packet_track`, `Samples`, `Planes` | Agree on the format and handle encoder feedback |

## Drive a connection

1. Drive the [shared Agent lifecycle](../pulsebeam-agent-core/README.md).
   Use `ClientAttempt::prepare` with fresh entropy for each generation. Report
   `LiteEvent::Prepared`, execute the HTTPS effects and correlate completions.
   Call `establish` for the matching answer. Keep the authenticated DTLS pin
   from HTTPS. Never learn it from the UDP path.
2. Wrap the session in `Bindings`. Pass the local and remote addresses,
   arrival time and datagrams to `receive_udp`. Drain `poll_output` within a
   bounded turn. Alternatively, use the supplied `udp` adapter. No SDP
   exchange or SCTP channel is needed.
3. For `Send`, write the entire protected datagram and report the local
   result with `Pending::complete`. Dropping the offer refuses it. For `Event`,
   handle resource control separately from `primary` and `feedback`. Consume
   borrowed views before advancing the pump. Continue after `Discarded`. On
   `Idle`, wait for input or the earliest connection, lifecycle or consumer
   deadline. Stop on `Closed`.
4. Authorize and install each direction before taking its scope from
   `live_target`. Use `sender(scope)` for one submission. Supply the sampling
   timestamp, payload, marker and negotiated metadata, not the output sequence
   or SSRC. Check `payload_budget` with the actual extensions for each packet.
   `ready` reserves a packet for submission or cancellation. A rejection
   returns the original packet. Submission is not a delivery receipt.
   Fence the old generation on replacement.

Use `ResourceControl::open_catalog` and `ResourceControl::catalog` for
discovery. Drive requests and replies with `Bindings::offer_control` and
`Bindings::receive_control`. For topics, drive the `message` stage yourself.
A Lite Agent accepts exact binding intent, but returns `Unsupported` for
managed catalog watches, subscription selectors and message reads or sends.

## Agree on an application format

Publish and subscribe as Data using the same case-sensitive label. Agree on
the codec by convention or out of band. The server does not interpret the
label as a codec. Choose 48,000 or 90,000 ticks/s (default 90,000). Clock rate
does not grant priority. Request low delay, refresh and metadata separately.
Whole-stream forwarding needs no frame prefix. Selective forwarding requires
a standard Dependency Descriptor on every non-padding primary. Absolute
Capture Time is timing evidence, not an expiry deadline.

For a Web or Native subscriber, set `OpaqueRequirements::portable_bytes`
before sending.
The SCTP leg carries at most 1,058 plaintext bytes per packet, possibly fewer.
UDP alone can use up to 1,232 bytes **including** protection, subject to path
limits. Neither number is a payload allowance. The budget accounts for RTP
headers, extension padding, projected descriptor templates and negotiated
repair. The edge does not split an oversized packet for a smaller leg.

Use the optional `message` stage only when both ends want topic framing and
delivery policy. Raw packets do not carry a message sequence or offset, and
the topic size limit does not limit an encoded picture.
