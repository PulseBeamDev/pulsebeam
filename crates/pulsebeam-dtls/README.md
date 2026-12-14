# PulseBeam DTLS

Use `Association::dtls_srtp` for WebRTC and Lite endpoints. Use `Association::fabric_wan` for a managed peer. Both require a certificate pin and an authenticated SRTP exporter. The caller supplies time, I/O and the selected peer path.

## Authenticate a peer

Generate a `LocalIdentity` or import a DER certificate and matching P-256 PKCS#8 key with `LocalIdentity::from_der`. Distribute the SHA-256 `fingerprint()` of the entire DER leaf certificate through authenticated provisioning. Bind the expected remote pin to the intended peer and role. Never derive it from an untrusted handshake.

The endpoint constructor accepts `SrtpVersion::Auto`, `Dtls12` or `Dtls13`. Auto supports both DTLS 1.2 and 1.3. Managed peers require DTLS 1.3 and the `AEAD_AES_256_GCM` SRTP profile.

The local DTLS 1.3 client offers AES-256-GCM, AES-128-GCM and ChaCha20-Poly1305 in that order. The server accepts the client's first supported suite. This choice protects DTLS records and does not select the SRTP profile.

`Output::Connected` requires handshake completion, a matching pin and an acceptable SRTP export. A pin mismatch closes the association. Drain the next `Output::KeyingMaterial` before installing protection. Never log that material. [Transport](../pulsebeam-transport/README.md#select-a-transport-profile) owns replay, packet protection and path qualification.

## Drive the association

1. Call `handle_timeout(now)` with monotonic time. Drain `poll_output(buffer)` until `Output::Timeout(at)` and schedule that deadline. Stop on `Closed` or a fatal protocol error.
2. For an incoming datagram, advance time and drain first, then call `handle_packet` and drain again. Send each `Datagram` on the selected path. Continue polling after `Progress`.
3. For WebRTC SCTP, pass authenticated `ApplicationData` to the association owner. Send with `send_application_data` and drain again. The caller must bound the application payload. The configured MTU is not an application fragmentation service.
4. To request a graceful close, call `shutdown()` and drain. `close()` discards state immediately. Neither operation proves peer notification.

Keep the output buffer large enough for the peer certificate. Resize and retry on `BufferTooSmall`. Consume borrowed bytes before reusing the buffer. A backwards clock or premature local send does not destroy the association.

## Contributor checks

From the repository root:

```sh
./bazel test //crates/pulsebeam-dtls:unit_tests //crates/pulsebeam-dtls:format //crates/pulsebeam-dtls:clippy //crates/pulsebeam-dtls:association_state_proof
```
