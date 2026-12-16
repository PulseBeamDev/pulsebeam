# Build integrations and pin authority

Maintained upstream rules own compilation, dependency resolution, generation
interfaces, language-server project discovery and standard artifact operations.
Repository scripts are bounded adapters for uncovered contracts, not a general
build framework or an alternative package compilation pipeline.

`.bazelrc` selects ZGC with a soft heap target and a larger safety ceiling.
Unused heap can return to the OS during editing pauses without discarding live
incremental state. The ceiling limits Java heap, not total process memory or
aggregate memory across worktrees. Servers also shut down after five minutes of
inactivity or when idle under low system memory. Each worktree needs the updated
configuration; disk caches remain available after shutdown.
The launcher keeps disposable output state inside each checkout's ignored
`.bazel/` directory, so deleting the worktree deletes those outputs. Shared
caches stay outside the checkout. See [cache ownership and legacy output cleanup](../docs/build.md#shared-local-caches).

## Authoritative sources

| Input | Authority | Derived consumers |
| --- | --- | --- |
| Bazel | `.bazelversion`; launcher Bazelisk version/checksums in `bazel` | Local and CI launch the same executable |
| Rust channel/components/targets | `rust-toolchain.toml` | `tools/rust-pins.MODULE.bazel` toolchains/host tools |
| Rust dependencies/features/lints, including the server SDK, shared auth primitives and conformance proof | Cargo manifests and `Cargo.lock` | Native/browser crate-universe graphs, `rust-metadata.bzl` and `wasm-deps.bzl` |
| WASM glue/runtime and UniFFI | Cargo lock/manifests | Build-tool universe, generated bindings and proof runtime |
| UBRN generator | `tools/generators.toml` | Derived generator repository |
| JS dependencies | Each owner package manifest and frozen pnpm lock | rules_js npm repositories and editor installs |
| Node, pnpm, Python, LLVM, mold, CMake/Ninja and upstream rules | `MODULE.bazel` | All configured actions and CI |
| OS inputs | `tools/host/flake.nix`, `tools/host/flake.lock` | Declared native SDK and patched browser runtime inputs; no application graph |
| Go server SDK | `server/go/go.mod`, standard library only | Go compilation toolchain and consumer-owned verification share the derived SDK |
| Python server SDK dependencies | `server/python/pyproject.toml` (public requirements), `requirements.in`/hashed `requirements.lock` (repository tools and concrete test resolution) | rules_python pip hub |
| Browser binaries and drivers | `tools/host/flake.lock` (Chromium and ChromeDriver), `tools/browser-matrix.json` (Firefox and GeckoDriver) | Browser extension and consumer-owned Web/React coverage |
| Native WebRTC inputs | Package-owned pins and GN configuration in `crates/pulsebeam-libwebrtc-sys` | Local Rust sys target, GN native build and controlled RTC simulation |
| Runtime image | Immutable cc-debian13 manifest digest in `MODULE.bazel` | rules_oci image |
| Release identity/version/layout | Server Cargo manifest and `release/distribution.toml` | Archives, installer, plans and publication |

When changing the Web runtime in `ubrn.config.yaml` or the exact wasm-bindgen
pin in `ubrn.wasm.toml`, first run
`./bazel run --lockfile_mode=update //tools:update-rust-pins -- --proof-manifest-only`.
This updates the workspace proof manifest so its old pins cannot block Cargo
resolution. Refresh `Cargo.lock` with Cargo before the full projection.

After editing authoritative Rust/generator inputs, explicitly run
`./bazel run --lockfile_mode=update //tools:update-rust-pins`, then
`./bazel mod deps --lockfile_mode=update`, and review derived files. Never edit
`rust-pins.MODULE.bazel`, `rust-metadata.bzl`, `wasm-deps.bzl` or
`tools/rust/*/Cargo.toml` or `tools/patches/str0m-rtc-visibility.patch` by hand.
Cargo/pnpm lock maintenance remains separate from supported application
compilation; CI does not install parallel host tools.

`tools/rust/build_tools/Cargo.lock` and `Cargo.Bazel.lock` preserve the build-tool
universe's resolution when another universe's annotations change. They are
maintained by crate-universe, not the Rust projection script or manual edits.
The build-tool checksum includes the Cargo and rustc versions. Repin after
changing the Rust toolchain or build-tool inputs, even if a cached module
resolution still succeeds:

```sh
CARGO_BAZEL_REPIN=1 CARGO_BAZEL_REPIN_ONLY=build_tools \
  ./bazel mod deps --lockfile_mode=update
```

`CARGO_BAZEL_REPIN=1` preserves compatible transitive pins. When refreshing
build-tool dependencies, use `CARGO_BAZEL_REPIN=full` with the same
`CARGO_BAZEL_REPIN_ONLY=build_tools` if the minimal update retains yanked
versions or selects different `toml::Value` types for UBRN and UniFFI.
Review both build-tool locks and the module lock. Ordinary RTC-only patch changes
do not require upgrading unrelated generator dependencies.

After changing module inputs, run `./bazel test //tools:rust_pins_contract`.
If Bazel records protobuf's Rust lockfiles under `@@//.bazel/output`, a clean
checkout cannot use that module lock. Resolve it with a temporary output base
outside the checkout so Bazel hashes the files in the protobuf repository:

```sh
(
  set -e
  base=$(mktemp -d)
  trap 'rm -rf "$base"' EXIT
  ./bazel --batch --output_base="$base" mod deps --lockfile_mode=update
)
./bazel mod deps --lockfile_mode=error
./bazel test //tools:rust_pins_contract
```

### Build the local WebRTC bindings

Native SDK and controlled RTC builds consume
[`crates/pulsebeam-libwebrtc-sys`](../crates/pulsebeam-libwebrtc-sys/README.md).
Normal Bazel commands acquire pinned WebRTC/DEPS sources and tools through the
package repository rule, then compile WebRTC, CXX and the adapters with GN/Siso
in a declared action. No candidate archives, preparation command, archive
environment variables or external sys worktree are required.

```sh
./bazel test //crates/pulsebeam-libwebrtc-sys:fast \
  //crates/pulsebeam-rtc/simulation:h264_fixture \
  //crates/pulsebeam-rtc/simulation:packet_bridge
```

Linux x86_64 core is the default. The package-owned `flavor` setting selects
native consistently across the configured graph, including Rust feature cfgs.
The native package owns desktop libraries from its pinned target sysroot, not
the global application SDK. Both configurations retain software codecs and
protobuf events. See the package guide for native and focused ASan commands.

Whole-native-build caching is intentional. Ordinary Rust edits reuse the native
result; bridge, adapter, pin, toolchain or GN configuration edits may
rebuild the whole native graph. Acquisition may use the network; Siso is offline
by default. For opt-in shared caching or local REAPI execution across worktrees,
see the [NativeLink service guide](nativelink/README.md). Keep WebRTC and libvpx
unmodified. After a pin change, run both configurations and the affected
consumer proofs. See the native owner's
[support and verification scope](../agents/pulsebeam-agent-native/QUALIFICATION.md).

### Update upstream str0m

1. Pin `str0m`, `is` and `str0m-proto` to the same upstream Git revision in
   the root `Cargo.toml`. Keep defaults off, AWS-LC on for str0m and SHA-1
   on for ICE. Refresh the root `Cargo.lock` through Cargo.
2. Run the pin-refresh and module-lock commands above. The generator locates
   the locked checkout through Cargo metadata without changing its contents.
   Review the generated visibility diff, the `crates` annotation and both locks.
   Repeat the refresh. It must leave the same files byte for byte.
3. Check the configured RTC, transport and peer targets for a single copy
   of each package and no str0m `fastrand` feature. Run the affected
   [verification gates](../docs/build.md#testing-contract) and refresh
   [editor assets](../docs/ide.md#setup-and-refresh).

The engine and test peers use the same Bazel dependencies and tracing
dispatcher. Native SDK media uses libwebrtc.

Only `negotiation` (SDP), `receive_feedback` (TWCC) and the transport SRTP
adapter need private declarations. `STR0M_DECLARATIONS` in
`update-rust-pins.py` selects the file, enclosing implementation and name.
Already public declarations produce no diff. The generator checks each
resulting file against `STR0M_PUBLIC_SHA256`, so even changes inside macros
or function bodies require review.

On a digest mismatch, compare the old and new upstream files and check the
actual callers before updating that file's digest. Verify the reported hash
against the reviewed file with only the selected declarations made public.
Remove selectors as upstream exposes the API. Do not widen a module tree to
fix a compilation failure. Standalone Cargo compilation does not apply
Bazel's visibility changes.

Run `./bazel test //tools:rust_pins_contract` to check the effective repository
patches in `MODULE.bazel.lock` and the Cargo source overrides. The two
`[patch.crates-io]` entries select unmodified upstream commits: str0m and
`pulsebeam-dtls` share one `dimpl`, and `bolero-generator-derive` avoids the
published crate's older `indexmap` constraint. Then run the RTC and transport
owner tests, including negotiation and real peer interop.

When all selected declarations are public, generation removes the patch
and its annotation. Any new upstream modification requires explicit human
approval before implementation.

## Adopted upstream integrations

- `rules_rust`: Rust targets, build scripts, Cargo metadata/lints, Clippy,
  rustfmt, crate-universe and editor-neutral rust-analyzer setup/discovery/flycheck.
- `rules_rust_wasm_bindgen`: matching glue generation and WASM toolchain use.
- `toolchains_llvm`, `rules_cc`, `rules_foreign_cc`, `nasm`: native compiler,
  CMake/Ninja and codec assembler inputs. The LLVM integration consumes the
  target SDK and provisions the pinned Linux mold executable.
- `rules_nixpkgs_core`: imports concrete OS packages from the existing flake lock.
  Nixpkgs `buildEnv` owns SDK projection and `autoPatchelfHook` owns browser ELF
  interpreter/runtime-library integration on the normal host.
- `protobuf`: generated Rust protobuf input through the pinned code generator.
- `rules_js`, `rules_nodejs`, `bazel_lib`: frozen pnpm translation, first-party
  package links, JS execution/tests, directory outputs and declared artifact views.
- The standard-library Go server SDK retains its consumer-owned verification; RTC no longer uses a Go peer.
- `rules_python`: compatible provisioned runtimes for bounded glue and the server SDK's native crypto dependency. The Python SDK invokes the pinned setuptools backend against its authoritative pyproject for wheel/sdist packaging. Its consumer uses the standard installer library to test the wheel.
- `rules_pkg` and `rules_oci`: binary layer packaging, immutable non-root base,
  linux/amd64 image and optional daemon loading.

## Concrete repository-owned gaps

- `os.bzl` tracks the flake lock directly for every package. Intel Macs use
  the last Nixpkgs branch supporting that host. Linux target SDKs use the
  same branch to keep libm symbol versions within the release ELF limits.
  `native.bzl` selects host
  LLVM and CMake archives and maps target SDKs to LLVM sysroot labels.
  Cargo CMake actions need the matching modules as well as the executable.
- `update-rust-pins.py` projects existing workspace/manifests into the external
  crate-universe first-party override boundaries and tool-only universes. A
  browser-only universe is derived from the Web/Core/protobuf normal dependencies,
  retaining root-lock package identities while preventing native workspace Tokio
  networking features from entering WASM. The generated selector changes only
  those libraries' WASM dependency closures. There is no manually maintained
  second workspace/dependency list.
- UniFFI and UBRN read binding data from Bazel-built libraries. For namespace
  discovery, `binding_workspace.py` projects just the core and host manifests,
  their local dependency and `uniffi.toml` files into an offline workspace
  with empty Rust roots. Cargo resolves metadata only. Bazel supplies the
  pinned Wasm runtime and compiles the generated Rust.
- `browsers.bzl` preserves the existing matrix's checked URLs, hashes, archive
  structure and Firefox ESR contract, which a generic Chrome-only toolchain
  would not cover. It passes matrix values to a separately locked Nixpkgs browser
  derivation. Upstream autoPatchelfHook handles all ELF helpers and shared
  libraries without a process-wide library override or FHS runtime. Kernel
  namespace/sandbox support remains an explicit host prerequisite.
- `run-simulations.py` preserves nextest-style per-case process isolation with
  libtest, including exact selection, seed replay and advisory windows. All
  ordinary simulator cases share one mode; media and membership retain separate
  owners and replay targets. It runs actual Bazel-built test binaries, not Cargo commands.
  Its owned bundles retain host timing and checksummed failure artifacts,
  including concrete history inputs. Evidence-retention errors remain separate
  from the child failure phase. See the [evidence and replay contract](../crates/pulsebeam-simulator/docs/simulation.md#retain-and-replay-generated-failures).
  These diagnostics do not introduce SDK observations or private-state oracles.
- `rust_ide.py` uses the `rules_rust` setup command to install discovery and
  flycheck. It adapts the settings for Neovim or JSON clients and installs a
  server launcher with the matching Cargo, Rustc and Rustfmt environment.
  For saved files missing from the discovery map, `rust_flycheck.py` selects
  a Rust compilation target with that exact source in its package, preferring
  discovered targets and breaking ties by label. Stock flycheck runs diagnostics.
- `ide.py` materializes ignored generated SDK/framework assets and locked editor
  dependency trees. Rust crate/configuration information comes exclusively from
  upstream rules_rust discovery. No bespoke language server/project graph exists.
- `fix.py` explicitly applies provisioned formatters to source-workspace paths;
  normal hermetic formatter tests operate on declared inputs. `check-js-format.py`
  dereferences only declared snapshots inside the test's temporary directory:
  Prettier otherwise rejects explicit Bazel runfiles symlinks and silently omits
  globbed symlink inputs. Every original check pattern remains required.
* `npm-links.bzl` uses the upstream package linker for the transitive local Web
  SDK dependency of Meet and the React consumer contract. Their independent
  lockfiles do not encode that edge through the linked React package; the bridge
  references the existing package output, with no duplicate version pin or
  application resolver alias.
- `rules_pkg` owns release archives. `release/package.py` adds hashes and assembly
  metadata; `global.py` and the installer template preserve package-scoped tags
  and CARGO_HOME installation. Updates reuse the explicitly selected release's
  installer, without a separate updater or receipt. These actions consume
  already-built artifacts. Publication is credentialed workflow glue, never a
  build action.
- Static example serving and scoreboard regeneration are bounded utilities for
  their concrete outputs. Source metadata, scripts and fixtures are declared.

The integration inventory describes ownership, not passing acceptance evidence.
See [build and development](../docs/build.md) for the supported provisioning path.
Acceptance records must distinguish passing execution from pending or qualified
boundaries; source wiring alone is not runtime evidence.
