# `pulsebeam-simulator`

Deterministic end-to-end verification of the PulseBeam SFU and native agents.
Each authored plan runs in an isolated process with virtual time, seeded process-
wide randomness, shaped networks, real signaling, and invariant-based oracles.

A seed-dependent failure is a reproducible behavior difference, not flakiness.
Do not weaken an oracle or add wall-clock waiting to make a plan pass.

Read the [simulation contract](docs/sim.md) before changing the harness and the
[testing guide](docs/simulation.md) before adding plans, randomness, thresholds,
or failure injection.

## Contributor map

- `src/tests/common/client.rs` adapts scenario operations to complete native-agent desired-state revisions and coherent snapshots.
- `src/tests/common/media.rs` owns deterministic encoded video and audio source behavior used only by simulation.
- `src/tests/common/harness.rs` owns automatic discovery/subscription policy, lifecycle commands, reports, and bounded convergence checkpoints.
- `src/tests/common/oracle.rs` models plan-derived intent and compares coherent control, shard, and client observations.
- `src/tests/native_runtime.rs` is the narrow UniFFI-facing native-runtime vertical slice; the authored scenarios exercise the same runtime through the common harness.

## Native playback contracts

Use `Participant::with_native_playback()` for user-visible playback scenarios.
It observes actual native I420 and uses authenticated encoded samples only to
identify the source by admission, generation, full native track identity and RTP
timestamp. It
does not run an independent decoder or issue keyframe requests because a
polling observer fell behind. Native decoder feedback remains authoritative.

- `BeginNativePlayback` opens a measurement window without waiting. Set
  `after_pause` only after an intentional publication absence; it excludes
  that absence from cadence, not accumulated errors or collector loss.
- `CheckNativePlayback` requires new nontrivial native pictures, changing
  content, the requested dimensions, authenticated current-source samples and
  an actual SDK decoder report. Camera output must be at most 250 ms old with
  no inter-output gap above 500 ms. `DesktopUpdates` uses the existing
  five-second visible-output bound rather than imposing camera cadence.
- `WaitForNativeVideo` bounds first visibility from the step's start. It
  requires new source-authenticated output, current native pictures and exact
  room convergence. A subsequent playback window is a separate, explicitly
  timed continuity claim. Slot replacement also checks the original native
  receiver identity.

Playback source correlation joins actual native ordered-encoded and I420
callbacks independently of best-effort polling retention. Polling loss remains
diagnostic and cannot erase those callback facts. Missing native identity or
metadata revokes source pairings until new actual observations authenticate
them; pre-loss native output is not reused. Native callback collection or
conversion failure still fails playback. Source samples do not establish
complete encoded-stream continuity.

Keep `with_encoded_and_native_decoded_video()` and encoded quality assertions
for scenarios specifically testing encoded forwarding or independent codec
correctness. Those probes retain their own loss/error budgets. Encoded quality
assertions reject native-playback-only observations.

These checks establish native decoded output, not UI presentation. Browser and
production integration evidence remain distinct. A real active-camera freeze
still fails; redesigning the oracle does not qualify unresolved recovery or
publication failures.

## Cluster media qualification

[`qualification.tsv`](qualification.tsv) maps each inventoried endpoint direction,
codec, source structure and capability to its path disposition. Run
`./bazel test //crates/pulsebeam-simulator:media_qualification` to validate the
matrix against the codec fixture catalog. To inspect the expanded cells, run:

```sh
python3 crates/pulsebeam-simulator/scripts/media_qualification.py \
  crates/pulsebeam-simulator/qualification.tsv \
  crates/pulsebeam-testdata/fixtures/codec-inventory-v1.tsv --show
```

`observed` means fresh decoded video in the named witness; `warm` limits that
observation to an already flowing source. `encoded` covers complete media or
packet interoperation without a full decoder claim. `partial` covers specific
regression cases, not every listed permutation. `gap` is an obligation without
that proof, `blocked` names an obligation the current forwarding path cannot
carry, and `candidate` identifies a structure to assess, not a public promise.
`rejected` identifies negative admission, `legacy` a superseded raw-wire path,
and a dash is not applicable. The codec fixture catalog is separate evidence:
replay and recorded observations do not qualify a deployed endpoint or route.

Native RTC is the owned SDK surface. The `rtc-wire` tests instead prepare
explicit per-MID codec/RTX and RTP extension bindings; they do not establish
public SDK support for those shapes. The browser and Linux QUIC have distinct
endpoint adapters even when the same witness exercises interoperation. A codec
in a capability offer is not an applied RTP slot or an admitted publication.
Use the catalog's effective source format and transport's installed binding,
then check fresh output from that incarnation. A missing compatible slot or
unsupported publication returns an explicit non-admission, not a different
codec. Independent RTP encodings are not part of the public contract.

