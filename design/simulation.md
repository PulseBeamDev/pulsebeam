# Simulation evidence

## Independent interoperability

Native and WebRTC interoperability MUST be verified against real libwebrtc peers in both directions for supported profiles. Native-to-Native tests alone can miss defects shared by both endpoints.

libwebrtc MUST remain independently usable for testing and MUST NOT be a production Native dependency.

## Observation boundaries

Derive expected recipients, origins and demand from application intent, never
from server routing decisions. Bind opaque admission IDs through HTTP and
current client facts. Missing or ambiguous identity fails. Internal counters
can prove a fault fired, not that a user recovered. Keep structural invariants
at production transitions. Do not add public observations solely for fixtures.

Check exact authorized rosters, bindings and output across clients at bounded
checkpoints. Compare audio and video by origin and kind. Automatic audio fills
available slots with live sources without prescribing a unique contended order.
Check bystanders for forbidden output. A stopped observer need not update its
snapshot. After retirement, no old route or binding can supply positive evidence.

Require fresh decoded pictures, recovered samples or exact messages according
to the claim. First output is not continuity. Check complete windows from the
user action using shared simulated time, not host-local clock origins. Exclude
pre-repair frames from recovery evidence. Negative isolation checks cover the
entire forbidden interval. Independent service MUST progress before quiescence.

Strict source service uses independent application source-event ledgers joined
to actual encoded and libwebrtc decoded output. Its complete-window deadline is
derived from declared cadence, explicit normalized fixed playout and the clean
link allowance. Sparse uniform content and intentional silence are legitimate;
adaptive playout does not acquire a fabricated fixed age bound. The libwebrtc ICE
report correlation used to identify active fixture admissions is qualified
against the pinned backend, not a new portable SDK statistics schema.

## Media fixture evidence

Use committed fixtures, not package-time regeneration. Verify deterministic
encoder settings, frame identities, hashes, lengths and decodability on
replacement. Recorded VP9 S2T1 and L2T1 observations distinguish independent
upper pictures from lower-layer dependencies in those captures. Inventory
checks alone run no decoder and prove no forwarding or recovery behavior.

Compare rungs against the same capture from the decoded 720p source. Its text
labels are source content, not output-rung evidence. Independently labeled
lower-resolution assets are not interchangeable references. Disclose the
extra codec generation. Compare held images against the current capture;
report blank time separately from decoded-only quality.

## Host isolation

Clock and randomness hooks are process-wide. Isolate cases in fresh processes
with one test thread. An ignored child fixture exercised by its parent is
not independent passing coverage. Keep tasks, sockets and teardown with their
original host. Crash discards old flights in both directions without resetting
other hosts. A hold preserves bounded queued traffic without sampling latency
again on release. Partition drops queued traffic.

Simulation models segment boundaries and accepted prefixes, not kernel
offload or Linux syscalls. TCP proof needs partial writes and FIN under
backpressure, not just connection success. Native packet delivery does not prove decoding. Controlled libwebrtc decoding does not establish
browser SDP behavior, UI presentation or perceptual quality. Replaying an
encoded capture cannot qualify a deployed endpoint or route.

## Faults and recovery

Prove the exact fault site and count, atomicity, convergence and fresh delivery.
Compare placements by application outcomes under the same network, not byte
equality. Shared scenarios correlate claims. Preserve each claim's qualifying
case budget and prove conditional assertions were reached. A rejected sibling
MUST NOT hide another failure.

Transition checks permit outstanding intent and pending service installations.
Retirement fences use each owner's generation rather than a global atomic
snapshot. After the final repair/recovery command, exact convergence and fresh
decoded intended-origin delivery MUST complete within the existing 30-second
simulated recovery window. Crash retirement remains bounded from the crash by
20 simulated seconds. Holds and controller stalls last at most five simulated
seconds. These are recovery proof bounds, not new media-quality SLOs.

## Replay identity

Committed inputs gate acceptance. Sweeps and guided discovery are advisory.
Never reroll a failed premise. Replay ordinary cases by exact owner, case and
seed. A missing seed means authored defaults, not zero. Generated failures
require the captured concrete input. Preserve the subnet across placements.

A bundle records selection, explicit settings and checksums. It does not
package sources, tools or binaries. Match the original runtime contents and
owner. Capture supplied files before discovery and consume that copy. Missing
inputs, ambiguous reductions, incompatible versions or unavailable evidence
are infrastructure failures, never product passes. Preserve the child outcome
separately. Do not follow artifacts outside the owned directory.

Property reduction MUST reproduce the same phase, reached assertions and
first diagnostic. Replay both original and reduced inputs without generation.
A reproduced failure remains nonzero. Semantic histories retain the reached
claim and failure phase, not filtered no-ops. Only an unambiguous top-level
reduced history selects concrete replay. Bounded reduction is not global
minimality. Novel inputs are not proof of new behavior.
