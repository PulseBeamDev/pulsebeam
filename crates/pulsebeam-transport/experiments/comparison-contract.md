# RTC uplink comparison contract

This experiment compares sender and uplink behavior with a shared experimental
receiver. It does not compare complete native playout, SFU downlink savings,
browsers or ECN/L4S. See the [runner and results guide](./README.md) for commands.

## Capture and observation records

The offered ledger is constructed before driving any arm. One record represents
one source capture, not one encoded representation. All arms consume the same
ledger and run-relative clock. Startup begins at capture zero, after connection
provisioning; no readiness predicate removes offered captures.

| Record | Required fields and meaning |
| --- | --- |
| Capture key | `source`, `lifetime`, `epoch`, `capture`. Lifetime fences replacement sources; epoch fences resets within a lifetime. Capture is a strictly increasing run-local sequence number. |
| Offered capture | Capture key, `capture_ns`, canonical reference key. Written even if no encoder produces output. |
| Representation key | Capture key plus negotiated `layer` (`q`, `h`, `f`). Alternative layers do not increase the offered denominator. |
| Produced representation | Representation key, actual codec bytes, dimensions, keyframe/dependency facts where observable, provenance kind and evidence. |
| Decoder-ready observation | Representation key, `ready_ns`, observation sequence, actual decoded dimensions and pixels/reference error. Encoded submission, packet assembly and decoder admission are not decoder-ready observations. |
| Terminal lifecycle | Representation key, ownership stage, snapshot time, exact observed disposition or `unknown` with reason. Kept independently of presentation. |

All time values are integer nanoseconds relative to a recorded run origin.
Capture time is the injected source clock, not callback arrival time. `ready_ns`
is the host observation when an actual decoded output becomes available. Record
transport/codec clock origins and RTP base separately; unwrap RTP timestamps
within a lifetime before mapping to the offered ledger. Reject unmatched,
ambiguous, future-capture and cross-lifetime observations rather than inventing
capture times. Equal-time observations have a stable sequence tie-break.

Provenance kinds distinguish fixed encoded replay, controlled live source input,
observed encoded output and decoded identity. Caller assignment or a successful
push alone does not establish output origin. Binding MID/RID/SSRC to a source is
necessary but does not prove a particular capture was encoded. Require actual
output identity (codec timing plus a validated content identity or an actual
encoder output association). Record uncertainty explicitly. An unknown identity
cannot earn decoded or presented coverage.

Source resets retain earlier offered captures and increment the epoch or
lifetime. Old output cannot be relabelled as new output. A configured reset
invalidates the held image until an identified new-epoch output is ready. The
comparison does not infer a source reset from network reordering.

## Presentation policy `offered-timeline-v1`

Use a bounded, pure event reduction, independent of transport/native types.
Define presentation ticks from zero through the exclusive capture horizon `H`;
the tick interval and freeze threshold are recorded policy inputs. Each tick
represents `[tick, min(tick + interval, H))`, so startup and the final tail are
included. Drain observations may establish eventual delivery but cannot rewrite
past presentation or extend the offered horizon.

At a tick, consider only identified observations ready at or before that tick.
Select the newest capture in the current source lifetime/epoch, breaking ties by
higher spatial layer and then stable observation sequence. Never rewind to an
older capture or downgrade an already held representation of the same capture.
An upgrade is a new representation, not a new capture. Without a usable image,
charge blank duration. Otherwise charge presented duration and displayed-frame
age `tick - capture_ns`. Charge held duration when the same capture remains
visible across successive tick intervals. A freeze is continuous held time that
reaches the configured threshold; layer upgrades do not end a capture freeze.
Report threshold, total freeze duration, longest freeze and freeze count.

