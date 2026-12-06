# Native QUIC v1 protocol

Contributor specification for the Native Rust Agent and edge. This is not a public deployment guide. The application protocol does not depend on QUIC connection IDs, TLS exporters, socket addresses or QUIC stream numbers. A future authorized WebTransport session could carry the same ordered bytes and datagrams; v1 does not implement that carrier.

## Enable the shared UDP endpoint

Native QUIC uses the edge's advertised RTC UDP endpoint or dual-stack pair (port 443 by default, 3478 with `--dev`). The edge generates a fresh QUIC TLS identity at startup. Serve the API over normally authenticated HTTPS. For local development, the default `--dev` preset advertises loopback and the SDK accepts cleartext signaling at `http://127.0.0.1:7070` or `http://[::1]:7070` only to loopback UDP destinations.

## Create, attach and manage a session

1. Send `POST /api/v1/native/quic` over authenticated HTTPS with `Authorization: Bearer <participant JWT>`, `Idempotency-Key: <UUIDv4>` and a JSON body. Set `profile` to `pulsebeam-rt-v1` and `fabric` to the six-byte Fabric offer as an array of integers. Omit `room` for a roomless session. To replace a live joined session, include its current `successor_receipt` as a byte array.
2. Read `201 Created` and save the session `Location`. The JSON includes `profile`, `endpoints` (IP socket addresses), `valid_for_ms`, the selected `fabric`, and byte arrays for `initial_dcid` (20 bytes), `leaf_sha256` (32 bytes) and `attach_ticket` (32 bytes). If the response is lost, retry the same body, credential and key. A retry does not extend the attach deadline. Do not log the response or ticket.
3. Before the deadline, connect to the advertised endpoint in the local socket's IP family with QUIC v1, TLS 1.3 and ALPN `pulsebeam-rt-v1`. Use `initial_dcid` verbatim. Require the SHA-256 hash of the exact TLS leaf DER to match `leaf_sha256` from HTTPS. Do not use 0-RTT. After TLS and DATAGRAM budget checks, send `Attach` on the first client-opened bidirectional stream. Its only body is the raw ticket.
4. Wait for a successful `AdmitResult` before sending application traffic. Only one association may attach per session. HTTP creation alone does not expose room presence. For replacement, the predecessor drains before the successor commits. Address rebinding on the same association is not replacement and retains installed bindings.
5. Update the JWT with `PATCH` at the session location using the new bearer token and the current grant ETag in `If-Match`. Close with `DELETE` at that same location, including before attach. Resolve relative locations against the HTTPS API and never send session management credentials to another origin.

## Reliable control stream

Each frame is `length:u32be | kind:u8 | body`. Length includes the kind, not the prefix. The maximum is 4,198 bytes. Reject unknown kinds, invalid lengths or direction, extra streams and partial frames at FIN. One partial input and one pending output per association. The transport reports write progress when the whole frame enters its bounded send path, not when the peer processes it.

| Kind | Direction and phase | Body |
| --- | --- | --- |
| `0x02` AdmitResult | edge to client, first only | Status byte. On success: connection UUID (16 bytes), six-byte Fabric agreement, participant and room strings, and binary Native RTP capabilities. The strings and capabilities are each length-prefixed with `u16be`. An empty room means no room. |
| `0x03` ClientState | client to edge, admitted | Existing `ClientStateBatch`, 1..4,096 bytes |
| `0x04` ServerState | edge to client, admitted | Existing `ServerStateBatch`, 1..4,096 bytes |
| `0x07` Close | either, admitted | Empty; terminal for application sends |
| `0x08` DataControl | either, admitted | Existing standalone `NativeDataControl`, 1..145 bytes |
| `0x09` Attach | client to edge, first only | Exactly 32 ticket bytes |

Admission statuses are `0` accepted, `1` denied, `2` stale or wrong placement, `3` attempt unavailable and `4` capacity. A denial carries only its status byte and is followed by close.

## Datagram bindings

