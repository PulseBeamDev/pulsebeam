# `pulsebeam-proto`

Protobuf wire definitions and generated Rust types for PulseBeam resource
control and discovery. Use the negotiated RTP extension map for each direction.
For WebRTC resource control, use the channel ID and label defined in
[`pulsebeam_core::rtp_wire::resource`](../pulsebeam-core/src/rtp_wire/resource.rs).

Edit the files in `proto/`, not generated output in `OUT_DIR`. Wire changes
must account for every producer and consumer before switching endpoints.

HTTP bootstrap selects `pulsebeam.media.v1` once. For Lite and WebRTC resource
control, pass one authenticated RTP payload and the binding's payload budget to
`state::datagram::Request::decode` at the edge or `Response::decode` at the
client. The first field selects one message type. The whole payload must be
canonical Protobuf, at most 1,024 bytes and within budget. Unknown, duplicated
or conflicting fields invalidate the packet before any state change.

Validate resource configuration separately from the envelope. Reject an
unsupported configuration for that intent without changing a live binding.

## Extensible RTP descriptions

`CodecFormat` carries a lowercase MIME type, clock rate, optional channel count,
and named FMTP parameters. Feedback and header extensions use their transport
names and URIs, not a closed wire enum. Descriptions retain unknown parameters
and formats; validation does not grant transport or decoder support. Structural
RTP validity does not select congestion control. Apply the feedback and
extension map negotiated for that direction.

Opaque Data selects a packet profile, not a `CodecFormat`. Its clock is 48,000
or 90,000 ticks per second. Neither the clock nor a literal track label grants
media permissions or priority. Lite reserves payload types 126 and 127 for
control. A WebRTC payload binding uses an unordered SCTP stream distinct from
control, a primary SSRC and a separate RTCP reporter SSRC. The topic layer
uses whole-stream 90,000 Hz profiles on both carriers.

Discovery reports the admitted clock, scheduling, descriptor and capture-time
support, required metadata and refresh capability without disclosing the
binding. A topic delivery hint enables automatic topic readers. It neither
identifies the channel nor grants permission to subscribe.

Use the explicitly advertised capability intersection and actual engine
observations before installing media. Unsupported resources fail locally without
changing accepted resources. Omission keeps its defined meaning, and established
bindings do not change because unrelated capabilities change.

The optional `json` feature adds generated Serde support for HTTP bootstrap
`RtpCapabilities`, its referenced types, and `DataDelivery` enum-name lists.
Fields serialize with their protobuf snake_case names; optional zero/false
values retain presence. Unknown optional JSON fields are skipped; malformed known
fields and duplicate known fields are still rejected. This feature requires `std`;
default builds retain the
`no_std` surface. The Bazel `pulsebeam-proto-json` target selects this feature.
The owner unit suite checks resource datagrams and configuration. The
`:wire_contract` test checks JSON bootstrap without rerunning the default suite
with the JSON feature. JSON parsing does not replace capability validation or
the HTTP owner's body limits and whole-document duplicate-key enforcement.

## Catalog reads

Catalog queries and resource intents use distinct datagrams. A result echoes
the exact query and request. Each page carries whole records from one view
revision. Follow the opaque cursor until explicit completion. Only completion
establishes absence.

The edge rechecks Discover authority and owner coverage for each page. If a
required owner has no admitted boot, the edge returns `CoverageUnavailable`
without rows or a cursor. Discard the old cut and retry from the head. Catalog
reads do not own forwarding resources or grant permission to subscribe.

## Prepared media reception and failure

`SubscriptionSpec` carries the literal `source_room` admission domain together
with the opaque canonical `publication_id`, expected kind, and complete RTP or
SCTP binding after successful local platform preparation. The room is immutable
for that receiver lifetime and is never inferred from the track ID or subscriber
membership. RTP bindings contain independently allocated receive identities and
negotiated codec/PT, extension, and RTCP maps, never copied publisher demux
coordinates. The source descriptor supplies its admitted codec envelope; HTTP
capabilities supply server support.

The server authorizes the exact source and validates its format, binding,
identity conflicts and limits before admitting the configuration. For an
enabled subscription, `Waiting` confirms the binding but says its exact route
is unavailable. A newer `Waiting` can supersede `Live`. Keep the receiver and
continue checking the same request. Only a current `Live` for that binding
restores readiness. Ignore older versions. Recovery needs no second installation
acknowledgment. A new source incarnation requires a fresh receiver and binding.

Local readiness follows successful platform description completion and current
generation/operation/owner correlation. It does not require packet arrival,
frames, unmuting or exhaustive receiver readback. Application-visible readiness
also requires a live route for the current receiver lifetime.

A successful source lookup does not prove receiver installation. Report local
preparation or execution failure against the affected lifetime. A later source
incarnation must pass its own lookup, authorization and preparation checks.

## Unsupported receive settings

The server evaluates each resource independently. An unsupported configuration
rejects that resource's evaluated target without replacing its accepted value,
rewriting client desire or rolling back unrelated resources. Rejection does not
settle a newer target and is distinct from malformed-wire or fatal transport
failure.

Receivers use their WebRTC implementation's default buffering. Receive
options do not signal playout bounds.

Run `./bazel test //crates/pulsebeam-proto:unit_tests` for focused verification,
then the root `./bazel test //:check` and `./bazel test //:test` gates.
