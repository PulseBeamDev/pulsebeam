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
| Node, pnpm, Python, LLVM, CMake/Ninja and upstream rules | `MODULE.bazel` | All configured actions and CI |
| Linux OS inputs and mold | `tools/host/flake.nix`, `tools/host/flake.lock` | Declared native SDK/mold and patched browser runtime inputs; no application graph |
| Go server SDK | `server/go/go.mod`, standard library only | Go compilation toolchain and consumer-owned verification share the derived SDK |
| Python server SDK dependencies | `server/python/pyproject.toml` (public requirements), `requirements.in`/hashed `requirements.lock` (repository tools and concrete test resolution) | rules_python pip hub |
| Browser binaries and drivers | `tools/host/flake.lock` (Chromium and ChromeDriver), `tools/browser-matrix.json` (Firefox and GeckoDriver) | Browser extension and consumer-owned Web/React coverage |
| Native WebRTC inputs | Package-owned pins and GN configuration in `crates/pulsebeam-libwebrtc-sys` | Local Rust sys target, GN native build and controlled RTC simulation |
| Runtime image | Immutable cc-debian13 manifest digest in `MODULE.bazel` | rules_oci image |
| Release identity/version/layout | Server Cargo manifest and `release/distribution.toml` | Archives, installer, plans and publication |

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
When build-tool inputs require a repin, run:

```sh
CARGO_BAZEL_REPIN=1 CARGO_BAZEL_REPIN_ONLY=build_tools \
  ./bazel mod deps --lockfile_mode=update
```

Review both build-tool locks and the module lock. Ordinary RTC-only patch changes
do not require upgrading unrelated generator dependencies.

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

### Update RTC's upstream str0m

1. Change `str0m` and `is` in `crates/pulsebeam-rtc/Cargo.toml` to the same
   upstream Git revision and refresh the root `Cargo.lock` through Cargo dependency
   maintenance. Preserve RTC's feature selection.
2. Run the pin-refresh and module-lock commands above. Pin refresh selects the
   locked RTC package from Cargo metadata and derives the visibility patch from
   its resolved source without modifying Cargo's checkout. Review the generated
   patch, RTC universe manifest/lock, annotations and module lock.
3. Run the affected [verification gates](../docs/build.md#testing-contract) and
   refresh [editor assets](../docs/ide.md#setup-and-refresh).

Bazel applies the declared patches only to RTC's str0m universe. Normal builds,
checks and rules_rust IDE discovery consume that patched source without
regenerating it. No fork-publishing script, sibling checkout, GitHub write access,
manual visibility-patch rebase or separate visibility-generation command is required.
The workspace `feat/bwe-6` str0m fork and its `str0m_native` universe remain
for other consumers; the universe name does not imply native-agent execution.
The native agent's normal and simulation-feature libraries use libwebrtc, not
that fork.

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
fix a compilation failure. Run `./bazel test //tools:rust_pins_contract` and
the RTC and transport tests. Standalone Cargo compilation does not apply
Bazel's visibility changes.

The separately maintained `patches/str0m-rtc-protect-into.patch` adds checked
packet-storage layouts and caller-output SRTP/SRTCP protection. Existing allocating
methods delegate to the same implementation. Insufficient output leaves bytes and
the SRTCP index unchanged; after validation, the index is reserved before encryption
so a provider panic cannot expose ciphertext and permit nonce reuse. RTC uses the
caller-owned path to reserve packet capacity before protection. The TCP writer
owns the length prefix separately. Review this behavior patch when updating
the upstream revision.

## Adopted upstream integrations

- `rules_rust`: Rust targets, build scripts, Cargo metadata/lints, Clippy,
  rustfmt, crate-universe and editor-neutral rust-analyzer setup/discovery/flycheck.
- `rules_rust_wasm_bindgen`: matching glue generation and WASM toolchain use.
- `toolchains_llvm`, `rules_cc`, `rules_foreign_cc`, `nasm`: native compiler,
  CMake/Ninja and codec assembler inputs. The LLVM integration consumes the
  declared Nix SDK and unwrapped mold executable; its current linker API accepts
  a path, not a provisioned-artifact label.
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

- `os.bzl` connects the existing flake lock to upstream Nix repository rules:
  their module-extension tags do not expose the lock-file import API.
  `native.bzl` translates the imported mold path to upstream LLVM's path-only
  linker API and declares the artifact. SDK headers/libraries use its native
  sysroot label interface. These adapters do not install tools, resolve versions,
  or orchestrate application builds.
- `update-rust-pins.py` projects existing workspace/manifests into the external
  crate-universe first-party override boundaries and tool-only universes. A
  browser-only universe is derived from the Web/Core/protobuf normal dependencies,
  retaining root-lock package identities while preventing native workspace Tokio
  networking features from entering WASM. The generated selector changes only
  those libraries' WASM dependency closures. There is no manually maintained
  second workspace/dependency list.
- `ubrn-codegen.py` and `native-codegen.py` create declared offline Cargo metadata
  snapshots because UniFFI/UBRN library-mode namespace discovery still queries
  Cargo. Cargo is used for metadata only, never application compilation. A narrow
  UBRN patch limits discovery to workspace metadata.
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