DATA, Opus, H.264, VP8, VP9, and AV1 carry canonical Fabric packets. Admission exchanges the packet registry revision range, extension capabilities and framing version. Each installed binding selects a profile and agreement. DATA uses the same record format as SCTP. DATA record dependency descriptors require the matching capability on both peers and a binding that enables it. Capture timestamps and uncertainty stay in the record. Resolve the association, direction and exact binding incarnation before reassembly, then decode the complete packet under that agreement.

| Kind | Fields after the one-byte kind and two-byte big-endian binding ID |
| --- | --- |
| 3 (RTCP) | One RTCP PLI or Sender Report for a media binding |
| 4 (Whole) | One Fabric packet of at most 1,147 bytes |
| 5 (Slice) | Nonzero transfer ID (`u32be`), total packet size (`u16be`), slice offset (`u16be`), and up to 1,139 bytes |

Binding IDs are nonzero, allocated monotonically, and never reused in an association direction. Slice transfer IDs are also monotonic within a binding. Reassembly tolerates reordering but expires incomplete transfers after 250 ms. No partial transfer advances DATA delivery, media sequence or repair state. Kinds 1 and 2 are not accepted.

Native QUIC uses `TrackBinding.transport` field 4 (`QuicDataV1Parameters`) for DATA and field 5 (`QuicRtpParameters`) for media. Both bindings require a nonzero binding ID and incarnation. The DATA binding specifies the record version and delivery mode. The media binding specifies one nonzero primary SSRC, payload type and feedback; it has no RTP extension IDs, SDP MID or RTX stream. Video bindings must declare `video_dd` and both peers must advertise directional DD. Opus omits `video_dd`. A dependency descriptor is a Fabric extension, not an RTP header in the QUIC datagram. An RTC session uses its own transport bindings and cannot install either QUIC alternative.

Native QUIC disables path MTU discovery and caps UDP payloads at 1,200 bytes in both directions (1,248 bytes with base IPv6 and UDP headers). Reserve 50 bytes for the short header (1 byte of flags, up to 20 bytes of CID and 4 bytes of packet number), the 16-byte AEAD tag and quiche's 9-byte DATAGRAM frame allowance. The remaining 1,150 bytes include the application envelope. quiche must support that cap at admission and send; a smaller limit is incompatible, while a larger limit does not raise the cap. Rebinding and CID rotation do not change the budget. A path that cannot carry the floor without IP fragmentation is unsupported. Do not truncate packets or change logical DATA fragmentation to fit the path. The Rust client uses the same caller-driven `executor::host::Agent` on Linux, macOS and Windows. Bind a concrete local address in the peer's IP family. The macOS and Windows scalar backend does not request ECN, UDP offloads, or a kernel no-fragment mode. Use a path that carries 1,200-byte UDP datagrams without fragmentation; the client never probes for or sends larger ones. Runtime conformance is Linux-only. Reliable, Unreliable and Latest all carry canonical records. Reliable application receipts and repair stay on native control; quiche ACKs are not replacements. Use existing addressed Reliable frontiers, bounded Unreliable gaps, complete Latest units and independent subscribers.

Native media carries payload, timestamp, sequence and marker in Fabric, not an RTP header. The convenience H.264 send API targets Whole frames. Optional packetizers above the raw RTP API choose a logical packet budget independently of the transport. A larger valid logical packet uses Slice frames without changing its RTP or descriptor boundaries. A video publisher declares `Absent` or `Emit`. `Emit` requires a descriptor on every nonempty media packet. A subscriber declares `Absent`, `Accept`, or `Require`. A source that does not guarantee descriptors cannot satisfy `Require`. A native receiver on a single unfiltered source gets the publisher's dependency facts, not a continuous DD coordinate space across source changes. RTCP uses a separate best-effort datagram. PLI travels from receiver to publisher. A publisher can supply a 28-byte Sender Report with no reception-report blocks and a nonzero NTP value. The edge validates the report against the active publication binding and SSRC. Where the edge has qualified sender timing, it emits a report in the active subscriber's SSRC and RTP timestamp space. Missing reports mean sender time is unknown; RTP cadence alone does not establish synchronized capture time. WebRTC adapters retain their RTP/SRTP contracts. QUIC owns congestion and recovery; application staging favors control, sparse data and freshness without retaining stale encoded input across lifetimes.

