# `pulsebeam-core`

Portable protocol and media helpers shared by the PulseBeam server, clients,
and simulator. It contains Dependency Descriptor and Video Layers Allocation
decoding, H.264 and simulcast helpers, canonical server identity and authentication
types, the public single-project key registry, framing and HTTP client values.
[Runtime](../pulsebeam-runtime/README.md) owns TCP listeners and HTTP serving.
Shared ID/key codecs come from
[`pulsebeam-auth`](../pulsebeam-auth/README.md), with existing core type paths
preserved. Participant-JWT generation belongs to the Rust server SDK; core does
not depend on an SDK. Development-token orchestration belongs to the CLI and
test fixtures, not core.

The crate must remain independent of the server's execution runtime. Types here may
be used on either side of the wire, so parsing must validate hostile input and
avoid assumptions tied to one executor or operating system.

## Fabric packet layout and timing

Use the [FabricPacket reference](docs/fabric-packet.md) to check a Link RTP
projection against the installed window. Local consumers share an in-memory
image. Endpoint bindings use their negotiated RTP layouts.

The sampling clock belongs to the encoding. Opus uses 48 kHz and stock video
uses 90 kHz. Opaque tracks can use either rate. RTP timestamps wrap modulo
2³². A relay preserves the sampling timestamp rather than converting it to
its own clock. The sender binds timing context to the source incarnation and
sequence anchor in ownership control. A missing or stale timing reference is
not a reason to discard an otherwise valid packet.

On endpoint egress, a continuous output epoch uses a fixed RTP offset from
canonical time. A Sender Report uses one instant for both the translated RTP
timestamp and its UTC/NTP label. An unavailable UTC label defers the report
without stopping RTP. Capture age and queue residence are not presentation
time; browsers and Native receivers still own playout.

## Fabric peer requirements

The authenticated capability and 17-byte window tuple carry the timing
revision separately from the extension registry revision. A capability
agreement does not authorize media. Sending or receiving also requires a
qualified path and a live window for the correct association and direction.

For qualified absolute timing, run the server nodes with disciplined, unsmeared
Linux UTC and TAI clocks and a current IANA `leap-seconds.list`. For embedded
nodes, configure this with `NodeBuilder::host_utc_policy`. Attest unsmeared UTC
only when the host discipline is configured for it. An unqualified reference
can forward media but must not be used as a bound on absolute capture error.

Run `./bazel test //crates/pulsebeam-core:unit_tests` for focused work and root `./bazel test //:test`
gate for changes consumed by the full stack.
