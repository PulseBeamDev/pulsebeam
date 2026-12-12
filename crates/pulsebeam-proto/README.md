# `pulsebeam-proto`

Protobuf wire definitions and generated Rust types for reliable signaling over
PulseBeam data channels. The crate also owns reserved RTP extension identifiers
and stable signaling topic names.

Edit the files in `proto/`, not generated output in `OUT_DIR`. Wire changes
must account for every producer and consumer before switching endpoints.

HTTP bootstrap selects `pulsebeam.media.v1` once. For Lite and WebRTC resource
control, pass one authenticated RTP payload and the binding's payload budget to
`state::datagram::Request::decode` at the edge or `Response::decode` at the
client. The first field selects one message type. The whole payload must be
canonical Protobuf, at most 1,024 bytes and within budget. Unknown, duplicated
or conflicting fields invalidate the packet before any state change.

On the ordered QUIC lane, each State batch is one raw protobuf
`ClientStateBatch` or `ServerStateBatch`,
with no encoding prefix or compression. `state::codec` enforces 1..4,096 bytes
and at most 16 resource records, with structural preflight before generated
decoding. Use `encode_client`/`decode_client` for owned desired proposals and
execution reports, and `encode_server`/`decode_server` for authoritative
observations. Their record
types share resource values, not an envelope that permits either direction.
`state::validation::validate_spec` checks resource configuration separately:
a valid desired envelope with an invalid configuration requires a scoped
rejection, not a malformed-frame failure. Connection owners enforce revision
history, immutable identity, capabilities and authorization.

## Extensible RTP descriptions

`CodecFormat` carries a lowercase MIME type, clock rate, optional channel count,
and named FMTP parameters. Feedback and header extensions use their transport
names and URIs, not a closed wire enum. Descriptions retain unknown parameters
and formats; validation does not grant transport or decoder support. Structural
RTP validity does not select congestion control. The current RTC backend requires
`transport-cc` feedback and a supported transport-wide CC extension before
installing either a publication or a subscription; there is no silent fallback.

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
The owner unit suite runs the default codec tests and the dedicated
`:wire_contract` test. The latter checks literal State marker direction and the
JSON bootstrap surface without rerunning the default suite with the JSON feature.
JSON parsing does not replace capability validation or the HTTP owner's
body limits and whole-document duplicate-key enforcement. There is no JSON
state-batch codec.

This pre-release structural cutover retains `pulsebeam.media.v1` and requires
coordinated endpoint updates. Subsequent additive optional descriptions can evolve
without another structural cutover. In ordered State batches, unknown protobuf fields,
including nested fields, are discarded during decoding and are not preserved
by re-encoding.
Only safely ignorable descriptions may rely on this behavior. A requirement
whose omission would be unsafe, such as mandatory encryption, needs explicit
negotiated support before use; adding an optional field is not negotiation.
Unsupported profiles are rejected during HTTP bootstrap.

## Catalog reads

`state::datagram` encodes catalog requests and results separately from State
batches. A result echoes the exact query and request and carries whole records
from one view revision, an opaque continuation or explicit completion, or a
failure. The server rechecks current Discover authority and owner coverage for
each page. Only explicit completion establishes absence. A lost response or
invalid continuation does not establish absence. Catalog reads do not own
forwarding resources or grant permission to subscribe.

## Prepared media reception and failure

`SubscriptionSpec` carries the literal `source_room` admission domain together
with the opaque canonical source `track_id`, expected kind, and complete RTP or
SCTP binding after successful local platform preparation. The room is immutable
for that receiver lifetime and is never inferred from the track ID or subscriber
membership. RTP bindings contain independently allocated receive identities and
negotiated codec/PT, extension, and RTCP maps, never copied publisher demux
coordinates. The source descriptor supplies its admitted codec envelope; HTTP
capabilities supply server support.

The server authorizes the exact source and validates its format, binding,
identity conflicts and limits before admitting the configuration. It confirms the
accepted resource and can forward without another installation acknowledgment.
There is no server-authored receive plan or `Preparing` phase. Bindings remain
immutable for their owned lifetime. A new source incarnation requires a fresh
receiver and binding, not silent active-binding retargeting.

Local readiness follows successful platform description completion and current
generation/operation/owner correlation. It does not require packet arrival,
frames, unmuting or exhaustive receiver readback. Application-visible readiness
also requires authoritative server acceptance and the current receiver lifetime.

A later local receiver failure uses `ClientStateRecord.execution.failure`. A
record cannot contain both `desired` and `execution`. Failure reports use the
same connection-wide monotonic input clock, with a revision later than the owned
reference; they do not advance the desired `evaluated_revision` or replace its
accepted specification. A rejected settings proposal cannot hide an independent
execution failure. Failure closes forwarding and demand for that lifetime;
settings or source availability cannot revive it. Withdrawal and physical
cleanup retain the existing authorization, source and retirement fences.

## Enumeration and DATA bindings

The server's `initial_complete` marker means every initially visible key has
been represented. It is not an atomic snapshot, a batch acknowledgment, latest
desired-state convergence or evidence that an undiscovered source has ended.
Apply records before observing the marker.

Exchange payloads only after DATA v1 negotiation and confirmation of the exact
source and payload binding. SCTP carries one binary DATA record per message.
Reliable control is separate from payload records and reports per-unit outcomes;
it does not guarantee ordering across units.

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