### Video bindings and qualification

| Path | Codec or mode | Dependency descriptors |
| --- | --- | --- |
| Audio | Opus | No video DD field. |
| Raw native QUIC video | H.264 Constrained Baseline (packetization mode 1), VP8, VP9 profile 0, stock AV1 profile 0 | DD-free publishers declare `Absent`. For descriptor-guaranteed H.264, VP8, VP9, and AV1, enable DD before connecting and supply encoder-generated descriptors on every media packet via `send_rtp`. |
| Independent video projection | H.264 and VP8 temporal modes; VP9 and AV1 temporal, spatial, and key-picture modes | Filtered forwarding requires a source that guarantees DD and rewrites its frame lineage. See the [endpoint qualification matrix](../../pulsebeam-simulator/qualification.tsv) for observed combinations and remaining gaps. |

To receive stock WebRTC AV1 over QUIC, leave the decode target unset. The WebRTC source can carry DD without guaranteeing it; requesting even target 0 requires a guarantee. Use DD-free VP8 and AV1 for whole-stream WAN delivery. VP8 and AV1 projection with guaranteed DD has same-shard evidence, not WAN support. DD-free VP9 cannot transit WAN.

The [codec fixture inventory](../../pulsebeam-testdata/fixtures/codec-inventory-v1.tsv) records codec/mode corpus evidence, not endpoint admission or delivery. The Chromium native SDK negotiates video separately from the native worker. Inspect the selected codec and mode on the actual peer instead of relying on its advertised encoder list.

These 12 pairs are not qualified. Do not offer them in the new single-stream publication path:

- AV1: `S3T1`, `S3T1h`, `S3T2`, `S3T2h`, `S3T3`, `S3T3h`.
- AV1 and VP9, each: `L2T3_KEY_SHIFT`, `L3T2_KEY_SHIFT`, `L3T3_KEY_SHIFT`.

### Initial bounds

These are maximums or configured defaults, not performance targets. Count staged, backend and socket storage separately. Backend congestion pacing and the shard's runnable budget must both be respected.

| Owner | Bound and outcome |
| --- | --- |
| Placement | 10 s provisional pin, bounded at 64 per shard; full returns capacity before ownership commit |
| Endpoint | 64 preadmission associations and 256 total per logical shard; retire unredeemed associations after 5 s even with traffic; quiche Initial buffering 16 KiB per incoming and 256 KiB total |
| Control | 32 KiB quiche send/receive windows; at most 32 controller input frames, 32 execution commands, 256 facts and one output; terminal failure on deadline or required lane exhaustion; 5 s partial frame deadline from first observed byte; retain the existing 30 s native output-progress deadline from original selection |
| Datagram/socket | quiche 8 KiB send/receive, at most one scheduled quiche datagram and one committed socket transmit; caller stages at most 16 payloads or 16 KiB per association (whichever first); set a 100 ms deadline for staged disposable media, and settle Reliable admission/failure explicitly |
| Per turn | At most 32 socket entries and 32 connections from a rotating ready queue, 16 transport events or sends per selected connection; rearm remaining due work |
| DATA/media | Existing 65,536-byte DATA unit and 64-fragment cap, existing Core/participant DATA retention and repair budgets; QUIC media packetization holds at most one encoded unit (256 KiB max) per active output and stages at most 32 RTP packets or 32 KiB per output in the applicable lifetime |
| Socket/kernel | Existing `pulsebeam_udp::BindOptions` receive/send buffer defaults of 4 MiB/2 MiB per descriptor before OS adjustment; actual socket occupancy is a measured qualification input, not hidden application credit |

