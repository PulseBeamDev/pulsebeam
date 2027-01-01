# Build and development

Bazel is the supported compilation, generation, and test graph. Run commands
from the repository root. Normal development and full browser acceptance support
Linux x86_64. Linux aarch64 runners support release binary assembly only.

## Host prerequisites

Use a writable checkout/cache and ordinary non-root execution on Linux. Install
[Nix](https://nix.dev/install-nix), with access to its normal `/nix/store`, and
make its `nix` and `nix-build` commands available on PATH. The launcher also
requires `flock` from util-linux. The clean reference
baseline is Ubuntu 24.04 with its standard shell utilities, Git, curl and CA trust,
plus Nix. No distro package-manager setup, host language/compiler installation,
or browser-library installation is part of the supported workflow.

`./bazel` verifies the pinned Bazelisk binary selecting `.bazelversion` and
starts Bazel directly on the host. It does not enter a private OS namespace,
change process libraries, or establish a runtime identity/daemon protocol.

`rules_nixpkgs_core` imports OS packages from `tools/host/flake.lock`.
`tools/host/sdk.nix` supplies concrete glibc startup objects, C/system headers,
zlib and GCC runtime libraries and private archives. It exposes no GCC executables.
Bazel selects LLVM and mold for the build host and the SDK for the target.
LLVM supplies C++ headers and static libc++. The Linux link action uses the
mold binary provisioned by `toolchains_llvm`, not a linker from the host PATH.

The Web SDK and Meet media tests use Chromium and its matching ChromeDriver
from `tools/host/flake.lock`. The Web SDK also checks message delivery, server
restart and retirement of old sessions on Firefox ESR. Bazel supplies both
browser and driver pairs as runfiles. `tools/browser-matrix.json` pins Firefox
and GeckoDriver, and `tools/host/browser.nix` links them to libraries from the
same Nixpkgs lock.
Neither path requires an outer FHS or container environment. The Bazel
repository integration roots the Nix store outputs while in use. Provisioning
failures do not select host substitutes or skip acceptance.

Bazel provisions versioned compilers, Rust libraries, Node/pnpm, Python, Go,
protobuf, native build tools, generators, browsers and drivers. Nix does not
compile PulseBeam or provide another build/test graph. No host language compiler,
package preparation sequence, development container, or language/browser cache
is required. Initial downloads need network access and CA trust; tests use local
fixtures and loopback services, not hosted application services.

To deliberately update the OS input, use the owning flake and review its lockfile:

```sh
nix --extra-experimental-features 'nix-command flakes' flake update --flake path:./tools/host
```

macOS/iOS CI is future work. It needs separate platform validation and Apple's
Xcode/SDK provisioning; the Linux SDK is not a macOS environment.

Missing libraries or failed pinned downloads are errors, not reasons to skip
acceptance. Browsers need working user namespaces or their documented headless
sandbox mode, a writable temporary directory, and available loopback ports.
Privileged perf/network diagnostics and a Docker-compatible daemon are optional
and not prerequisites for the complete test gate. The image loader consumes a
Bazel-built artifact and an optional Docker client/daemon; it does not build images.

## Shared local caches

`.bazelrc` enables Bazel's native fetched-repository contents cache at
`~/.cache/pulsebeam/bazel/repo-contents-cache`. Reproducible external repositories
reuse their extracted/generated directories across worktrees. Pinned Rust archive
checksums are derived from the official release manifest by `//tools:update-rust-pins`,
so tool repositories can reuse both downloaded archives and fetched contents.

For Go, `rules_go` reads the SDK version from `server/go/go.mod`. When changing
it, update the archive names and SHA-256 checksums in `MODULE.bazel` and run
`./bazel test //tools:workflow_contract //server/go:fast`.

Enabling contents caching does not seed repositories already present in an
existing output tree. A successful run that fetches them populates the shared
cache; subsequent equivalent worktrees reuse those directories.
The separate download cache retains Bazel's default location under
`<output_user_root>/cache/repos/v1`. `--repo_contents_cache=` explicitly disables
contents reuse; `--repository_cache=` disables the download cache.

`.bazelrc` also enables Bazel's native disk cache at
`~/.cache/pulsebeam/bazel/disk-cache`. Bazel expands `~` using its JVM user-home
property. This persistent, per-user directory is shared by local worktrees and
concurrent agents. Bazel supports concurrent cache readers/writers and validates
artifact digests; no cache daemon, wrapper protocol or remote service is needed.

Output state is **not** shared: `./bazel` defaults to the worktree-local
`.bazel/output` directory for its `output_base`, with separate servers, analysis
state, execution roots and locks. `.bazel/` is ignored by both Git and Bazel's
package discovery. Removing the worktree, including with `git worktree remove`,
removes its output state too. Stop active builds first; `./bazel shutdown` stops
that worktree's server before removal. Shared caches remain available to other
worktrees and need their own retention policy. The launcher and `dev wt` use a
bounded set of shared lock files under `~/.cache/dev/worktree-locks` so supported
builds cannot overlap retirement of the same worktree. Lock shards can also
briefly serialize unrelated worktrees. Direct Bazel invocations outside the
launcher do not participate; stop those builds before removing a worktree.

Use `./bazel clean --expunge` to discard output state without deleting the
worktree. Explicit `--output_base` startup arguments still override the local
default; outputs outside the worktree are then your responsibility. Do not
configure a common output base or copy one worktree's output state into another.

Existing output bases under `~/.cache/bazel/_bazel_<user>/` are not moved or
automatically deleted. The first run with the local layout recreates output
state using the shared caches. For a one-time cleanup, identify an old output
base by its `DO_NOT_BUILD_HERE` file, which records its workspace path. Confirm
that no build needs it, then run from a surviving checkout:

```sh
./bazel --output_base=/absolute/path/to/old-output-base clean --expunge
```

This also works for output bases whose worktrees were already deleted. Clean
only individually identified output bases, not the whole user cache directory.

On a trusted Linux x86_64 machine, eligible development builds and tests use
the shared per-user NativeLink worker over
mutual TLS. Use `--config=local` to use the disk cache without starting a
service. Pull request CI selects NativeLink explicitly; release and profile
builds do not select it implicitly.

Declared SDK/browser files, toolchains and action arguments remain part of the
action keys. The cache does not weaken checks or make results from a different
runtime reusable.

### Manage shared storage

On Linux with the project RC, `./bazel` targets 10% of the disk cache filesystem
or the available bytes, whichever is smaller. Bazel starts collection after 30
seconds idle. Check the output base's `java.log` for bytes reclaimed. A busy
collector may need another idle interval. Override with
`--experimental_disk_cache_gc_max_size=20G`, for example. The project RC defaults
to 1 GiB when probing fails or a custom RC prevents launcher sizing.

At startup NativeLink targets 5% of capacity or half the available bytes, whichever
is smaller, for each of its main and worker content stores. The action store gets
1% of that calculation on its filesystem. The fallback per content store is
512 MiB. A manual server's `--cache-bytes` overrides the per-tier default.
Running workers retain their settings until restarted.

These are eviction targets, not hard quotas. Repository contents use Bazel's default
14-day unused-entry policy, with the same 30-second idle delay. That policy does
not bound their size. The separate download cache and worktree output state are
not covered by the action-cache target. `--disk_cache=` explicitly disables
action caching for diagnostics.

Native input-tree memoization avoids repeated Merkle-tree construction within a
command, including when using the disk cache. Its default 1,000-entry bound is
not a guarantee of retained useful entries: soft references can be reclaimed.
Tests defer runfiles symlink creation until local execution needs it; ordinary
build commands retain their default behavior. Filesystem watching reduces scans
for locally edited checkouts. Use `--nowatchfs` for network filesystems edited
from another machine, where native watching cannot reliably detect changes.

A fresh worktree still starts its own Bazel server, analyzes the graph, hashes
declared inputs, and prepares cached outputs, even when all build and test
results are cached. Repository contents caching does not share in-memory
analysis state. A “fetching” progress message need not represent a network
download. To measure
first-run overhead separately from a warmed server, capture `--profile=<path>`
and `--build_event_json_file=<path>` in a fresh worktree, then repeat the same
command there. The build-event runner counts and cached test summaries distinguish
execution from disk-cache hits and internal materialization.

On a trusted single-user Linux x86_64 host, first use needs Python 3,
OpenSSL 3 or 4 and network access. For bootstrap failures inspect
`~/.cache/pulsebeam/nativelink/v2/autostart.log`. The service credentials
there do not isolate processes running as the same user. The launcher keeps
the latest 4 to 8 MiB once the log fills. Before restarting,
finish builds across worktrees and confirm the owner in `autostart.json`
matches the listener. Never remove live state. Check connectivity with
`./bazel test --config=nativelink //tools/nativelink:resources_test`;
a cache hit confirms reachability, not execution.

If you use the dev harness, run `dev wt storage` to compare output, cache and
log sizes. Shared extents and compression mean the rows do not add up to
reclaimable space. Check free space separately with `df -h`.
Old generations and experiments are report-only. A missing lock observation
does not mean a directory is abandoned. Legacy v1 launchers lock files inside
the directory itself. Removing it could let two launchers lock different files
at the same path.

For offline review, stop builds and prevent new starts across all worktrees,
including older checkouts and manual servers. Verify the exact path, ownership,
generation, process and lock state. Keep the directory if any are uncertain.
Retiring confirmed obsolete state requires separate operator approval; neither
worktree cleanup nor active cache eviction retires it.

## Entrypoints

```sh
./bazel build //:server //:cli //:native //:web //:react //:meet //:docs
./bazel test //:fast --test_output=errors
./bazel test //:test --test_output=errors
./bazel test //:interop --test_output=errors
```

| Gate | Purpose |
| --- | --- |
| `//:fast` | Unit/integration tests, isolated TCP and membership simulation, source conformance, formatting and inexpensive tool contracts. No distribution assembly, browser fixtures, Meet export or docs site. |
| `//:check` | Compiler, architectural, generated-interface, package-consumer and artifact contracts. This is not the cheap feedback loop. |
| `//:slow` | Meet browser acceptance. |
| `//:formal` | Required formal proofs and their owner witnesses. |
| `//:test` | Ordinary acceptance without libwebrtc: `//:fast`, `//:check`, `//:slow` and `//:formal`, including Rust-pin validation. |
| `//:interop` | Separate required job for pinned libwebrtc, codec fixtures, Web browser interoperability, transport conformance, admission refinement and media simulation. |

Test installed production binaries and image artifacts separately from
`//:test`, with the actual [release configuration](./releasing.md). The root
fast gate checks release planning without assembling release archives.

On Linux x86_64, the Meet browser gate also runs a fixed, offline Bombadil
lobby contract. To run it alone or start separate discovery after provisioning:

```sh
./bazel test --config=local //apps/meet:bombadil_contract
./bazel run --config=local //apps/meet:bombadil_explore
```

The contract checks observable invalid-endpoint feedback and recovery in the
shipped export. Its negative controls require a property violation and reject
a run that never exercises the edit. The separate exploration command runs
fresh each time and is advisory, not a substitute for the fixed contract or
the live Meet browser proof.

Owner targets are authoritative for selection and dependencies. An owner's
`:fast` may include package contracts and need not have the root cheap gate's
cost. Ignored exploratory cases, advisory seed sweeps and privileged diagnostics
remain outside ordinary acceptance. Run the media simulator through `//:interop`, replay or sweep.
Focused simulation evidence does not waive shared browser or production checks.

Simulation libraries retain optimization level 2, debug assertions and overflow
checks. Named `dev`, `release`, and `profile` configurations preserve the relevant
panic/assertion settings; use those build configurations for runtime binaries,
not abort-panic settings for libtest.

### Find and run one test

Bazel identifies targets, not individual Rust cases. For example, find the
Rust tests that directly include `src/rtcp.rs`, then list the RTCP cases in
the unit target and run one by its full name:

```sh
pkg=//crates/pulsebeam-rtc
./bazel query "kind(rust_test, rdeps($pkg:*, $pkg:src/rtcp.rs, 1))"
./bazel run --config=local "$pkg:unit_tests" -- \
  rtcp::tests:: --list --format=terse
./bazel test --config=local "$pkg:unit_tests" --test_output=all \
  --test_arg=--exact \
  --test_arg=rtcp::tests::rejects_short_typed_feedback
```

Check for `1 passed`. A stale name can give a green Bazel result with **zero
tests run**. For targets that already supply case names, or for simulator
filters, see [focused verification](#iterate-narrowly-accept-completely).
For full-workload evidence, rerun without `--test_arg` or filters.

## Local client examples

For caller-owned RTP, build the [Native packet client](https://github.com/PulseBeamDev/pulsebeam/blob/main/agents/pulsebeam-agent-native/examples/packet_client.rs)
with `./bazel build //agents/pulsebeam-agent-native:packet_client`. It is a library,
not a capture or playback application.

For Meet, start the server and `//:meet_dev` as shown under
[development servers](#local-development). On an isolated host, issue a token:

```sh
./bazel run //:cli -- token --room demo --participant alice
```

Open `http://localhost:3000`, set Server URL to `http://localhost:7070`,
enter room `demo` and the token, enable capture and join. Repeat with a
different participant in another tab. Never expose public development
credentials or use them against a hosted demo.

## Native and WebRTC checks

Build the caller-driven Rust library with `./bazel build //:native`. Run its unit
tests with `./bazel test //agents/pulsebeam-agent-native:unit_tests`. These
targets do not use a device stack or libwebrtc. For the optional socket helper,
build `//agents/pulsebeam-agent-native:pulsebeam-agent-native-udp`.

Run `./bazel test //:interop` separately for the pinned libwebrtc peers,
including the controlled network and loopback checks.

## Profile installed-binary media

Use the release configuration for timing comparisons. Run each revision on
the same Linux runner with the test-result cache disabled:

```sh
./bazel test --config=release //release:regional_media_contract \
  --nocache_test_results --test_output=all \
  --test_arg=--profile-viewers --test_arg=1 --test_arg=4 \
  --test_arg=--profile-seconds --test_arg=4
```

The default publisher uses H.264. To profile AV1 instead, append
`--test_arg=--profile-codec --test_arg=av1` to the command. To measure only
ICE-TCP, append `--test_arg=--profile-transport=tcp`. Use `udp`
instead for UDP only. Without this option, clients choose among the server's
advertised candidates. This setting does not change the inter-node path.

Each load point uses fresh, room-scoped identities. The check matches each
viewer's decoded source to the admitted publication and verifies the active
WebRTC codec, selected transport and media protection on both client legs.
Client payload numbers are local to each connection.

The `release-profile.json` test output contains first-decode latency, gaps between
decoded frames, server CPU and resident memory, aggregate loopback bytes, and
participant cleanup time. To investigate a stall, compare the publisher's
`peak_submit_gap_ms` with each viewer's `peak_gap_ms` (SDK delivery) and
`native_callbacks.peak_gap_ms` (decoded frames before polling). Check the end
times too: the largest gaps may occur at different times. None of these fields
measure screen presentation.

The publisher and viewer `rtc` fields are cumulative WebRTC snapshots, not
deltas over the playback window. Retransmission packet counts can include
padding and do not establish successful repairs.

The sweep stops at the first point that misses its playback checks. For
ICE-TCP, check `ice_tcp_admission_refusals` before interpreting timeouts.
Viewers share a loopback address and can reach the per-IP limit. The counter
measures refused attempts, not distinct viewers.

Keep the raw report, including any incomplete point. It records the Bazel
compilation mode and the server and client binary digests. Save the command
too: `opt` alone does not identify the release configuration. Do not use
`fastbuild` playback gaps to estimate release capacity.

The fixture runs two server processes and all clients on one host, with a
single regional path and one low-motion 160 × 96 source at 10 FPS. It does not
measure physical network redundancy, realistic bitrate mixes, or a production
admission limit. Use `//crates/pulsebeam-simulator:production_soak` for the
separate deterministic protected-path churn and cleanup checks.

## Testing contract

### Keep the QA loop fast

Nearly all behavioral coverage must run very fast. Use deterministic end-to-end
simulation of real production logic for system behavior, with virtual time and
execution faster than real time. Broad coverage is a reason to improve the
simulator, not to replace the system with mocks or retreat to isolated unit
proof. Keep narrow local behavior in direct unit tests.

Every QA change must maintain or improve feedback speed, reliability, meaningful
coverage, and maintenance cost. Reuse fixtures and scenarios, remove redundant
work, and optimize the harness before adding more machinery. Slow simulations
are an infrastructure problem to fix; relabeling them `slow`, adding workers,
weakening assertions, or cutting meaningful cases is not that fix.

Treat browser automation as expensive and flakiness-prone. Keep it exceptional,
narrow, and mostly smoke tests for browser-only behavior. Put behavioral and
property matrices in fast deterministic tests, not browser sessions. Any added
real-boundary cost must name the unique regression that simulation cannot
faithfully detect and use the smallest smoke that detects it.

For workload changes, report uncached execution cost before and after, separately
from build/cache time, and explain preserved fidelity. New cost must earn its
place; test counts are not an achievement. These are design and review duties,
not flaky wall-clock assertions. Existing required gates still apply until an
explicit migration removes their obsolete proof.

### Compare QA costs

Pin the clean before-image and candidate, exact owner selections, reached
workload, host, and concurrency before comparing cost. Keep a separate reviewed
scope file outside the evidence bundle. Match existing workloads and record
truly new obligations separately. Prefer retained pre-change measurements. If
an approved comparison permits a missing sample to be rerun, use the untouched
before-image and record its actual collection time as retrospective.

Run at least three uncached tests per side with the build warmed. Record cold
construction, cache hits, and the same edit invalidation separately. Pin a
Rust crate that is built by both revisions. For the invalidation sample only,
set its `per_crate_rustc_flag` to `-Cdebuginfo=limited` and pin the owners
expected to rerun. Confirm that the crate compiled locally rather than being
fetched from cache and that unaffected owners reused their original attempts.
Use `--test_env=GO_TEST_WRAP_TESTV=1` for both sides when the suite includes Go
conformance tests so their XML records the test cases. Keep the same-run Bazel
event stream, profile, test outputs, elapsed time, and peak RSS.
On Linux, formal owners write per-command elapsed time, exit status, and peak
RSS under `proof-resources/` in the same test output archive as the proof.
Retain those archives and pin the expected roles and exit statuses in the
scope, including nonzero negative controls. Keep runs serial on the same
reference host. The checker reports the formal tier's added median
critical-path time without a fixed cutoff. Peak RSS remains capped at 4 GiB
per proof process.

Check the retained bundle from the clean candidate checkout:

```sh
PB_QA_COST_SCOPE=/path/to/reviewed-scope.json \
  ./bazel run --config=local //tools:check_qa_evidence -- \
  --stage=cost --artifacts=/path/to/measured-cost-bundle
```

The checker compares reached coverage, warm medians, and edit invalidation.
It reports its own elapsed time and peak RSS separately. A passing checker
unit test is not a cost comparison; missing or incomparable measurements leave
the comparison incomplete.

### Client QA boundaries

| Behavior | Authoritative proof | Fidelity limit |
| --- | --- | --- |
| System policy: loss, recovery, ordering, history and cross-worker behavior | Deterministic native/SFU simulation | Component models do not replace the integrated system oracles. |
| Supported emitted JS/WASM ABI and lifecycle paths | Web owner's pinned-Node artifact tests | Instantiate real emitted WASM and call generated exports. Controlled sender completions exercise ownership and cancellation, not negotiated RTC, codecs or browser compatibility. Node is a QA host, not a supported browser substitute for applications. |
| React lifecycle, capture and playback policy; Meet join, identity, topics, credentials and Leave | Owner component tests in pinned Node with real React and Happy DOM | Render production hooks and component trees with effects, subscriptions, events and unmounts. Only external runtime snapshots, capture, geometry and playback outcomes are modeled. No real layout, decoding, autoplay security or connected-media claim. Credential observation covers exercised flows, including transient effects, not every possible application path. |
| Irreducible Web-platform glue and displayed Meet media | Required Web and Meet browser owners | Shipped SDK and Meet export with a local SFU. The SDK checks decoding, restart fencing and gesture-sensitive recovery; Meet checks advancing selected sources and old-track retirement. Neither proves public hosting. |

Put a new behavioral test in the narrowest faithful owner above. Admit a browser
assertion only when it names a unique **PulseBeam platform regression** that
narrower proof cannot catch; testing the browser's general API conformance is not
the goal. Keep policy and lifetime matrices out of browser sessions.

Root `//:fast` includes Web registry tests and React/Meet component tests.
Component tests exercise generated Web handles without a Meet production
export, package installation or browser provisioning. Artifact, package-consumer
and Meet browser checks remain required in `//:test`. The Web browser check runs
in `//:interop`. The browser owner uses pinned
tooling, shipped artifacts, an owned local SFU and a packed React fixture.

### Required Linux transport host

Root `//:check` and complete `//:test` require IPv4/IPv6 loopback, dual-stack
UDP and actual UDP segmentation/GRO payload exercise. The UDP
`//crates/pulsebeam-udp:transport_conformance` owner covers raw packet
contracts. In `//:interop`, `//crates/pulsebeam:transport_conformance` adds one production SFU
with concurrent threaded libwebrtc IPv4/IPv6 selected pairs and bidirectional
recipient application payloads. Missing capability, missing evidence or failed
cleanup fails qualification rather than passing as a skip.

Use a Linux host with IPv6 enabled on loopback and kernel UDP offload support.
No routed/global IPv6, hardware NIC, sysctl mutation or privileged test networking
is required. The WebRTC witness supplies explicit loopback interface enumeration,
not a virtual packet network; stock native interface discovery retains its
separate production-native proof. Simulation still owns behavioral matrices,
while these small real-boundary witnesses catch kernel and native socket/family
integration regressions it cannot establish.

The server requires Linux. Reuseport selection needs no privileged setup;
a socket hint is not ICE authentication. Dataplane FIFO scheduling is best
effort and does not require granting `CAP_SYS_NICE` for startup. Supply
a current [leap-second policy](./deployment.md) covering startup UTC. Replace
it atomically before expiry; the server checks every minute. Only attest
`--unsmeared-utc` with unsmeared time and a correct `CLOCK_TAI` offset.
Absent reliable discipline, absolute uncertainty is unknown even if the
media clock keeps advancing.

### Choose proof that earns its cost

Choose the smallest deterministic, faithful proof in this default order: **unit,
simulation, simulation property, integration, end-to-end**. Scope and cost are
separate: end-to-end application behavior can run in a fast simulation without
a browser or wall-clock waiting. Keep genuinely irreducible expensive proof in
an honest owner route without making it optional in complete acceptance; that
classification does not excuse avoidable cost.

Retain a higher-tier check only for a distinct failure that needs that boundary.
Similar scenarios across language, wire or platform boundaries are not
automatically redundant. Each test addition, relocation or deletion needs a
meaningful regression argument. New tests must earn their maintenance cost;
migrations must preserve unique proof, complete the cutover and remove the
obsolete path.

Consolidate compatible assertions around shared setup and reports. Assert direct
resulting state and externally visible effects, not source/bundle spelling or
private call ordering. Avoid fixed sleeps, post-run rejection that hides failed
liveness, and silent conditional non-exercise. Generated failures must be
reproducible with deterministic seeds and retained regression inputs/artifacts.
Provisioning failures are errors, not passing skips; exceptions must be narrow,
explicit and attributable.

Correctness tests assert semantic, resource and protocol bounds. Host runtime,
throughput and scale measurement belong in benchmarks, not flaky wall-clock
speed assertions. Counts and coverage quotas do not enforce proof quality.

### Preserve isolation and attributable evidence

Let Bazel schedule independent owners using declared resources. Simulator test
actions reserve one CPU per child from the same owner-local worker budget;
standalone replay honors `--jobs`. Each simulator case still gets a separate
process and one libtest thread because virtual-clock/RNG hooks are process-wide.
Never execute its manual raw libtest binary from an aggregate. Controlled native
worlds and browser ports/sessions retain their owner-local serialization.

Normal simulator output identifies case, seed selection (`committed` means the
case's authored defaults), outcome, elapsed host time and exact replay command.
Each invocation prints an owned evidence directory with its replay-runtime
key, captured inputs and full failed-case stdout/stderr. Bazel tests use
undeclared outputs; standalone replay accepts `--artifacts-dir` for a persistent
parent outside the checkout. Use `--replay-bundle` to restore retained settings
and inputs with the same owner and runtime contents. Use `--show-output` for
grouped diagnostic traces; `RUST_LOG` still selects tracing detail. Scoreboard
regeneration explicitly consumes grouped metrics.

To attribute a test result to the current checkout, retain a fresh
`--build_event_json_file` outside the source tree along with the indicated test
outputs. The invocation’s `workspaceStatus` contains its source revision, dirty
flag and fingerprint. Join it to the `testResult` for the configured target,
run, shard and attempt. `cachedLocally` or `executionInfo.cachedRemotely` means
the current invocation reused evidence; original logs and timing do not become
fresh. Use `--nocache_test_results` when measuring new execution. A dirty
fingerprint attributes sources but does not package them.
See [simulation limits](https://github.com/PulseBeamDev/pulsebeam/blob/main/design/simulation.md)
for seed and replay identity.

### Iterate narrowly, accept completely

After a simulator edit, run related cases in one build. Repeat `--filter` with
`--exact` to require every named case. Each gets the same seed window, its own
process and a separate replay command. Omit the seed to use authored defaults.

```sh
./bazel run //crates/pulsebeam-simulator:iterate -- --jobs 2 --exact \
  --filter tests::video::selected_fabric_temporal_dd_reaches_local_webrtc_decoder \
  --filter tests::video::selected_fabric_temporal_dd_reaches_cross_worker_webrtc_decoder
```

`iterate` keeps production libraries optimized but skips optimization of the
test crate. Use it for short edit loops, not qualification or performance
measurements. For longer runs and confirmation, use `//:replay` with the same
selection. To localize a regression, compare the same cases and seeds on a
known-good revision and the candidate. Compare the first differing output in
grouped traces, not just the final totals. Bundles require the original runtime.

Rust libtest combines positional filters with **OR**. Adding a name with
`--test_arg` does not narrow a target that already supplies names. To isolate a
short [Linux transport case](#required-linux-transport-host), run the exact
witness helper from the checkout root with Python 3:

```sh
./bazel build --config=local //crates/pulsebeam:transport_conformance &&
  python3 crates/pulsebeam/qa/exact_rust_witnesses.py \
    bazel-bin/crates/pulsebeam/transport_conformance \
    participant::core::fabric_tests::remote_member_data_keeps_the_channel_across_session_replacement
```

Expect `1 passed`. The helper rejects missing, repeated or ignored cases and
limits the batch to 20 seconds. For longer cases and acceptance, run the full
owner:

```sh
./bazel test --config=local //crates/pulsebeam:transport_conformance
```

Run the exact affected proof, then the nearest owner's fast gate while iterating.
Use an exact slow test only when debugging that boundary, not an aggregate slow
run per slice. Freeze the integrated candidate and run `./bazel test //:test`
once for final acceptance, including all existing browser boundaries.

Report actual execution versus cached results and any resource limitations.
Reuse valid evidence unless it is missing, stale, contradictory or needed to
reproduce a finding. After a repair, rerun affected owners, including every
affected browser boundary for shared changes, and reuse unaffected passing slow
evidence rather than repeating complete acceptance. Never change the tested
candidate while verification is running.

## Local development

```sh
./bazel run --config=dev //:server -- --dev
./bazel run //:web_dev -- --port 4173
./bazel run //:meet_dev -- --port 3000
./bazel run //:docs_dev -- --host 127.0.0.1
./bazel run //apps/meet:preview -- --listen 3000
./bazel run //docs:preview -- --host 127.0.0.1
```

Arguments after `--` go to the application/tool. The Web example is served from
built SDK/example assets. Meet defaults to `http://localhost:7070` in development;
set `NEXT_PUBLIC_PULSEBEAM_SERVER_URL` to override it. Its static production export
uses `https://demo.pulsebeam.dev`. Docs retain VitePress/Mermaid behavior.
Generated dependencies are graph edges, not a required RTC-before-Web or
Web-before-React preparation order. Outputs live under `bazel-bin`.

## Formatting, generation and incremental changes

```sh
./bazel run //:fix
./bazel build //crates/pulsebeam-proto:pulsebeam-proto
./bazel build //agents/pulsebeam-agent-web:uniffi_bindings
```

`fix` applies unambiguous machine-applicable Clippy suggestions, then formats
source with provisioned Rust/JS tools. Its Clippy pass requires compiling Rust
code: repair compilation errors explicitly before retrying `fix`. Normal
builds/tests never write tracked generated sources. Rust interfaces, `.proto`
files, manifests, generator configuration and locked dependencies are declared
inputs; change those rather than generated output. SDK and application outputs
rebuild transitively. An unchanged build reuses completed generation actions.

When changing the Web runtime or wasm-bindgen pin, first run
`./bazel run --lockfile_mode=update //tools:update-rust-pins -- --proof-manifest-only`
and refresh `Cargo.lock` before the full projection.
After changing authoritative Rust manifests, toolchain/generator pins or lock
metadata, run `./bazel run --lockfile_mode=update //tools:update-rust-pins`, then
`./bazel mod deps --lockfile_mode=update`, and review the derived files.
Normal commands reject stale lock metadata rather than rewriting tracked files.
For Rust toolchain or build-tool changes, repin the build-tool universe with
`CARGO_BAZEL_REPIN=1 CARGO_BAZEL_REPIN_ONLY=build_tools ./bazel mod deps --lockfile_mode=update`.
If protobuf lock inputs resolve under `@@//.bazel/output`, regenerate from
the original lock with the intended inputs in a clean checkout using
`./bazel --batch --output_base="$(mktemp -d)" mod deps --lockfile_mode=update`.
Verify portability with `./bazel test //tools:rust_pins_contract`.
Refresh [editor assets](ide.md) after dependency/generated-input changes.
Remote caches and execution are optional optimizations, never correctness inputs.

## Calibrate public-contract detectors

Run the bounded catalog explicitly:

```sh
./bazel test //crates/pulsebeam-simulator:calibration --nocache_test_results
./bazel run //crates/pulsebeam-simulator:calibration_replay -- --replay-bundle /absolute/path/to/run-or-case
```

Calibration checks whether seeded faults trigger the intended detectors.
The weekly/manual workflow retains failures. These mutant builds are not
part of ordinary acceptance. Replay with the calibration owner, not `//:replay`.

## Simulation and performance utilities

```sh
./bazel run //:replay -- --seed 4711 --filter tests::bwe
./bazel run //:sweep -- --seeds 24 --from-seed 1 --filter tests::bwe
./bazel run //:scoreboard
./bazel run //:benchmark -- --save-baseline main
./bazel run --config=profile //crates/pulsebeam-udp:benchmark -- 100000
./bazel build --config=profile //:server
```

Replay and sweeps select explicit seed windows. Sweeps are advisory, print
reproduction commands, and do not weaken committed merge gates. `scoreboard`
explicitly updates `bwe-baseline.txt`; review its diff. Criterion reports remain
under `target/criterion`. The UDP benchmark prints fixed-workload throughput,
thread CPU, allocation counts and I/O-processing latency percentiles. Compare identical sample counts,
builds and CPU placement. These synthetic Linux loopback batches include
syscalls and receive iteration but exclude readiness waits, so the tails
are not network latency. Keep raw results outside the checkout.

Profiling builds retain optimized code, symbols and
frame pointers. The server's `:6060` metrics/pprof endpoints remain available.
Capture a profile with an OS HTTP client and inspect it using:

```sh
./bazel run @rules_go//go -- tool pprof -http=:8080 cpu.pprof
```

Kernel perf privileges, CPU affinity, packet capture and network configuration
remain optional manual procedures. They are never requested by an ordinary gate.