Per offered capture, derive timely/late/missing/unknown decode status from the
first validated decoder-ready observation and the common recorded deadline.
Missing means no such observation by the bounded observation cutoff. Unknown is
reserved for invalid/incomplete measurement evidence, not a favorable substitute
for missing. Repeat outputs cannot increase capture coverage; reordered old
outputs cannot repair past ticks. Report identity failures separately and mark
the run unqualified when required evidence is unavailable.

Report decoded-only image error separately from duration-weighted presented
image error against the canonical reference at each presentation tick. Held
images are compared with the current offered source, not with their own old
reference. Do not assign a fictional PSNR to blank time: report blank duration
alongside quality, with its conditional denominator. Preserve squared error and
pixel/sample counts before calculating aggregate PSNR. Perfect matches remain
explicit, not arbitrary finite values. Different layer dimensions must use the
same documented common-view transform and canonical source; existing independent
layer references do not automatically meet this requirement.

Work and retained memory must be bounded by offered captures, produced
representations, observations and presentation ticks. Do not iterate per
nanosecond or expand an unbounded drain.

## Ownership and terminal accounting

For custom pictures, record produced units, total fragments, accepted fragments
and queued fragments. At the common drain cutoff, explicitly retire caller-owned
unadmitted pictures and partially admitted picture tails as terminal undelivered
work, preserving accepted-prefix counts. Full admission is not delivery. Keep
incomplete receiver assemblies, dependency discards and decoder rejection
separate. No controller-specific deadline, expiry or retransmission advantage is
introduced by measurement.

Native encoded-input pending counts remain snapshot observations with unknown
age/ownership disposition unless the actual API establishes more. Do not divide
an aggregate pending count among invented capture identities or count it as
successful delivery. Native raw encoder omissions are not classified into
pause/backpressure/drop reasons without direct observations. Lifecycle unknowns
and presentation missingness can coexist without contradiction.

## Versioned result set `rtc-uplink-v1`

Use one JSON result set with an explicit schema version and the following
logical sections.

- **Manifest:** actual candidate commit and dirty fingerprint; exact command;
  native source/profile and Rust controller identities; workload kind; corpus
  manifest/generator/asset hashes; selected source/lifetime/epochs/cadence;
  common-reference transform; codec settings; timebase/origins; horizon/drain;
  presentation/deadline/freeze policy; scenario/model version and seeds.
- **Per-run observations:** arm and active media controller, actual
  negotiation/layer/controller-selection evidence, offered ledger, produced
  representations, decoder-ready outputs and terminal lifecycle observations.
  Unavailable fields are explicit nulls with reasons, never invented zeros.
- **Per-run summary:** all-offered capture coverage; startup blank, held, blank,
  freezes, displayed age; timely/late/missing/unknown counts; decoded-only and
  presented quality with denominators; actual attempted/accepted/dropped wire
  bytes by direction; source/encode/decode/disposition counters and boundedness
  failures. Preserve individual seeds, not only pooled percentages.

The three adaptive arms are native SCReAMv2, native GCC and Rust SCReAMv2
over DTLS/UDP. Each has one aggregate path budget funding all active rungs before
application selection. Native uses receiver-only production `RtcConnection`,
negotiated TWCC and genuine RTCP feedback and repair. The full-native
single-stream codec sanity control does not produce comparison rows. Fixed
replay and live source adaptation are separate provenance claims.

## Controls and application boundary

`//crates/pulsebeam-transport:experiment_controls` exercises the shaped link,
whole-picture retry and cutoff accounting, receiver ordering and dependency
gaps, real codec identity and timing, and native controller selection. The real
media checks include fixed and feedback-guided DTLS/UDP delivery and native
single-stream decode. Native three-RID feedback is exercised in the same
receiver-only topology as the comparison. The presentation reducer has a
separate `//crates/pulsebeam-transport:presentation_tests` owner.

The native path uses inbound MID/RID and `request_keyframe(ssrc)` with no
outbound media registered. The DTLS/UDP path uses experimental application
framing and reverse-path repair requests. It does not add a production SFU
ingress protocol.
