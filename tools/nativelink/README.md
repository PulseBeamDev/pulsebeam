# Local NativeLink service for Bazel builds

On a trusted single-user Linux x86_64 machine, eligible development builds,
tests and runs use one managed NativeLink service per user by default. This is
a development policy, not a performance guarantee. Bazel, Siso and the worker
authenticate with mutual TLS. Cold bootstrap needs Python 3, OpenSSL 3 or 4,
and the normal Bazel/Nix prerequisites. First use provisions the pinned
NativeLink binary and host tools and may need network access.

To require the managed service and check authenticated reachability:

```sh
./bazel test --config=nativelink //tools/nativelink:resources_test
```

Success confirms the launcher reached the service. The test may hit a cache
and does not prove worker execution. For execution proof, run the isolated
integration test under [Diagnostics](#diagnostics).

Eligible Bazel and WebRTC/Siso actions share the service's content-addressable
storage (CAS), action cache, scheduler, and worker staging and execution.
Worktrees must use compatible service inputs: the same NativeLink pin, server
and TLS configuration, and worker toolchain and runtime inputs. Each worktree
keeps its own Bazel output base, including analysis, outputs and build locks.
Siso working directories are build-private. Do not share or copy output bases;
Bazel's supported repository and disk caches remain shared. Actions explicitly
marked local or no-remote remain local. The launcher includes the ready worker's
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

If bootstrap fails, use `--config=local` to keep building and check
`v2/autostart.log` for provisioning errors. Autostart rejects incompatible live
services and does not stop them.

For an upgrade or a restart after a credential or port error:

1. Finish builds using the service across all worktrees before stopping it.
2. Check the managed PID in `v2/autostart.json`, the listener PIDs with
   `ss -ltnp`, and the holder of `v2/server.lock` with `fuser` (or
   `v1/server.lock` for a legacy owner). Send `TERM` only to the confirmed
   old NativeLink owner while idle. Do not kill an unrelated listener or move
   in-use state.
3. Use the strict reachability command above from one worktree with the new
   inputs. Once it succeeds, let other compatible worktrees attach.

For rollback, use `--config=local` while draining, then return all worktrees to
the same known-good compatible service inputs. Do not assume the older server
can use caches written by the newer one. If fresh state is needed, move the
stopped, owned `v2` directory aside before starting and checking one client
strictly. This also recovers from malformed stopped-service credentials or
metadata; a fresh state starts with empty NativeLink caches. With intact
state, the next start rotates a valid credential generation near expiry.

## Shared capacity

There is no fixed number of active agents. The shared scheduler admits work
against the CPUs in the service's affinity and 75% of physical RAM, sized at
startup. This leaves memory headroom for local Bazel analysis, agents and the
coordinator. If no matching worker slot has enough resources free, a ready
action waits for capacity. Use the local profile if a worker cannot satisfy a
test's reservation at all.

Per-build client windows are separate from shared admission. The launcher
defaults Bazel to `--jobs` equal to the smaller of 128 and twice the worker CPU
count; an explicit `--jobs` overrides this. In REAPI mode each Siso invocation
allows 32 remote and 2 local jobs. These are not dedicated shares. Scheduler
reservations are not hard OS limits and do not cover client-local work such as
analysis, generators, materialization or agent processes. They do not guarantee
per-agent fairness or p90 latency. When analysis or staging is the bottleneck,
reduce overlap among heavy local builds or tasks rather than permanently
lowering everyone's `--jobs`.

Bazel actions reserve 1 CPU and 2 GiB by default; Siso actions reserve 1 CPU
and 1 GiB. Simulator test actions reserve their four-child budget explicitly.
The worker shares a pool of 64 input blob downloads across all actions; it
does not limit cached-input hardlinking or local work.

Worker heartbeats retain their 2.5-second cadence. The scheduler allows
120 seconds without a heartbeat before treating the worker as stale, instead
of NativeLink's 10-second default. This tolerates loaded-host pauses without
immediately reassigning still-running operations; an unresponsive worker can
therefore take up to two minutes to detect. The scheduler's fallback grace
after an action deadline also becomes 120 seconds; the worker's own input,
command and upload timeouts remain enforced independently. This is not a
guarantee against arbitrary host stalls or resource exhaustion.

NativeLink can join identical in-flight action digests, but matching names in
client progress do not prove that actions joined or ran twice. Each client
still analyzes its graph, hashes inputs and materializes outputs. Sharing an
action or cache does not guarantee deduplication of client uploads.

## Diagnostics

To prove worker execution, authentication, in-flight joining and cache reuse
with isolated Bazel and Siso clients, run the focused integration test:

```sh
./bazel test --config=local --nocache_test_results //tools/nativelink:reapi_integration_test
```

The test starts its own loopback service on temporary ports without using the
managed service or its cache. It also checks the worker's CA roots, localhost
resolution, dual-stack loopback traffic and installer tools inside the remote
action.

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

## Disk usage

At startup, both CAS tiers (service CAS and worker CAS) each target 10% of the
capacity of the filesystem containing the state directory. The action cache
targets 1% of one CAS tier. Matching the CAS targets avoids a smaller worker
tier repeatedly evicting and refetching inputs while staging large concurrent
builds. Bazel's separate shared disk cache has a `400G` target.

These are eviction targets, not disk headroom or hard quotas. Leave room for
executable copies, active action files and worktree outputs. For a foreground
service, `--cache-bytes` can reduce the per-CAS-tier target.

NativeLink is licensed under FSL-1.1-Apache-2.0, which explicitly permits
internal use.
