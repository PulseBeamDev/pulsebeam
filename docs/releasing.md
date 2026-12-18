# Distribution and authorized automation

Compilation and non-publishing artifact assembly are Bazel-owned. Publication
is a separate credentialed operation, invoked only by an authorized human or
the existing authorized workflow triggers. Ordinary builds/tests never publish
or require secrets.

## Linux GNU binaries and installer

```sh
./bazel test --config=local --config=release //release:install_contract //release:elf_contract //release:plan_contract
```

Run on the architecture-appropriate Linux runner: x86_64 or aarch64. Aarch64
release support does not expand the full development/browser host matrix.
The server version comes from its Cargo manifest. The CLI version comes from
`release/npm/package.json`. Both plans read target triples, npm platforms and
native runners from `release/distribution.toml`. Each package has its own tag
prefix. Check the CLI plan without publishing with
`./bazel run //release/npm:plan -- --package cli`.
Release tags identify the package and version: `pulsebeam-v<version>` for the
server distribution. Bare version tags and alternative package-tag forms are
intentionally unsupported. This package-scoped convention permits independent release schedules without
selecting unrelated packages that happen to share a version. npm SDKs use the
separate package-scoped tags documented below.

The plan rejects a tag that does not match both the prefix and manifest version:

```sh
./bazel run //release:plan -- --tag pulsebeam-v0.4.9
```

Use the current manifest version rather than copying the example tag.

Outputs under `bazel-bin/release/artifacts` retain these identities:

- `pulsebeam-<target>.tar.xz`, with `pulsebeam-<target>/pulsebeam`, README and LICENSE;
- the archive's `.sha256` checksum;
- per-target assembly metadata identifying the version, target and archive hash.

The archive is assembled by `rules_pkg` from the Bazel-built binary and declared
documentation inputs. A bounded action adds checksum and identity metadata.

`bazel-bin/release/global-artifacts` contains `pulsebeam-installer.sh`, its checksum
and the version/prerelease plan. The installer verifies the archive before
installing `pulsebeam` into `${CARGO_HOME:-$HOME/.cargo}/bin`, preserves Cargo's
environment convention and supports `--no-modify-path`. To update, run the
installer from the explicitly chosen release; it replaces the binary only after
successful download and verification. No separate updater or receipt is required.
An existing `pulsebeam-update` executable is no longer used or shipped; remove
it if present and use the selected release's installer instead.

`//release:elf_contract` checks GNU loader identity, the Ubuntu 24.04-or-lower
runtime symbol baseline and absence of Nix-store/build-directory runtime paths.
This checks artifacts, not merely a successful link in the provisioning runtime.

The portable install contract checks publication metadata and verifies that the
built, archived and installed binary bytes agree. It starts the installed
binary and checks that signaling, internal health and metrics are separate.
It also exercises PATH setup and opt-out, replacement of an installation, and
checksum-failure atomicity. Temporary `HOME`, `CARGO_HOME` and loopback services
are isolated. Do not point the installer fixture at a live release.

## Runtime image

```sh
./bazel build --config=release //:image
./bazel run --config=release //release:load
```

The second command requires an explicitly available Docker-compatible daemon;
image construction itself does not. `rules_oci` combines the Bazel-built release
binary with the immutable `cc-debian13:nonroot` base. The image is linux/amd64,
uses UID/GID 65532, `/app` working directory and `/app/pulsebeam` entrypoint, and
declares `3478/udp`, `3478/tcp` and `7070/tcp`. These are image metadata, not
published host ports. For an authenticated setup, see [Deploy PulseBeam](/deployment).
Arguments remain application arguments:

```sh
docker run --rm pulsebeam:local --help
docker run --rm --net=host \
  --mount type=bind,src=/usr/share/zoneinfo/leap-seconds.list,dst=/app/leap-seconds.list,readonly \
  pulsebeam:local --dev --utc-policy /app/leap-seconds.list
```

Docker/Podman runtime use and privileged networking are optional host operations,
not part of language-tool provisioning or the ordinary non-privileged test gate.
No independent container Cargo compilation graph remains.

## Non-publishing assembly acceptance

