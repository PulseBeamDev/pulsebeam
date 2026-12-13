# pulsebeam-transport

The host supplies sockets, receive timestamps, time and scheduling. Transport protects datagrams. Link owns routing, application encoding, caller queues and local fanout.

## Select a transport profile

- The default `datagram` feature exposes the native application service described
  below. It owns SCReAM, outer pacing and attempt feedback.
- The opt-in `dtls-srtp` feature exposes `dtls_srtp::Transport`: ICE-selected
  UDP/passive-TCP paths, authenticated DTLS, SRTP/SRTCP replay/protection and
  bounded prepared outputs. Use `default-features = false` when only this profile
  is needed. It does not own SDP, SCTP associations, RTP routing,
  RTCP feedback policy, congestion control or pacing. `pulsebeam-rtc` supplies
  negotiated facts and retains those connection-level responsibilities.

Both DTLS profiles use `pulsebeam-dtls::Association`. DTLS-SRTP prepares output
only after caller admission succeeds, and returns exact protected bytes and
identity/path metadata for the RTC send commit. It does not commit RTC flight
history or decide when media should be sent. The datagram service's socket
acceptance contract below is separate from RTC's commit-on-return contract.

## Drive a provisioned association

1. Pass a `Peer` to `Transport::new` with a fixed endpoint, local credential, trusted fingerprint for the remote certificate, role and feedback class. Sending never provisions a peer.
2. Call `start(Time, Instant)` with observations from the same host clock. Subsequently inject monotonic nanoseconds through `poll`.
3. Drive `poll(now, work_budget, send, receive)` and schedule `next_deadline()`. `needs_progress()` requires an immediate bounded continuation. Pass incoming UDP to `receive(source, bytes, observed)` only when `input_ready()` is true; `Busy` leaves input ownership with the host. Retain input in bounded per-peer queues, without blocking unrelated peers. A zero work budget advances the time fence without processing protocol work.
4. Keep the main application queue outside transport. Set demand with `set_demand`, then use non-reserving `admission()` before expensive encoding. `try_submit(context, payload, expires_at)` borrows input and copies at most one admissible frame. Rejection leaves ownership with the caller. Check `payload_capacity()` before choosing a payload size.
5. The `send` callback must report actual nonblocking socket submission. Only `Accepted { bytes }` matching the complete UDP payload commits outer flight accounting. DTLS discards rejected or short outputs. Accepted outputs are never replayed. A batching host must report only its accepted prefix.
6. Consume authenticated datagrams in the receive callback. Receipt is recorded before invoking it, even when the application drops the data. Callbacks get the original injected monotonic/wall observations; absent wall observations stay `None`. Close explicitly or drop the engine when the provisioning owner retires it. Fence old host input and application bindings before reconnecting.

`Time` and `expires_at` are local monotonic nanoseconds. Never serialize an absolute local expiry as a remote deadline. Poll with the current host time before admission. Transport checks expiry at admission and again before socket submission. It cannot guarantee remote delivery before expiry or revoke submitted traffic.

## Shared UDP ports

The host owns the UDP socket and explicit peer/association dispatch. `classify` implements RFC 9443 first-byte classification. TURN ChannelData wins the overlapping byte range only for an explicitly known TURN source. Multiple DTLS usages still need tuple/association context. Classification never authenticates or provisions a peer.

The shared-port smoke test runs two pinned DTLS associations and a WebRTC connection on one UDP socket. While one writer refuses output, the other association and WebRTC continue to deliver packets. When the writer resumes, only fresh data can reach its peer.

## Preserved application framing

The DTLS profile remains certificate-pinned DTLS 1.3 without PSK, CID, migration or application 0-RTT. Its 1200-byte protected UDP limit and conservative 64-byte security allowance retain a **1126-byte application payload limit**, plus the opaque four-byte context. There is no fragmentation, reassembly, application retransmission or ordering service.

The authenticated data plaintext remains:

```text
version=1 | kind=0 | application context[4] | attempt u32 BE | payload
```

Link places its receiver-issued route key in that context; transport neither interprets it nor depends on Link. Feedback keeps its bounded `version=1, kind=1` base/generation/status encoding. Attempt unwrapping, association fencing and feedback validation stay transport-owned. Byte-exact fixtures pin the old framing, while Link tests retain routing, fanout, local-overload, reconnect and sequence-wrap coverage.

## Validate changes

Run owner checks from the repository root:

```sh
./bazel test //crates/pulsebeam-transport:unit_tests //crates/pulsebeam-transport:shared_port_test //crates/pulsebeam-transport:format //crates/pulsebeam-transport:clippy //crates/pulsebeam-link:unit_tests
```

Unit tests cover both features, including the moved ICE, SRTP/replay and
prepared-output tests. The RTC owner retains the real history-admission proof
and native media/channel interoperability tests. Bazel's `dtls_srtp` library
builds the RTC-only profile without the datagram controller.

The crate tests and native smoke are registered in `//:fast`; formatting and lint checks are in `//:check`. Deterministic tests exercise production engines with injected time. The single loopback smoke covers actual UDP/demux behavior without browser automation or sleeps. See the [contributor testing contract](../../docs/build.md#testing-contract).
