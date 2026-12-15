# Lean RTC connection contract

PulseBeam uses `RtcConnection` for WebRTC and Lite, not a str0m peer connection.
Only three adapters need [private str0m declarations](../../../tools/README.md#update-rtcs-upstream-str0m):
`negotiation` reads SDP, `receive_feedback` writes TWCC reports and
`pulsebeam-transport` uses the SRTP context. Packet parsing, replay decisions
and scheduling stay with PulseBeam.

The public Rust definitions are authoritative. The [README](../README.md) gives
the shortest development path; [congestion control](congestion-control.md)
defines the private controller profile and quantitative proof.

## Ownership and scope

One `RtcConnection` owns one peer's initial negotiation, current RTP bindings and transport
state: ICE, DTLS, SRTP/SRTCP, RTP/RTCP, SCTP, feedback, congestion control,
pacing, ordinary retransmission, protocol timers, and mechanical resource
bounds. Its ICE-selected paths, DTLS-SRTP protection/replay and bounded prepared
outputs live in `pulsebeam-transport`'s `dtls-srtp` profile; DTLS uses the shared
`pulsebeam-dtls` association. RTC passes negotiated facts into that profile and
retains SDP, SCTP, RTP/RTCP policy, feedback, pacing and the irrevocable send commit.
Protocol progress is explicit and connection-local. There is no hidden transport
task, cross-connection controller, global registry, or socket retry queue.

The caller owns routing, allocation, source/layer selection, receiver sequence
and timestamp translation, frame/DD interpretation and rewriting, keyframe
caches, source switching, recovery and playback policy, global media
normalization, and node serialization. These responsibilities are not encoded
as RTC commands or moved into alternate RTC packet/frame types.

This crate exposes RTC-owned values, not public str0m, SCTP, or native-controller
types. The production SFU retains its native packet utilities and dependency
wiring. Neither side depends on completing a cutover first.

## Initial negotiation

`RtcConnection::accept(config, offer, instant, system_time, entropy)` returns the
connection, SDP answer, and `SessionInfo`. The caller sends that answer through
its signaling mechanism. Supply valid local candidates and fresh cryptographic
entropy for every peer. Reusing entropy across peers is not an identity or key
management strategy.

The existing supported profile is:

* one immutable remote offer/local answer, ICE-lite, BUNDLE, RTCP mux, inline
  candidates, and all initial SDP media directions;
* UDP and passive ICE-TCP over IPv4 or IPv6, with active-client TCP covered at
  the controlled packet-socket boundary;
* the negotiated Opus/H.264 codec profile and directional RTP/RTX payload maps;
* DTLS 1.3 preferred, DTLS 1.2 compatibility fallback, preferred mutually
  supported AEAD SRTP, and the existing legacy SRTP compatibility profile;
* one supported outbound packet-feedback mode, TWCC or RFC 8888, including
  audio-only outbound RTP. There is no REMB or fixed-rate fallback.

Application-only bootstrap sessions do not require RTP feedback. The explicit
ongoing capability envelope can initialize TWCC before their first media update.
Rejected media sections
retain valid dynamic payload mappings in the answer. Trickle ICE, ICE restart,
renegotiation, a TURN client, additional codecs, and additional browser/platform
compatibility are not implied by this contract.

`SessionInfo` exposes negotiated inbound media, outbound senders addressed by
MID, codec/RTX payload mappings, clock rates, profiles, and directional extension
facts. `offered_media` retains every offered section, including application,
inactive, and disabled sections, with its original index and local direction.
Callers enforce admission from those facts, not just accepted RTP lists. The
caller need not parse the answer again or depend on native types.

## Typed ongoing RTP configuration

`ConnectionConfig::rtp_capabilities` constrains initial answer construction to the
exact codec/FMTP/feedback, format-scoped repair and extension envelopes and installs
that same capability declaration for typed updates. When unset, the SDP-only
bootstrap contract is unchanged. `set_rtp_capabilities` can instead declare those
envelopes and mechanical bounds after acceptance, independently of bootstrap media
sections. It
selects TWCC without reconstructing transport or history. Conflicting feedback
profiles and capability changes are errors; existing SDP-only RFC 8888 sessions
retain their bootstrap contract.

`configure_rtp` takes the complete desired inbound/outbound binding set. Its
codec-parameter model supports Opus, VP8, H.264 packetization-mode 1 and VP9
profile 0/2. MID/PT/extension ambiguity, cross-direction SSRC collisions,
incomplete repair associations, unsupported formats and capacity failures are
rejected before any active binding changes. Typed configuration is direct Rust
API data, not a new signaling protocol or hidden server SDP negotiation.

`RtpBindingCompiler` owns an immutable validated capability context, not an
installed-registry snapshot. It compiles static codec/FMTP/extension facts before
handoff. `update_compiled_rtp` applies complete descriptions for addressed MID
groups and explicit primary removals. `configure_compiled_rtp` replaces the
complete set. Both verify the capability context and stage all live constraints
under the connection's single runtime owner. Compilation and submission do not
establish installation. The direct APIs compile locally over this same path;
connection/binding revision and incarnation fencing remain caller-owned.

Bootstrap and typed bindings feed the same ingress, egress, protection, feedback,
pacing and repair engines. Typed ingress requires configured SSRC/PT/MID/RID
associations; discovering a native sender's runtime identities is not admission.
URI-addressed extension values and caller-owned primary translation retain the
same write contract. Multiple outbound encodings use `write_rtp_encoding`;
`write_rtp` rejects ambiguous MID-only writes.

Inactivation rejects new writes/admission and discards outbound queued originals,
but cannot retract a returned `Transmit`. `set_rtp_encoding_active` changes an
installed primary's operational gate and shared payload admission indexes without
recompiling or reconstructing its binding. Unknown, repair and retired SSRCs are
rejected without mutation. Reactivating an owned physical binding
preserves protocol state and independent primary/repair indices. Omission is
terminal in both directions: live declaration and sender/receiver runtime are
removed, declared and observed SSRCs remain fenced, and pending buffers stay
charged until bounded polling reclaims them. Replacements need fresh
primary/repair identities, including when reusing a MID. Physical history and
crypto replay capacity are bounded; capacity failure never evicts an identity or
resets indices to admit new work. Retained repairs stay subject to the existing
byte/age bounds and are not sent while their binding is inactive.

`rtp_configuration()` explicitly materializes an owned snapshot of the accepted
typed set after a successful update. The execution registry owns indexed binding
records and shared MID/PT/extension constraints, not a full snapshot. Snapshot
construction is proportional to the live set and is not part of a scoped registry
commit. `SessionInfo` and `offered_media` remain bootstrap snapshots, not competing
mutable configuration. Before a typed update, existing bootstrap media and
bounded unsignaled discovery retain their supported SDP behavior. Source,
quality, replay and playback policy remain outside RTC.

## Service loop and commits

Feed one `NetworkInput` to `receive(now, arrival, input)`. `now` is execution
time; `arrival` is the actual receive timestamp and must not be later than
`now`. Preserve it when socket processing is delayed. UDP input owns one
datagram. ICE-TCP input and output carry one RFC 4571 body without its length
prefix. The socket adapter handles framing. RTC counts malformed packet bodies
as drops rather than emitting media events.

Call `poll(now)` for immediate commits or `poll_for_handoff` for explicit
writer acceptance of protected media and Sender Reports. Both drive timers.

| Output | Caller obligation |
| --- | --- |
| `Event` | Consume the connection, RTP, Sender Report, keyframe, estimate, encoding, or channel fact. |
| `Transmit` | Submit the already committed bytes promptly, or treat them as local loss. |
| `Handoff` | Check `handoff_pending` and socket and grant authority. Resolve the ID with the writer result before polling again. |
| `Idle { next_wakeup }` | Schedule that wakeup; a due-now wakeup means runnable continuation. |
| `Closed` | Observe the terminal reason once; later polls are idle. |

`Event::AuthenticatedPath` reports an ICE-authenticated protocol/local/remote
tuple and the arrival observation of the input that proved it. It does not
identify a socket binding or a worker. Preserve adapter input attribution
until consuming the fact; neither the latest input nor `Connected` is a route
proof. Unauthenticated route hints do not produce this event.

Internal drains and event queues are bounded. A caller may collect a bounded
batch, yield to other connections, and resume without draining one connection
to idle. Service finalized output promptly before requesting more finalized
work from that connection. Blocked sends must not create a busy loop; pending
protocol work must not disappear from the next wakeup.

`Transmit` is already committed, including protocol and SCTP output.
`Handoff` is not. Call `resolve_handoff(id, accepted)` with the actual local
result. Acceptance on the current path records sent history and flight bytes.
Refusal cannot restore a spent protection index. Retry only the retained image,
never an accepted batch prefix. Neither result proves remote delivery.

`close(now, deadline)` rejects new application work and drains required shutdown
traffic to a bounded deadline. `abort()` discards pending work and publishes one
terminal result. Neither operation promises delivery of queued media.

## RTP values and caller numbering

Authenticated ingress emits `Event::Rtp { mid, rid, packet }`. `RtpPacket`
contains actual arrival, ordinary primary RTP header facts, payload bytes, and
negotiated URI-addressed extension values. RTX is authenticated and decapsulated
into its primary identity before this event. Payload and extension values remain
opaque to frame and playback policy.

Write directly to an outbound MID with `write_rtp(now, mid, RtpWrite)`:

* `sequence` is the caller's extended primary index, below `2^48`;
* `timestamp` and `wallclock: Instant` establish the caller's RTP clock
  correspondence used by Sender Reports;
* marker, payload, and negotiated media extension values are caller supplied;
* negotiated transport SSRC/payload mapping, MID, TWCC, protection, pacing, and
  send-history accounting remain RTC-owned.

Gaps, wrap, and valid late holes are allowed. RTC does not impose a strictly
increasing gate or allocate hidden primary numbers. **The caller must never
reuse an accepted original extended index under the same sender/key**, including
after discarding queued work. There is no unbounded lifetime index registry or
promise to detect caller nonce misuse. Rejected writes return their owned
packet and do not consume an index; retrying that rejected work is allowed.

Admission enforces structural and mechanical bounds, not selected source rates,
frame usefulness, or playback deadlines. The caller owns packetization and
receiver continuity. Oversized packets and invalid/unsupported extension writes
are rejected; a full queue returns `WouldBlock` with the original packet.

`discard_pending_rtp(mid)` discards uncommitted originals. It does not reset
committed primary/RTX identity, sent history, spent pacing service, congestion
state, or retained repair packets. It is not a source-switch, decoder-ready, or
keyframe-recovery operation.

## RTP extension ownership

Extensions are addressed by negotiated semantic URI, not source wire ID. Their
wire IDs can differ between ingress and egress.

RTC generates negotiated transport identity and transport-wide sequence
numbers. Do not submit MID, RID, repaired RID, or TWCC as media extension values.
Caller-owned media values can include audio level, video orientation, Absolute
Capture Time, DD, VLA, and explicit playout delay when negotiated. RTC remaps
and serializes them; it does not resolve DD templates, rewrite frame references,
choose decode targets, or infer keyframe/dependency meaning.

Absolute Capture Time is not authoritative for RTC normalization or congestion
control. Unknown extensions are dropped by default; `UnknownExtensionPolicy`
can permit bounded negotiated opaque values. Absence remains absence. RTC does
not manufacture a default playout-delay extension or keep receiver-confirmed
playout policy. `PlayoutDelay::to_bytes` is only an explicit wire-value encoder,
with rounding to 10 ms units, not an admission, queue, or repair setting.

## Time and Sender Reports

All routine timed operations use `Instant`. The initial `Instant`/`SystemTime`
anchor converts subsequent monotonic progress into RTCP NTP seconds/fraction,
including NTP era wrap. RTC does not read a new wall clock on each packet or
require a coherent cluster-global timestamp/provenance context.

Outgoing Sender Reports relate the advancing committed primary RTP clock to
that fixed protocol anchor. Incoming `SenderReport` exposes actual arrival,
SSRC, raw NTP seconds/fraction, and raw RTP timestamp. The caller owns any
synchronization or normalization derived from those facts. Packet arrival,
execution time, media correspondence, and protocol wall-clock conversion are
not interchangeable.

`Event::ReceiverReport` exposes authenticated SR/RR reception progress for a
negotiated primary sender, associated with its MID and SSRC. The extended highest
sequence is the RFC 3550 32-bit value, not a local write or transmit count.
Progress coalesces to one pending fact per sender and uses serial-number
comparison across 32-bit wrap; stale reports cannot reverse it. The caller owns
mapping it to its extended primary numbering and any playout confirmation.

TWCC and RFC 8888 arrival/report calculations continue to use monotonic time.
Removing the global timeline does not remove wire NTP fields, change their
fractions, or authorize clock-dependent feedback accounting.

## Congestion, repair, and resources

`set_desired_bitrate(Option<MediaPayloadBitrate>)` supplies one aggregate
application-demand hint. `None` and zero are neutral: primary RTP remains
sendable without a hint, while speculative padding is disabled. A positive hint
can enable negotiated RTX startup without a source binding. The native
bandwidth estimate is exposed through `Event::BandwidthEstimate` and connection
statistics, not a reservation or allocation of caller targets.

Desired rate and estimate use RTP media-payload bits/s. Native pacing and the
send window account RTP transport bytes. There is no second payload-admission
pacer, per-source rate policer, or additional delivery-feasibility budget.
SCReAM, TWCC, and RFC 8888 remain supported; only the negotiated mode accounts
acknowledgments. SCTP retains its own congestion control and is excluded from
RTP feedback history.

Padding uses negotiated RTX identity and continuous RTX numbering. Without RTX,
startup and feedback-outage recovery use actual primary media and feedback,
not fabricated primary padding. Repairs use ordinary committed packet retention,
byte/age bounds, and resend spacing. The mechanical retention horizon is not an
estimate of playback usefulness, a frame deadline, or a caller repair policy.

`ConnectionLimits` bounds encodings, channels, message buffering, queued media,
and retained repair bytes. Packet/history/probe queues also have fixed internal
bounds. Authenticated unsignaled SSRC discovery is bounded and counted; paused
encodings are not retired merely because they are inactive. Callers can request
keyframes and explicitly retire an ingress SSRC using direct operations.

## Channels

`open_data_channel(now, config)`, `send_data(now, channel, message)`, and
`close_data_channel(now, channel)` operate directly. An open rejection returns
its configuration; a send rejection returns its message. Count, message, and
buffer bounds apply before consuming application work. Channel open/message/
close facts are events, with ordinary reliability and ordering settings. RTP and
SCTP share bounded service without sharing acknowledgment or capacity accounting.

`install_data_channel` accepts an exact explicitly identified negotiated config
with finite prepaid channel/config/reset/notification storage. RTC owns waiting
through connection establishment and the previous SID's reset barrier. Its
association- and lifetime-fenced token is not an application resource reference.
Ordinary channel events wake the caller, which correlates actual state using
`data_channel_installation`; `Open { at }` records the runtime activation time.
`InstallationFailed` retains the exact token for a pre-admission terminal result,
without depending on an older physical occupant's callback eligibility. Stopped
associations reclaim pending requests and publish those facts in bounded turns.
Cancellation before admission releases the request; cancellation after admission
fences delivery while preserving the complete physical reuse barrier. Old tokens
cannot close a replacement. Pending work yields within existing SCTP service
quanta and cannot retain an unrelated ordered application command.

## TCP adapter responsibilities

The caller owns stream admission, socket incarnations, framing, and retirement.
RTC input/output carries socket tuples, not public flow IDs. Snapshot the chosen
socket incarnation when accepting output for adapter submission. Later output at
the same tuple does not authorize moving saved bytes to a different socket.

A pending or partially written frame must finish on its original socket or cause
that socket to close. Never drop a suffix and continue with a later frame, append
old bytes to a replacement stream, or feed stale closed-socket input into RTC.
The adapter must filter retired incarnations before receive and preserve any
required ordering around replacement. These are socket ownership obligations,
not an RTC registry or retry service.

The native interoperability fixture proves an active client against a passive
RTC candidate using libwebrtc's native `AsyncTCPSocket` framing. The controlled
socket accepts whole writes in this fixture. The fixture adapter checks and
removes the native length prefix and supplies it on writes to the native socket.
Runtime socket proof separately covers partial byte-stream writes and stale-socket
filtering; this whole-write fixture is not that byte-stream proof.

## Evidence and limits

Use the owner targets in the [README](../README.md#contributor-verification).
Controlled native peers prove authenticated bidirectional media, fragmented
video, negotiated extension bytes, primary wrap/late-hole feedback receipts,
repair continuity, native TWCC, channels, passive TCP, and same-seed replay.
Protocol unit tests retain SR NTP/RTP correspondence, crypto/index boundaries,
delayed arrival, parser/report/accounting, and negotiated RFC 8888 coverage.

Production routing, DD/keyframe/cache correctness, source/layer switching, and
node behavior remain in the SFU and simulator proof, above this transport engine. RTC metadata
assertions alone do not establish those behaviors. Stored SDP, RFC 8888 component
tests, and the controlled native baseline must not be described as new browser,
Pion, platform, or production-cutover compatibility.