Exercise same-shard and cross-shard routes separately, then provision two
edges joined by a direct peer link. Measure direct LAN and shaped WAN as
separate link classes even when the forwarding implementation is shared.
Use a provisioned region tree for discovery and a diamond with two distinct
relay failure domains for protection. Inter-node RTP requires an authenticated
Fabric association and an acknowledged route accepting the full source emission
set. Single-stream VP8 without a dependency descriptor is qualified between
Linux QUIC endpoints over direct WAN. DD-free VP9 is not eligible on that path.
DATA uses separate record delivery and repair semantics, and Opus tests do not
imply video target selection.

Keep the complete protected WAN UDP payload at or below 1,232 bytes (IPv6
minimum MTU, excluding IP and UDP headers), with SRTP or DTLS overhead charged
inside that limit. Native QUIC uses a separate 1,200-byte UDP payload cap.
For initial deterministic witnesses, retain the existing direct peer cases at
1 ms and 5 ms link delay, then vary delay, jitter, loss, reordering and capacity
on the directed inter-node hop independently of the endpoint legs. Use the
existing 250 ms camera age and 500 ms gap oracles for ordinary playback; for
protected base continuity use a per-picture deadline from source cadence and
fixed playout, not those camera liveness tolerances. The numbers are fixture
bounds, not a qualified network or traffic SLA.

Protection assumes healthy source and receiver, overlapping live base traffic
on two independent routes, surviving capacity including overhead, and enough
playout slack for the qualified impairment. Never infer protection from
control reachability or eventual rebinding. Loss of both routes, a source stop,
or overload beyond the measured envelope must report degraded or unavailable.

## Regional room scale

Run `./bazel test //crates/pulsebeam-simulator:regional_scale_contract` for the
bounded checks. They exercise 63, 64 and 65 offered mesh members; 15, 16 and 17
remote catalog responders; and 31, 32 and 33 declaration interests per lane.
The small room profile checks admission below, at and above a configured quota,
with an established viewer receiving the same source across two gateways.

Use the same workload for larger profiles on Linux:

```sh
PULSEBEAM_REGIONAL_SCALE_ROOMS=512 ./bazel run --config=local //:replay -- \
  --filter sparse_regional_rooms_isolate_catalog_and_delivery_at_capacity \
  --seed 1 --jobs 1 --show-output --artifacts-dir /var/tmp/pulsebeam-regional-scale
```

The report distinguishes offered, admitted and refused rooms, and records WAN
control frames and bytes, simulated elapsed time, and process peak RSS. Counts
are cumulative across churn waves. The default quota is 16 concurrent tiny
rooms in addition to the established viewer. The scenario verifies that all
slots reopen at the end. Declaration-owner tests report logical entry and item
bytes separately from wire traffic; logical bytes exclude allocator overhead.

For the one-million-room workload, use `PULSEBEAM_REGIONAL_SCALE_ROOMS=1000000`
on a separately provisioned runner with sufficient time and artifact storage,
and set `--case-timeout` for that run. It is not part of `//:test`. This workload
offers one million distinct rooms; it does not promise one million concurrent
admissions or establish a fleet capacity or latency SLO.

## Observation boundaries

System fidelity claims use documented SDK/API behavior and end-user media/data
output with expectations derived from application inputs. SDK admission,
remote delivery, native decoding and UI presentation are different boundaries.
Existing production snapshots, events, native statistics and encoded/decoded
observers prove their actual contracts, not hidden state behind those APIs.
Put private structural invariants inline in their production owners with
`assert!` or `debug_assert!`; simulation gates enable those assertions.
Principled named BUGGIFY injection remains valid fault control, not a public
correctness oracle.

Do not add SDK observations for fixture convenience or report population.
A new public observation needs a concrete production consumer and action,
inadequate existing alternatives, a minimal stable semantic surface and
justified compatibility, portability, privacy and maintenance costs.

## Cross-lane histories and source service