Run the portable commands above on native Linux x86_64 and aarch64 for the
same candidate. Also run these distinct checks on native x86_64. The regional
witness requires synchronized, unsmeared UTC, a current system leap-second
list and a kernel TAI offset consistent with that list. Check the kernel's
maximum time error, not just the last NTP offset: a value above 100 ms
prevents routed boot discovery.

```sh
./bazel test --config=local --config=release //release:regional_media_contract //release:oci_artifact_contract
```

The media witness starts the exact archived executable and exercises enrolled
regional recovery and native recipient media. The daemonless OCI contract
checks the pinned base, content digests, the release server layer, and runtime
configuration. Retain the contracts’ `test.outputs` receipts with the Bazel
build-event stream for each runner; neither emulation nor a skipped test
qualifies a native runner.

If a Docker-compatible daemon is available, check runtime invocation separately:

```sh
./bazel run --config=release //release:load
test "$(docker image inspect --format '{{.Config.User}}' pulsebeam:local)" = '65532:65532'
test "$(docker image inspect --format '{{.Architecture}}' pulsebeam:local)" = amd64
docker run --rm pulsebeam:local --help
```

None of these commands creates a GitHub release or pushes an image. The tag
workflow stages an explicit set of distribution files and matches the archive
and installer digests to both native install receipts before publication. It
keeps qualification logs and receipts as CI artifacts, not release assets.
The registry job reloads the validated amd64 image and checks the OCI config
digest again, rather than rebuilding after GitHub release creation.

## Automation boundaries

- CI uses the pinned launcher and one complete non-privileged Bazel gate after
  installing only OS prerequisites. Browser logs, SDP/scenario records and other
  test outputs are retained on failure.
- Main pushes and manual dispatch build/check Meet's static export and upload
  `bazel-bin/apps/meet/out` through the existing Pages environment/credentials.
- `pulsebeam-v*` tags trigger the release plan, complete checks, native architecture
  builds, checksum validation and image smoke checks before GitHub release creation. Stable and
  prerelease versions follow the plan; failed/incomplete assemblies cannot publish.
- The image workflow consumes the same Bazel-owned binary/image, checks non-root
  behavior and argument handling, and publishes only on authorized non-PR events.
  The registry remains `ghcr.io/pulsebeamdev/pulsebeam`; tags retain short/long
  SHA, main/default-branch latest and full version-tag semantics.
- Nightly seed windows advance deterministically with the run number. Failure is
  advisory and retains replay evidence, never a merge gate.

Validation of wiring and artifact assembly does not authorize production
GitHub/GHCR/Pages publication. A real publication needs separate human authorization
or the existing authorized automation trigger. Native SDK publication and new
signing infrastructure remain outside this workflow.

## Native SDK archives