quiche writes DATAGRAM before STREAM. Submit at most one payload to quiche and give eligible control a payload-free send turn between submissions. Give sparse interactive DATA priority over bounded media staging, with a fair bulk turn when both remain eligible. The logical socket owner retains a blocked send until it is submitted or fenced, including across Linux reactor moves. On a physical client address change, replace the socket and call `Connection::handle_network_change`; quiche drives validation on path zero without multipath. A passive port rebind is handled on the same path. If the path cannot recover in the existing idle/recovery budget, reconcile a new authenticated association, not a new ownership claim.

For client setup and operational limits, see [Run an encoded-media worker](native-quic-worker.md).

## Implementation boundaries and regression owners

| Shared owner | Existing RTC caller | QUIC caller and retained proof |
| --- | --- | --- |
| `control/native/{handler.rs,session.rs,handoff.rs}` and `controller.rs::{begin_renewal,finish_renewal}` | `participant/signaling.rs::SignalingWriter::poll` reports admitted sequence, connection and time from the RTC channel; existing session `prepare_execution_in_room`, `observe_execution_result`, and `commit_sent` resolve state | QUIC stream executor supplies the same `SignalingProgress` and execution facts; keep one pending frame with a byte offset, report once after full write admission. Reuse ControllerHandoff and NativeSession, not their physical channel identity. Preserve `single_slot_handoff_preserves_rejected_bytes_and_terminal_cleanup` and `renewal_verifies_jwt_off_control_loop_and_commits_only_current_identity`. |
| `agents/pulsebeam-agent-core/src/{agent.rs,effect.rs,event.rs,agent/admission.rs,agent/credentials.rs,agent/native.rs}` | `Agent::offer_created`, `create_request`, and `handle_data_channel` feed Web `browser.rs` and Linux `native_peer.rs`; `DataChannelEffect::Send` is their physical completion boundary | QUIC host executes the same logical session/resource operations and Core retries; separate RTC preparation and payload-channel result from common generation/operation/resource and admission outcomes before adding the new executor. Use `send_native_signal`, `data_v1_publisher`, and `settle_data_sender` for common policy. Retain `credential_admission_denial_retries_only_new_intent_and_preserves_its_scope` and `explicit_fabric_offer_delivers_only_on_the_exact_installed_data_v1_channel`. |
| `participant/data_fabric.rs::{InstalledBinding, Output, project_sctp_record}` and shared `pulsebeam-proto::{data_endpoint,data_record,data_control}` | Keep `PreparedSctp`, `DataChannelInstallation`, and physical `write` in the RTC adapter | The shard QUIC adapter supplies actual association/binding install and write outcomes to the common publication, `admit_record`, `request_original`, and Fabric branch paths. Keep versioned source-offer qualification in `fabric_receiver_offers_are_versioned_and_rotate_with_the_authenticated_source` and extend the `prove_native_state_data_lifetimes` virtual-world setup for `quic_data`. |
| `rtp/fabric_ingress.rs::{EndpointBinding,RtpIngressShadow}`, `rtp/fabric_egress.rs::{SenderLeg,OutputLeg}`, `control/rtp.rs::capabilities` | Existing adapter builds endpoint facts from prepared SDP and owns SRTP and RTC feedback | QUIC supplies its own prepared RTP coordinates, codec and current output wire budget, but shares normalization, source admission, and projection. The encoded-media caller sets its logical RTP packet budget. QUIC never adapts that budget to path feedback. Reuse ingress/egress owner tests and the existing simulator A/V world for `quic_media`. |

Use the existing `media_fast` isolated runner for `quic_data`, `quic_media`, `quic_mobility` and `quic_mixed`, not a second copy of the legacy policy matrix. Use `//crates/pulsebeam:transport_conformance` for real IPv4/IPv6 sockets and rebind. Extend `native_platform_smoke` in `//agents/pulsebeam-agent-web:web_runtime_browser` for one shipped-WebRTC binary/media witness in both directions. Compare mixed traffic and recovery in one finite qualification entry point; no wall-clock speed assertion. Review the shared seam map when integrating both callers.
