# PulseBeam WebRTC bindings

`pulsebeam-webrtc-sys` owns PulseBeam's low-level Rust bindings, CXX bridge,
C++ adapters and native build integration. Use the higher-level
[native agent](../../agents/pulsebeam-agent-native/README.md) for application code.
Bazel is the supported build and test entry point. Cargo metadata supports
workspace dependency maintenance and IDE discovery, not standalone compilation.

[The repository rule](repositories.bzl) pins the unmodified Google WebRTC
revision and checks its libvpx dependency for the Linux x86_64 build.
The shared SDP integration retains established sender declarations through
nonterminal direction pauses while keeping media admission direction-gated.
The original receive-continuity witness passes in core and native flavors.
No downstream WebRTC or libvpx patches are applied.
Qualification covers the core/native fast and focused SDK suites, deterministic
media replay and the native-agent consumer path. Physical-device behavior and
other platforms require separate qualification.

## Build and test

Use Linux x86_64 with the repository's [host prerequisites](../../docs/build.md#host-prerequisites).
From the repository root:

```sh
./bazel build //crates/pulsebeam-libwebrtc-sys:pulsebeam-webrtc-sys
./bazel test //crates/pulsebeam-libwebrtc-sys:fast --test_output=errors
./bazel test //crates/pulsebeam-libwebrtc-sys:runtime_tests --test_output=errors
```

Ordinary commands run locally using the disk cache. On a trusted single-user
Linux x86_64 machine, `--config=nativelink` opts into the shared
[NativeLink worker](../../tools/nativelink/README.md) for eligible Bazel and
WebRTC/Siso actions. First use may require network access to provision the
pinned service and host tools. With that profile, the narrower
`--//crates/pulsebeam-libwebrtc-sys:executor=local` only runs inner
WebRTC/Siso offline; ordinary Bazel remote actions remain enabled.

Core is the default and does not open platform audio or capture devices. Select
native for the entire configured dependency graph to enable the Linux desktop
backend:

```sh
./bazel test //crates/pulsebeam-libwebrtc-sys:runtime_tests \
  --//crates/pulsebeam-libwebrtc-sys:flavor=native --test_output=errors
```

There is one Rust dependency label for both configurations. Its Rust feature
cfgs and native GN inputs use the same package-owned flavor setting. Cargo
feature unification and per-dependency flavor labels do not select native code.
Tests requiring physical devices or external services are not default acceptance.
Other target platforms are not yet supported by the Bazel integration.

## Choose a session runtime

Use `Session::builder` for production. For controlled tests, acquire a
`ControlledWorld` in an isolated process and register one endpoint per peer on
its network. Pass `world.runtime()?.with_endpoint(&endpoint)?` to
`Session::with_runtime`. Keep the endpoint open while using the session.
Advance time and pump work on the thread that acquired the world. Release
sessions and retained logging contexts before dropping the world.

## Select audio input

Sessions default to headless PCM. Set `SessionBuilder::audio_processing` to
configure libwebrtc's built-in processor for the factory. Injected PCM has no
render delay or microphone gain feedback, so it cannot use echo cancellation
or adaptive analog gain. Mixing and jitter-buffer playout stay in libwebrtc.

With the native flavor, select an `AudioDeviceLayer` using
`SessionBuilder::native_audio`. The factory opens the selected backend on its
worker. Initialization failure fails the build rather than selecting a different
device. Enumerate and select devices on the session before publishing a
microphone track.

For already encoded Opus, use `SessionBuilder::encoded_audio` instead of PCM,
processing or device capture. `Session::push_opus` takes an encoded frame, not
an RTP packet. Successful submission does not confirm delivery.

## Prepared media facts

Select codecs from the factory's directional capabilities and pass them to
`Session::set_rtp_codec_preferences`. The bridge preserves the SDK's codec
metadata, including the payload type associated with repair.

To change encoding limits, read `Session::get_sender_parameters`, edit the
encodings and put them back with `set_encodings`. Submit that snapshot to
`Session::set_sender_parameters` on the same sender. Another read on that
sender invalidates the earlier transaction.

`Session::transceiver_applied_local_cname` reads the exact sender's CNAME
from its currently applied native local description. RID-only streams retain
this value natively even when serialized SDP and `GetParameters` omit it.
The accessor returns no value before application or after close, preserves raw
bytes, and does not start a `GetParameters` transaction or alter its SDK snapshot.
Use `Session::set_local_description_auto` to generate and apply the local
description before reading `Session::descriptions`. Serializing a
RID offer and reparsing it through `set_local_description` discards CNAME facts
that SDP cannot represent.
Pass these actual observations to the shared core's local SDP context rather
than inferring CNAME from unrelated media.

## Lifetime instrumentation