Concrete histories compose media/data ownership and bounded application input
with outstanding fault/recovery work. They check progress before repair as well
as final convergence through public delivery and decode.
See [semantic histories](docs/simulation.md#replay-semantic-intent-histories)
for supported policies, replay, budgets and opt-in equal-budget discovery.

Strict source service uses independent application source-event ledgers joined
to actual encoded and native decoded output. Its complete-window deadline is
derived from declared cadence, explicit normalized fixed playout and the clean
link allowance. Sparse uniform content and intentional silence are legitimate;
adaptive playout does not acquire a fabricated fixed age bound. The native ICE
report correlation used to identify active fixture admissions is qualified
against the pinned backend, not a new portable SDK statistics schema.

## Build profile

Simulator runners apply the workspace's Cargo `sim` optimization and safety
settings to the full target-configured Rust dependency closure. Proc macros and
build scripts keep their normal execution configuration, and other owners keep
their normal build configuration. Target-local optimization alone does not
optimize runtime dependencies.

## Commands

See the [contributor testing contract](../../docs/build.md#testing-contract) for
workspace gates and evidence reuse. `//crates/pulsebeam-simulator:fast` runs all
ordinary simulator cases through separate media and membership owners. There is
no fast/slow workload selector; historical `::slow::` case names are ordinary
cases too. Native media/topics/reconnect/close runs in this gate and replay. The
[historical native-str0m DTLS exception](docs/native-dtls-exception.md) is retired;
focused controlled proof does not replace shared browser or production evidence.

- `./bazel test //crates/pulsebeam-simulator:fast` runs the complete simulator gate.
  For media without the separate mixed SCTP/QUIC receipt action on Linux x86_64,
  use `:media_fast`. Membership has its own `:membership_fast` and
  `:membership_replay` targets without native-media dependencies.
- `./bazel run //:replay -- --seed <seed> --exact --filter <name>` reproduces one media case.
  Add `--jobs <count>` to select workers or `--show-output` for grouped full traces;
  `RUST_LOG` controls diagnostic detail. Each invocation prints an owned bundle
  directory. Bazel tests retain it in undeclared outputs; standalone replay can
  select a persistent parent with `--artifacts-dir /absolute/path/outside/checkout`.
- `./bazel run //:sweep -- --seeds <count> --from-seed <first> --filter <name>`
  searches replayable seeds outside merge gates.
- `./bazel run //:replay -- --replay-bundle /absolute/path/to/run-or-case`
  replays retained selection, settings and captured inputs with matching runtime
  contents. Move the whole run directory when transporting a case bundle.
  Set `SIMULATION_BUNDLE_ROOT` to that extracted run directory to use the
  portable command printed after a failure.
- `./bazel run //:replay -- --seed <seed> --exact --filter tests::histories::required_intent_histories --history-search compare --show-output`
  runs opt-in guided/unguided discovery at equal per-arm budgets, not a merge gate.
- `./bazel run //:scoreboard` explicitly regenerates the diffable BWE scoreboard.

See [failure retention and replay](docs/simulation.md#retain-and-replay-generated-failures)
for bundle contents, runtime identity requirements and retention limits.

## Calibrate public-contract detectors

Run the bounded catalog explicitly:

```sh
./bazel test //crates/pulsebeam-simulator:calibration --nocache_test_results
./bazel run //crates/pulsebeam-simulator:calibration_replay -- --replay-bundle /absolute/path/to/run-or-case
```

The weekly/manual `proof-calibration.yml` workflow runs this owner and retains
nonzero failures. Mutant builds are not dependencies of root fast, shipping
artifacts or complete acceptance. Only cheap transform/classification contracts
run in ordinary tool checks. The three public controls themselves run in normal
simulation selection. Compare uncached execution (`wall_seconds` per case) with
Bazel's separate build/cache cost when changing these workloads.

| Defect | Controlled premise | Public rejection |
| --- | --- | --- |
| Local fanout serves only its first recipient | One shard, publisher then two subscribers | Exact source/topic/payload receipt missing at an intended subscriber after a bounded virtual deadline, with positive delivery at the other |
| Remote fanout serves only its first destination | Three shards, sequential admissions with partition size one and round-robin placement | The same per-recipient public receipt contract across both destination shards |
| Negative materialization acknowledgement treated as success | Existing one-shot materialization failure consumed exactly once | Actual admission HTTP 201 instead of 503, observed through the SDK caller's HTTP host |

Controls use the real native SDK and SFU without a private observer. The
materialization control additionally requires SDK retry, successful delivery to
the recovered subscriber, and continued unrelated delivery. Fault bookkeeping
only proves controlled exercise. Send admission and SDK topic readiness never
count as recipient delivery. These topic controls prove forwarding and admission,
not media decoding, presentation, all QoE guarantees or overall test adequacy.

`tools/calibration-transform.py` owns three finite, exact-context transforms.
Bazel generates complete source/compile-data layouts and substitutes exactly one
SFU library into each separately linked, simulation-profile executable. Source
context must match once or generation fails stale. To maintain a site, review
its new context and intended semantic defect together, then run the cheap
`//tools:calibration_contract` and the explicit calibration owner. Do not add
arbitrary operators, edit worktrees or patch generated output.

Calibration retains its runtime proof key, executable target/checksum,
transform checksum and per-file hashes, case/seed, reached premise, requests,
receipts, first public violation and full trace for controls and variants.
Version 8 bundles use `calibration_replay`; ordinary version 7 bundles use the
owning media or membership replay target. Replay requires the recorded finite
transform and runtime contents. Use the original source candidate and owner for
older formats. Moving a bundle does not package its source or toolchain.

Classification distinguishes `control-pass`, `control-failure`,
`detected-public-defect`, `survived-defect` and `infrastructure-failure`. Only a
reached premise and its attributed public violation detect one of these defects.
A no-op or repaired variant survives and fails calibration. Missing evidence,
setup/build failure, unrelated crash, stale context and host timeout are not
detections. Production-inline invariant rejection is a separate boundary, never
an observed SDK violation: this catalog currently requires public detection and
does not infer invariant attribution from panic text or source lines.

BUGGIFY-style injection is allowed, but private structural invariants belong
inline in production owners via `assert!` or `debug_assert!`, executed by the
simulation profile. Never add a private snapshot, diagnostic export or production
observation knob to help a variant fail. A new public observation needs a concrete
production consumer/action, insufficient existing alternatives, a minimum stable
contract, and justified compatibility, portability, privacy and maintenance
costs. A public wrapper over private state or testing convenience is insufficient.