The [local Node and Python builds](./build.md#native-sdk-archives) have
separate validation workflows. Check that the native `package.json` and
`pyproject.toml` versions match. Use `npm-agent-v<version>` with
`//release/npm:plan` and `pypi-agent-v<version>` with `//release/pypi:plan`
and `//release/pypi:validate`, passing the tag after `-- --tag` to
`./bazel run`. Verify the packed native libraries and notices and run
complete acceptance before tagging.

Unlike the npm SDKs below, tag pushes validate and retain artifacts only.
Publication requires separate authorization, trusted publishers and manual
dispatch of `npm-agent.yml` or `pypi.yml` at the same tag with `publish`
enabled. Never embed registry tokens. Do not publish the Rust crate without
a registry-resolvable dependency graph and an external Cargo consumer
that builds, links, runs media and shuts down without the Bazel workspace.

## npm SDKs

Bazel owns package compilation, tarball assembly, release identity checks, and
the checksum-pinned npm 12.2.3 CLI running on the pinned Node 22.24.0 toolchain.
The GitHub workflow only provides an authorized tag trigger, runner setup,
acceptance invocation, and OIDC credentials. Ordinary builds/tests never publish.

| Package | Version authority | CI release tag |
| --- | --- | --- |
| `@pulsebeam/web` | `agents/pulsebeam-agent-web/package.json` | `npm-web-v<version>` |
| `@pulsebeam/react` | `agents/react/package.json` | `npm-react-v<version>` |
| `@pulsebeam/server` | `server/typescript/package.json` | `npm-server-v<version>` |

Versions come from the package manifests. CI Git tags must exactly match the
corresponding manifest's version. Stable releases automatically publish with
the `latest` npm dist-tag; prereleases use `next`, leaving `latest` unchanged.
Each SDK release publishes only its named package. Publish a compatible Web version
before React: React retains its declared runtime dependency, and the publisher
checks that the public registry can resolve it before uploading React.
Server releases do not change the browser packages.

Non-publishing preparation from the repository root:

```sh
./bazel build //agents/pulsebeam-agent-web:package.pack //agents/react:package.pack //server/typescript:package.pack
./bazel test //release/npm:contract //agents/react:fast //server/typescript:fast
./bazel run //release/npm:plan -- --tag npm-react-v0.1.0
```

Use the current manifest version, not necessarily the example above. Tarballs
are `bazel-bin/<owner>/package.tgz`. Contracts validate public export files,
README/license, registry-safe dependencies, and the compiled Web WASM. The React
consumer installs the packed React/Web artifacts into an isolated application,
resolves frozen third-party dependencies, imports the public JavaScript exports,
compiles the WASM, and typechecks its public API. Server conformance consumes its
packed artifact against the shared signing vectors.

### Manual releases from your laptop

An npm organization administrator must grant your npm identity publishing access
to the `@pulsebeam` scope. Log in once (or again when your session expires):

```sh
./bazel run //release/npm:login
```

Update `"version"` in the package's manifest, for example to `0.2.0` or
`0.3.0-rc.1`. Update dependent version requirements/lockfiles as needed, complete
review and `./bazel test //:test`, then run the target for the package you intend
to publish:

```sh
./bazel run //release/npm:publish_web
./bazel run //release/npm:publish_react
./bazel run //release/npm:publish_server
```

Each target builds and validates its own tarball, reads its manifest version,
and selects `latest` or `next` automatically. No tarball paths, version arguments,
CI setup, or Git tags are required. No Git tags are created or pushed.
React checks that a compatible Web version is already published; it never
publishes Web implicitly. Server publication does not build the browser SDKs.
To inspect a release plan without publishing:

```sh
./bazel run //release/npm:plan -- --package react
```

Login uses your local npm credentials, shared with subsequent publish commands.
Publication uses the pinned npm CLI, public access, the npm public registry, and
disabled lifecycle scripts. Local publication does not request CI provenance.
These are real credentialed operations, not acceptance checks. Ordinary builds
and tests never log in or publish. An existing npm version cannot be overwritten;
use a new manifest version for another release.

### Optional CI trusted-publisher setup

npm requires a package to exist before a trusted publisher can be configured.
Use the manual targets above for each package's first publication, then configure
each package's npm trusted publisher with:

- GitHub organization/user: `PulseBeamDev`;
- repository: `pulsebeam`;
- workflow filename: `npm.yml`;
- environment: `npm`.

Create the matching GitHub `npm` environment with the desired required reviewers
and tag deployment restrictions. Use a public repository, public packages, and
GitHub-hosted runners for OIDC provenance. The workflow grants `id-token: write`
only to its publishing job; no stored npm token is required. The pinned CLI
supports npm's [trusted publishing](https://docs.npmjs.com/trusted-publishers/).
Remove obsolete write tokens after confirming OIDC publication works.

### CI releases

Update the owning manifest version and dependent version requirements/lockfiles
as needed, complete repository acceptance and review, then integrate the release
commit into main. An authorized human creates and pushes the corresponding
package tag on that integrated commit. The `npm.yml` workflow validates the tag,
runs `//:test`, then invokes:

```sh
./bazel run //release/npm:publish -- --tag "$GITHUB_REF_NAME"
```

This target requires GitHub Actions OIDC, revalidates the packed artifacts, and
publishes the selected tarball to `https://registry.npmjs.org/` with public access,
provenance, an explicit channel, and lifecycle scripts disabled. A failing gate,
version mismatch, absent compatible Web dependency, or npm authorization failure
stops publication. npm versions are immutable; correct a failed release before
retrying the same unoccupied version, or bump the version if it already exists.
SDK publication does not push tags, create GitHub releases, or publish SDKs to
other registries.

## PulseBeam CLI

After the first stable CLI release is published, run this from an empty working
directory with Node.js and npm available:

```sh
npx @pulsebeam/cli --help
```

The help lists `key`, `bench`, `incident`, `ownership`, and `token`. Use
`npx @pulsebeam/cli@next --help` for a published prerelease. Keep optional
npm dependencies enabled. npm installs the matching platform package, and
the wrapper runs its precompiled executable. No compilation or separate
binary download is needed. Without Node.js, download the matching `pulsebeam-cli-<target>.tar.xz`
and `.sha256` from the same `npm-cli-v<version>` GitHub release, verify the
checksum, extract the archive, and run `./pulsebeam-cli --help` inside it.

### Qualify a CLI release

Update `release/npm/package.json`. That version pins both optional packages and
must match `npm-cli-v<version>`.

| Qualification runner | GitHub archive target | npm optional dependency |
| --- | --- | --- |
| Ubuntu 24.04 x86_64 | `x86_64-unknown-linux-gnu` | `@pulsebeam/cli-linux-x64` |
| Ubuntu 24.04 ARM64 | `aarch64-unknown-linux-gnu` | `@pulsebeam/cli-linux-arm64` |

A platform is supported only after its native qualification passes. Linux
requires glibc, not musl. The install check verifies the Ubuntu 24.04 ELF
runtime ABI baseline. This matrix covers the CLI's core WebRTC build, including
`bench`, not the native desktop SDK or macOS.

Run the **Validate or publish npm packages** workflow manually to stage releases
without publishing. It builds both variants on Linux x86_64 and qualifies the
resulting archives on their target CPUs without rebuilding the CLI there.

To reproduce the ARM64 build on Linux x86_64 with the repository's Nix inputs:

```sh
./bazel build --config=local --config=release --platforms=//tools:linux_arm64 \
  //crates/pulsebeam-cli:pulsebeam-cli //release:cli_local //release/npm:cli_local
```

Omit `--platforms` for a native x86_64 build. Copy the following outputs into one
bundle directory on the matching Linux runner:

- `bazel-bin/crates/pulsebeam-cli/pulsebeam-cli`
- `bazel-bin/release/cli-artifacts/*` (GitHub archive, checksum and metadata)
- `bazel-bin/release/npm/cli-artifacts/*` (wrapper and native npm tarballs)

Set `bundle` to that directory's absolute path and run:

```sh
./bazel run --config=local //release:qualify_cli -- \
  --github "$bundle" --packages "$bundle" --binary "$bundle/pulsebeam-cli" \
  --receipt "$bundle/cli-install-receipt.json"
```

The check compares the archived binaries to the Bazel-built CLI, then runs
`npx` with a fresh home and cache, a loopback registry, and lifecycle scripts
disabled. Staging rejects missing, altered or mismatched artifacts and requires
the same wrapper bytes from both builds. For a native build and install check
in one command, run `./bazel test --config=local --config=release //release:cli_install_contract`.

### Publish the CLI

For first publication, take `npm/*.tgz` from the validated `cli-staged` artifact.
After approval and `./bazel run //release/npm:login`, use the pinned publisher
with local npm credentials:

```sh
args=()
for archive in "$PWD"/dist/npm/*.tgz; do args+=(--archive "$archive"); done
./bazel run //release/npm:publish_cli -- --package cli "${args[@]}"
```

Pass exactly one wrapper and both native tarballs. Configure `npm.yml` and
environment `npm` as trusted publisher for **each** of the three npm packages
before using tag automation. Once configured, an authorized push of
`npm-cli-v<version>` runs the same qualification before trusted npm publication.
Platform packages publish first and the wrapper publishes last. Stable
versions use `latest`; prereleases use `next`. The GitHub release receives
only the standalone archives and their checksums and does not replace the
repository's latest server release.

npm does not roll back uploads if a later upload fails. Check which versions
exist before retrying. If npm completed and only GitHub publication failed,
retry only the GitHub job using the same staged assets.
