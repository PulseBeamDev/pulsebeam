# pulsebeam-transport

Caller-driven secure transport for provisioned Link datagrams and WebRTC. The
host owns UDP, receive timestamps and scheduling. The Link datagram transport
owns DTLS protection, attempt identity, bounded feedback history, SCReAM and
pacing. Link owns routing, application encoding, caller queues and local fanout.

## Select a transport profile

- The default `datagram` feature exposes the native application service described
  below, using certificate-pinned DTLS 1.3.
- The opt-in `dtls-srtp` feature exposes `dtls_srtp::Transport`: ICE-selected
  UDP/passive-TCP paths, authenticated DTLS, SRTP/SRTCP replay/protection and
  bounded prepared outputs. Use `default-features = false` when only this profile
  is needed. This transport does not own SDP, SCTP associations, RTP routing,
  RTCP feedback policy, congestion control or pacing. `pulsebeam-rtc` supplies
  negotiated facts and retains those connection-level responsibilities.

Both DTLS profiles use `pulsebeam-dtls::Association`. DTLS-SRTP prepares output
only after caller admission succeeds, and returns exact protected bytes and
identity/path metadata for the RTC send commit. It does not commit RTC flight
history or decide when media should be sent. The datagram service's socket
acceptance contract below is separate from RTC's commit-on-return contract.

## Drive a provisioned association

1. Construct a `Peer` with a fixed endpoint, local credential, intended peer's
   certificate fingerprint, role and feedback class. For canonical Fabric
   images, provision a `FabricPeer` with the required path capabilities.
   Pass it to `Transport::new`. Sending never provisions a peer.
2. Call `start(Time, Instant)` with observations from the same host clock.
   Inject monotonic nanoseconds through `poll`; schedule `next_deadline()`.
   `needs_progress()` requests an immediate bounded continuation. Pass incoming
   UDP to `receive(source, bytes, observed)` only when `input_ready()` is true.
   Retain busy input in a bounded per-peer queue. A zero poll budget advances
   the time fence without processing protocol work.
3. Keep application queues outside transport. Set demand with `set_demand`
   and use non-reserving `admission()` before encoding. Check
   `payload_capacity()`, then call `try_submit(context, payload, expires_at)`.
   The call borrows input and copies at most one admissible frame.
4. Report actual nonblocking socket submission through the send callback.
   Only `Accepted { bytes }` matching the complete UDP payload commits flight
   accounting. Rejected or short outputs are discarded. A batching host must
   report only its accepted prefix.
5. Consume authenticated datagrams in the receive callback. Receipt is recorded
   before invoking it even if the application drops the data. The callback
   receives original monotonic and wall observations; absent wall observations
   stay `None`. Reconnection creates a new association and must fence old input
   and bindings.

`Time` and `expires_at` are local monotonic nanoseconds. Do not serialize a local
expiry as a remote deadline. Transport checks expiry before admission and
immediately before socket submission. This does not promise remote delivery
before expiry or revocation of already submitted traffic.

`Transport::health()` reports staging size and age, flight accounting, the first
terminal reason, and nominal and pushback-adjusted payload-rate guidance. The
rate fields are not estimates of physical throughput. `NetworkClass` changes
feedback cadence only.

## Shared UDP ports

The host owns the UDP socket and peer dispatch. `classify` implements RFC 9443
first-byte classification. TURN ChannelData wins the overlapping byte range only
for a known TURN source. Multiple DTLS usages still need tuple and association
context. Classification never authenticates or provisions a peer.

The loopback smoke runs two DTLS Link associations and the production WebRTC
connection on one server UDP socket. It checks that rejected output on one Link
association does not delay the other association or WebRTC SRTP, and that the
affected association can send fresh work afterward. The SFU's existing listener
configuration is unchanged.

## Preserved application framing

The DTLS profile remains certificate-pinned DTLS 1.3 without PSK, CID, migration or application 0-RTT. Its 1200-byte protected UDP limit and conservative 64-byte security allowance retain a **1126-byte application payload limit**, plus the opaque four-byte context. There is no fragmentation, reassembly, application retransmission or ordering service.

The authenticated data plaintext remains:

```text
version=1 | kind=0 | application context[4] | attempt u32 BE | payload
```

Link places its receiver-issued route key in that context; transport neither interprets it nor depends on Link. Feedback keeps its bounded `version=1, kind=1` base/generation/status encoding. Attempt unwrapping, association fencing and feedback validation stay transport-owned. Byte-exact fixtures pin the framing. Link tests cover routing, fanout, local overload, reconnection and sequence wrap.

## WebRTC/UDP comparison

The [corpus uplink comparison](./experiments/README.md) uses native q/h/f senders
into production RTC and Rust SCReAM over direct DTLS/UDP. The arms share an
experimental decoder and presentation pipeline. The experiment does not
qualify camera workloads, physical display latency or production parity.

## Validate changes

Run owner checks from the repository root:

```sh
./bazel test //crates/pulsebeam-transport:unit_tests //crates/pulsebeam-transport:experiment_controls //crates/pulsebeam-transport:shared_port_test //crates/pulsebeam-transport:format //crates/pulsebeam-transport:clippy //crates/pulsebeam-link:unit_tests
```

Unit tests cover both features, including the moved ICE, SRTP/replay and
prepared-output tests. The RTC owner retains the real history-admission proof
and native media/channel interoperability tests. Bazel's `dtls_srtp` library
builds the RTC-only profile without the Link datagram service.

The crate, experiment correctness controls and native smoke are registered in `//:fast`; formatting and lint checks are in `//:check`. Deterministic tests exercise production engines with injected time. The single loopback smoke covers actual UDP/demux behavior without browser automation or sleeps. See the [contributor testing contract](../../docs/build.md#testing-contract).
