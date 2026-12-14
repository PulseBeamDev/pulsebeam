# pulsebeam-transport

Use `dtls_srtp::Transport` for an RTC endpoint and `dtls_srtp::wan::session::Session` for a managed peer. Both use [pinned DTLS associations](../pulsebeam-dtls/README.md) and protect RTP and RTCP. The host supplies sockets, receive observations and monotonic time.

## Select a transport profile

- **Endpoint:** `pulsebeam-rtc` supplies negotiated bindings and owns feedback policy, congestion control, pacing and SCTP. Transport selects ICE paths over UDP or passive TCP, checks replay and prepares protected output after admission. Preparation does not commit RTC flight history.
- **Peer:** Link supplies the expected peer fingerprint, role and exact path binding. Drive `tick` and `receive` and schedule `next_deadline()`. Authenticated key export and SRTCP capability exchange enable control. Media also needs a directional path lease and an active window. A full probe occupies 1,232 UDP payload bytes, including the 20-byte SRTCP trailer.

Report the actual socket outcome. Only a complete UDP submission counts as sent. A definite block can return prepared media for retry. Recheck its authority and deadline before submission. A successful write does not prove remote delivery.

## Share a UDP port

Use `classify` for first-byte classification, then dispatch by the installed tuple and association. TURN ChannelData wins the overlapping range only for a known TURN source. Classification never authenticates or provisions a peer.

Run these checks from the repository root:

```sh
./bazel test //crates/pulsebeam-transport:unit_tests //crates/pulsebeam-transport:shared_port_test //crates/pulsebeam-link:unit_tests
```

The loopback test runs two managed peers and WebRTC on one UDP socket. While one writer is blocked, the other peer delivers protected control and WebRTC delivers RTP. After the block, only fresh control reaches the stalled peer.
