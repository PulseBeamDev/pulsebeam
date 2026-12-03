# Local NativeLink service for Bazel builds

On a trusted single-user Linux x86_64 machine, eligible development builds,
tests and runs use the shared NativeLink service by default. Each worktree
keeps its own Bazel output base.

```sh
./bazel test //tools/nativelink:resources_test
```

The launcher starts a per-user NativeLink service shared across worktrees.
Bazel, Siso and the worker authenticate with mutual TLS.
Eligible Bazel and WebRTC/Siso actions use its cache and execution scheduler.
Actions explicitly marked local or no-remote remain local. First use
provisions the pinned NativeLink binary and host tools and may require network
access. A cold start needs Python 3 and OpenSSL 3. Each worktree must keep its own Bazel output base;
share the service, not output bases. The launcher includes the ready worker's
pinned compiler host-tools and OS runtime identities in Bazel action properties,
so changes to either cannot reuse an incompatible cached result. The inner Siso
compiler actions use their own compiler host-tools identity and the same worker
runtime identity.

Pass `--config=local` to run without starting or using NativeLink. If
implicit startup fails, the launcher prints the reason and starts Bazel
locally. It does not retry failed remote actions. Use `--config=nativelink`
to require the managed service and fail if it is unavailable. CI, release and
profiling commands, unsupported hosts, and invocations that supply their own
RC or remote transport do not acquire an implicit service. The narrower `--//crates/pulsebeam-libwebrtc-sys:executor=local`
only runs inner WebRTC/Siso offline; it does not disable remote caching or
execution for ordinary Bazel actions. For inner WebRTC local execution with a
shared cache instead, use `--config=webrtc-cache`. Siso REAPI uses strict remote
execution, so a failed remote compile does not silently run locally. See the
[WebRTC build guide](../../crates/pulsebeam-libwebrtc-sys/README.md#build-ownership-and-caching)
for execution and caching boundaries.

## Advanced: foreground service

Use the managed profile for normal development. To run the server in a terminal,
keep it separate from managed state and choose two unused loopback ports. The
server requires either `--tls-dir` with its own credentials or the explicit
`--manual-plaintext` option. Plaintext does not authenticate local clients;
only use it on an isolated machine where all local processes are trusted.

```sh
./bazel run --config=local //tools/nativelink:server -- \
  --state "$HOME/.cache/pulsebeam/nativelink/manual" \
  --reapi-port 55051 --worker-port 55061 --manual-plaintext
```

The command prints the endpoint and state directory. Stop it with Ctrl-C in
that terminal. For foreground mTLS, replace `--manual-plaintext` with
`--tls-dir /absolute/path/to/private-generation`; the generation contains
`ca.pem`, `server.pem`, `server.key`, `client.pem` and `client.key`. Use a
loopback IP SAN and separate server and client leaf certificates. Do not reuse
managed credentials or point the foreground server at managed state.

Set `PULSEBEAM_NATIVELINK_AUTOSTART=0` for foreground clients. With
`--config=nativelink`, pass both Bazel endpoints (`--remote_executor` and
`--remote_cache`) and `--//crates/pulsebeam-libwebrtc-sys:reapi` for Siso.
Use `grpc://127.0.0.1:55051` in the plaintext example, or `grpcs://` for mTLS.
Set the `pulsebeam-host-tools` and `pulsebeam-runtime` Bazel execution
properties to the exact values in the worker's `config.json`, and set
`--//crates/pulsebeam-libwebrtc-sys:reapi_runtime` to that same runtime path.
With mTLS also pass Bazel's `--tls_certificate`, `--tls_client_certificate`
and `--tls_client_key`, and Siso's
`--//crates/pulsebeam-libwebrtc-sys:reapi_tls_dir`. The launcher never supplies
managed credentials for manually configured endpoints.

## Configuration and recovery

Managed REAPI listens on `127.0.0.1:50051`; the worker API uses `127.0.0.1:50061`.
Both listeners require mTLS. State and the private CA and leaf credentials live
under `~/.cache/pulsebeam/nativelink/v2`. The credentials isolate the service
from other UIDs, not from processes running under your UID or from host
administrators. V2 does not adopt or migrate plaintext v1 state or cache files.

If bootstrap fails, use `--config=local` to build without the service. Check
`v2/autostart.log` for provisioning errors. A cold bootstrap requires Python 3,
OpenSSL 3 and the normal Bazel/Nix build prerequisites. If the launcher reports
incompatible state, an expired credential, or an occupied port, first finish
builds in every checkout using that listener. Identify its owner with
`ss -ltnp` and, for managed services, `fuser` on the corresponding
`v1/server.lock` or `v2/server.lock`. Stop a foreground service in its terminal;
for a managed service, send `TERM` only to the confirmed NativeLink PID holding
that state lock. Do not kill a listener belonging to another process or remove
state while it is in use.

A stopped service rotates a valid generation near expiry on the next start.
If the stopped service's credentials or metadata are malformed, rename the
entire owned `v2` directory aside before retrying; the new service starts with
an empty cache. A successful `--config=nativelink` invocation after restart
confirms the launcher reached the authenticated service.

## Resource limits and diagnostics

By default the scheduler advertises all CPUs in the service's
CPU affinity and 75% of the host's total memory, leaving RAM headroom for local
Bazel analysis, agents and the coordinator. Linux handles CPU fairness; there
is no separate CPU percentage cap. Bazel's client window is twice the CPU
capacity, up to 128 jobs; explicit client `--jobs` overrides this. Use the
local profile if a worker cannot satisfy a test's reservation. The shared
capacity is fixed at service startup. These are scheduler reservations, not
per-process limits. Bazel analysis, local generators, materialization and agent
processes are outside worker admission. The worker shares a pool of 64 input
blob downloads across all actions. The pool does not limit cached-input
hardlinking or local work.

Worker heartbeats retain their 2.5-second cadence. The scheduler allows
120 seconds without a heartbeat before treating the worker as stale, instead
of NativeLink's 10-second default. This tolerates loaded-host pauses without
immediately reassigning still-running operations; an unresponsive worker can
therefore take up to two minutes to detect. The scheduler's fallback grace
after an action deadline also becomes 120 seconds; the worker's own input,
command and upload timeouts remain enforced independently. This is not a
guarantee against arbitrary host stalls or resource exhaustion.

To verify authentication, in-flight deduplication and cache reuse with
isolated Bazel and Siso clients, run the focused integration test:

```sh
./bazel test --config=local //tools/nativelink:reapi_integration_test
```

The test also checks the worker's CA roots, localhost resolution, dual-stack
loopback traffic and installer tools inside the remote action. It starts its
own loopback service on temporary ports and does not use the shared service or
its cache. Each worktree still analyzes its own Bazel graph,
hashes inputs and prepares its own outputs. Matching action names in client
progress do not prove duplicate worker execution: NativeLink can join
identical in-flight action digests, while different inputs or flags require
separate actions.

Use the same build-system revision in the worktrees sharing a service.
Autostart rejects an incompatible live service instead of reusing stale worker
settings or terminating another build's backend.

To summarize a retained Siso INFO log, run
`python3 tools/nativelink/siso_summary.py /path/to/siso.INFO`. The summary
reports completed backend cache outcomes and queue times. Matching digests
alone do not prove that concurrent requests were joined.

For an isolated foreground service, `--cpu`, `--memory-kb` and `--cache-bytes`
override automatic sizing. Compare such settings without restarting or retuning
the managed service used by other worktrees.

## Worker isolation

The pinned Nix entrypoint creates an action-owned user/network namespace before
bubblewrap's filesystem/PID isolation. Each action gets IPv4/IPv6 loopback and a
namespace-local dummy interface. The dummy interface
provides non-loopback addresses for stock WebRTC discovery and communication
within the action; it has no host-connected peer or external/default route.
Bootstrap network-administration capabilities are dropped before executing the
action. The entrypoint exposes the action work tree, Nix store, host loader
libraries and a separately pinned OS runtime. That runtime supplies `curl`,
`file`, `tar`, `xz`, CA roots and deterministic `localhost` entries without mounting the
host's `/etc` or home directories. `SSL_CERT_FILE` defaults to the runtime's CA
bundle; an explicit action override is preserved. The runtime identity includes the sandbox policy as well as its packages, so
isolation changes cannot reuse results from an older worker environment. Updating
this runtime does not change the WebRTC compiler host-tools identity. This is a local setup; a
remote host fleet has not been verified.

Bazel actions reserve 1 CPU and 2 GiB by default; Siso actions reserve 1 CPU
and 1 GiB. Simulator test actions reserve their four-child budget explicitly.
Scheduler reservations provide shared admission control, not hard OS limits.
Actions can use more resources than they reserve, and local processes are not
included in that budget. The outer WebRTC GN action and
Siso's local-only generators and archiving remain client-local, with two local
Siso jobs per client. Tests and generators may also stay local when their
contracts require it. The service does not govern every process on the machine.
At startup, each CAS tier targets 10% of the capacity of the filesystem
containing the state directory; the action cache targets 1% of one CAS tier.
Matching the two CAS targets avoids a smaller worker tier repeatedly evicting
and refetching inputs while staging large concurrent builds. These targets do
not preallocate space and are not hard disk quotas; executable copies and active
action files can consume additional space. Leave disk headroom and use
`--cache-bytes` to reduce the targets on a nearly full filesystem.

NativeLink is licensed under FSL-1.1-Apache-2.0, which explicitly permits
internal use.