The focused teardown and callback suite can instrument the native implementation
with AddressSanitizer in either flavor:

```sh
./bazel test //crates/pulsebeam-libwebrtc-sys:lifetime \
  --//crates/pulsebeam-libwebrtc-sys:asan --test_output=errors
./bazel test //crates/pulsebeam-libwebrtc-sys:lifetime \
  --//crates/pulsebeam-libwebrtc-sys:asan \
  --//crates/pulsebeam-libwebrtc-sys:flavor=native --test_output=errors
```

These test targets use the matching declared Chromium Clang 24 linker and ASan
runtime. The application toolchain is unchanged. Rust code itself is not
instrumented by this native lifetime configuration.

## Build ownership and caching

`repositories.bzl` acquires the pinned WebRTC and depot_tools revisions, their
DEPS inputs, prebuilt tools and Bullseye amd64 sysroot. After normal upstream
hooks, it hashes the unpatched compiler view once as a deterministic source
manifest. Acquisition can use the network.
The locked Nixpkgs dependency
provisions package-local host tools, separate from the upstream target sysroot
and native desktop libraries.

`native_build.bzl` declares the whole native build action. Its source-content
input is the manifest, avoiding recursive checkout tracking on each build. The
GN client locates the immutable checkout through the manifest’s repository
symlink and stages an action-owned tree of upstream symlinks, owned adapters
and generated bridge outputs. Staged upstream file copies retain their bytes.
Bazel’s normal symlinked Linux sandbox and standalone execution are supported;
copied or hardlinked sandbox input staging is not. The client then invokes GN
and Siso. The GN overlay compiles WebRTC, the owned
adapters and CXX-generated C++, with PIC, the software codec policy, protobuf
events and strict x86_64 floating-point behavior. An owned GN toolchain selects
floating-point flags through the supported compiler configuration. Bazel consumes fixed GN
archives for WebRTC, the bridge/additional roots and libc++/libc++abi.
The supported `rtc_rust=false` configuration selects the SDK's C++ corruption-
detection parser, avoiding a second CXX Rust runtime in monorepo consumers.
The SDK host CXX generator still uses its declared Rust build toolchain.
The pinned Bullseye sysroot supplies target headers and link metadata, but its
shared libraries are stripped link-only stubs. Native desktop runtime libraries
come from checksum-pinned original packages in that sysroot's Debian snapshot,
with matching package versions and declared Bazel runtime dependencies.
There is no source/native candidate archive, SDK staging step, persistent Ninja
work directory or independently published native artifact.

CXX is pinned to 1.0.205 throughout. GN owns its host generator and C++ runtime;
Bazel compiles the upstream registry Rust runtime and proc macro with the
monorepo's Rust toolchain. Before GN compilation, the native helper checks the
owned Rust CXX pin against both SDK generator and runtime manifests.
Package-local dependency annotations disable Cargo's native compiler and C++
linker-helper build scripts.

The outer `WebRtcGn` action stays local (`no-remote-exec`) and retains Bazel
outputs and whole-build caching. Bridge declarations in `src/bridge.rs`,
adapters, dependency pins, native tooling or GN configuration changes can rebuild
the native graph. Core, native and ASan retain distinct action/output identities.

Eligible Linux x86_64 development builds use the shared [local NativeLink
service](../../tools/nativelink/README.md) over mutual TLS for Bazel and Siso.
Use `--config=webrtc-reapi` to route only Siso through the service. The managed
Siso transport identifies `OSFamily=Linux`, the exact Nix host tools and the
worker runtime. REAPI's `strict_remote` prevents silent local
compile fallback. Siso's `remote-link` policy synthesizes deterministic thin
archives and remotely executes or caches eligible full archives and links. The
owned Linux/x64 overlay also permits caching the Rust host CXX generator and
its dependencies instead of rebuilding them in each temporary GN directory. GN
and Siso's local-only generators still run on the client, with two local Siso
jobs per client. Bazel tests and generators
may also stay local when their contracts require it. The service is not a
governor for all machine processes.

Alternatively, `--config=webrtc-cache` uses the shared cache with local execution
for inner WebRTC and retains the whole-build guard. Only cache and REAPI modes
permit the outer action's REAPI network access. Use
`--//crates/pulsebeam-libwebrtc-sys:executor=local` to run Siso offline without
changing ordinary Bazel remote actions, or `--config=local` for the whole-build
opt-out. See the service guide for the advanced foreground alternative, custom
loopback endpoints, recovery, and security and resource limits. Additional
platforms and a remote host fleet have not been verified.

The imported implementation is Apache-2.0 licensed. Upstream WebRTC patent and
license notices and CXX's dual-license notices are in `licenses/`; acquired
third-party sources retain their own notices.
