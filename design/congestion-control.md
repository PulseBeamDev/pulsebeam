# RTP congestion control

The implementation reference is libwebrtc commit
[`7cfcf6dc8e6573d09d967d1641fc7bbcf65bd499`](https://webrtc.googlesource.com/src/+/7cfcf6dc8e6573d09d967d1641fc7bbcf65bd499/modules/congestion_controller/scream/).
Follow the pinned defaults and implementation differences rather than silently
tracking the latest draft. The [provenance check](../crates/pulsebeam-cc/scripts/verify-scream-profile.sh)
covers source identity and notices, not behavioral equivalence. Native
differential and virtual-network checks do not establish physical throughput.

## Demand is not capacity

RTC sets no application rate cap. Aggregate demand limits speculative padding,
not original RTP. Absent or zero demand disables padding. The nominal target
survives encoder pushback and pause. Neither demand nor target reserves service
or estimates physical capacity.

Desired rate and public estimate use RTP media-payload bits/s. Payload excludes
headers/extensions, RTX OSN, padding, SRTP, RTCP, SCTP, DTLS, ICE, RFC 4571 framing
and outer network headers. Native flight, send-window and pacing accounting use
emitted RTP transport bytes. The socket adapter adds RFC 4571 framing outside
`Transmit.payload`. Budget for that prefix on TCP. Exclude IP, UDP/TCP, tunnel
and link overhead.

## SFU producer adaptation

Source and layer allocation remain in `pulsebeam`, outside RTC. The SFU retains
its priority, protected-minimum and fairness policies. It maps the cheapest
eligible encoded base to aggregate minimum service: a positive nominal target
below every eligible base still admits one base; zero suspends service. This
preserves native enforced-minimum behavior without changing the estimate or
pretending the SFU can re-encode a cheaper stream.

A previously paused slot needs its selected base cost plus the greater of
10% (truncated to whole bits/s) or 20 kbps, following pinned
[`MinBitrateWithHysteresis`](https://webrtc.googlesource.com/src/+/7cfcf6dc8e6573d09d967d1641fc7bbcf65bd499/call/bitrate_allocator.cc).
There is no timed resume dwell and no guarantee against a later pause when the
budget falls. These costs come from the SFU's changing encoded-layer statistics,
not a native encoder's fixed configured minimum. No encoder protection-rate
observer is synthesized for opaque forwarded media. Complete originals, repairs
and padding remain subject to RTC's independent native wire accounting.

## Feedback evidence

Outbound RTP requires one negotiated feedback mode, even for audio alone.
Application-only bootstrap does not require RTP feedback. TWCC and RFC 8888
normalize to the same bounded committed-packet history; they do not both credit
one departure. TWCC uses the bundled transport sequence space. RFC 8888 uses
per-SSRC RTP progression rather than an invented connection-wide RTP cursor.

Highest-received ACK-edge credit, flight retirement, terminal transport loss and
native loss/recovery events are separate facts. Covered gaps can earn once-only
span credit without becoming delivered packets. At this pin, the native RFC 8888
adapter reports first loss immediately and first recovery on a later receipt;
the native TWCC adapter leaves both provenance flags unset. The Rust adapter
preserves that distinction rather than deriving extra SCReAM loss events from
TWCC holes. Ledger reordering and expiry still account for terminal loss in both
modes. Late real receipts remain eligible without refunding terminal loss or
spending ACK-edge credit twice. Pure replay and expired history do not create
fresh network evidence.

Selected-path replacement resets delay/window evidence while retaining native
route-reset target semantics, crypto identity and sequence continuity. Old-path
feedback cannot finance new-path growth. Timers can retire history and update
liveness, confidence and padding opportunities; they cannot manufacture ACKs,
delivery or capacity growth.

Observe flight peaks before retiring batched acknowledgments. Use receive rate
and observed flight headroom for application limitation, not silence or offered
load alone. Parsing ECN does not qualify a path for ECN/L4S control.

## One debt pacer

Every complete original, repair and padding packet MUST fit the current send
window. A positive slack or padding grant alone cannot admit it. Charge
[committed departures](rtc.md#writer-acceptance-and-refusal) only. Preserve
debt and processed time across hint and queue changes. Successful generic
padding spends both media and padding debt. Queue drainage can raise effective
media pacing without raising target, padding rate or send window. Exclude path
pauses and congestion from queue age.

Speculative padding needs negotiated continuous RTX identity, a viable path
and no higher-priority work. Never fabricate primary padding. Without RTX,
startup and outage recovery rely on actual primary traffic and feedback.
Positive demand excludes the upstream zero-allocation bootstrap fallback.
