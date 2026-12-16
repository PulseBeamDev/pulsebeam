"""Derive Bazel tool tags from the repository's existing authoritative pins.

MODULE tags cannot read Cargo.lock or rust-toolchain.toml. This is pin
translation, not dependency resolution; crate-universe resolves the crates.
"""

import argparse
import difflib
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tomllib
from urllib.parse import urlsplit
from urllib.request import urlopen


def rust_archive_hashes(version):
    with urlopen(f"https://static.rust-lang.org/dist/channel-rust-{version}.toml") as response:
        manifest = tomllib.loads(response.read().decode())
    hosts = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "x86_64-apple-darwin", "aarch64-apple-darwin"]
    components = ["cargo", "clippy-preview", "llvm-tools-preview", "rust-analyzer-preview",
                  "rust-src", "rust-std", "rustc", "rustfmt-preview"]
    hashes = {}
    for component in components:
        targets = ["*"] if component == "rust-src" else hosts
        if component == "rust-std":
            targets = hosts + ["wasm32-unknown-unknown"]
        for target in targets:
            artifact = manifest["pkg"][component]["target"][target]
            if not artifact["available"]:
                raise ValueError(f"Rust {version} lacks {component} for {target}")
            archive = Path(urlsplit(artifact["xz_url"]).path).name
            digest = artifact["xz_hash"]
            if not re.fullmatch(r"[0-9a-f]{64}", digest):
                raise ValueError(f"invalid Rust archive checksum: {archive}")
            hashes[archive] = digest
    return dict(sorted(hashes.items()))


# Exact declaration heads, grouped by file and enclosing impl. The digest
# commits to every other byte, including macro bodies and lexical context.
STR0M_DECLARATIONS = {
    "src/lib.rs": {None: ("mod rtp_;", "mod sdp;")},
    "src/sdp/mod.rs": {None: (
        "use data::{FormatParam, Sdp, Session, SessionAttribute, Setup};",
        "use data::{MediaAttribute, MediaLine, MediaType, Msid, Proto};",
    )},
    "src/sdp/data.rs": {"Sdp": ("parse", "assert_consistency", "fingerprint", "ice_creds", "setup")},
    "src/rtp/mod.rs": {None: ("use srtp::SrtpContext;", "mod rtcp;")},
    "src/rtp/rtcp/mod.rs": {None: ("mod twcc;",), "Rtcp": ("write_packet",)},
}
STR0M_PUBLIC_SHA256 = {
    "src/lib.rs": "b24661088b9d5feaca91b489ad534dcddad62b2460ff3ca1117a8e529ea79b6e",
    "src/sdp/mod.rs": "2ce731cdb878519314197b255128c65d9c2d43f9f89dce9fccaa629537836bb6",
    "src/sdp/data.rs": "43e7307034076a69e90c2290b60826cd4530d5bf89789dd721d8b34f6c47ceea",
    "src/rtp/mod.rs": "c2a05a6c97f981e38468313ea8525b97faa933fa941379ebc287836974571877",
    "src/rtp/rtcp/mod.rs": "aaca4143e126322291b02714183efcae957a7355eb6752b0f421eb2166dc0668",
}


def str0m_public_image(name, before):
    def unique(pattern, scope, item):
        matches = list(re.finditer(pattern, scope, re.MULTILINE))
        if len(matches) != 1:
            raise ValueError(f"str0m visibility: expected one {item} in {name}, found {len(matches)}")
        return matches[0]

    edits = []
    for owner, items in STR0M_DECLARATIONS[name].items():
        start, scope = 0, before
        if owner:
            block = unique(rb"^impl " + owner.encode() + rb" \{\n(?s:.*?)^}$", before, f"impl {owner}")
            start, scope = block.start(), block.group()
        for item in items:
            indent, head = (b"    ", f"fn {item}(") if owner else (b"", item)
            pattern = b"^" + indent + rb"((?:pub(?:\(crate\))? )?)" + re.escape(head.encode())
            match = unique(pattern, scope, f"{owner}::{item}" if owner else item)
            edits.append((start + match.start(1), start + match.end(1)))
    after = before
    for start, end in sorted(edits, reverse=True):
        after = after[:start] + b"pub " + after[end:]
    digest = hashlib.sha256(after).hexdigest()
    if digest != STR0M_PUBLIC_SHA256[name]:
        raise ValueError(f"str0m visibility: unreviewed source in {name} (public image {digest})")
    return after


def str0m_visibility_patch(source):
    """Expose only RTC's required internals, without modifying Cargo's checkout."""
    result = []
    for name in sorted(STR0M_DECLARATIONS):
        path = Path(source) / name
        if not path.is_file():
            raise ValueError(f"str0m visibility: missing required file {path}")
        before = path.read_bytes()
        after = str0m_public_image(name, before)
        if before == after:
            continue
        relative = name.encode()
        result.append(b"diff --git a/" + relative + b" b/" + relative + b"\n")
        for line in difflib.diff_bytes(difflib.unified_diff, before.splitlines(keepends=True),
                                      after.splitlines(keepends=True), b"a/" + relative, b"b/" + relative):
            result.append(line if line.endswith(b"\n") else line + b"\n\\ No newline at end of file\n")
    return b"".join(result)


STR0M_URL = "https://github.com/algesten/str0m.git"
STR0M_FEATURES = {"str0m": ["aws-lc-rs"], "is": ["sha1"], "str0m-proto": []}


def rtc_packages(lock, deps):
    revision = deps["str0m"]["rev"]
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise ValueError("str0m requires a full upstream commit")
    source = f"git+{STR0M_URL}?rev={revision}#{revision}"
    packages = {}
    for name, features in STR0M_FEATURES.items():
        entries = [p for p in lock if p["name"] == name]
        if len(entries) != 1:
            raise ValueError(f"expected one locked {name}, found {len(entries)}")
        spec = deps[name]
        if entries[0].get("source") != source or spec.get("rev") != revision or spec.get("git") != STR0M_URL:
            raise ValueError(f"{name} must resolve from the same Git source and revision as str0m")
        if spec.get("default-features") is not False or spec.get("features", []) != features:
            raise ValueError(f"{name} requires defaults off and features {features}")
        packages[name] = entries[0]
    return packages


def rtc_visibility(root, lock, deps, metadata):
    packages = rtc_packages(lock, deps)
    features = {node["id"]: node["features"] for node in metadata["resolve"]["nodes"]}
    manifests = {}
    for name, selected in packages.items():
        matches = [p for p in metadata["packages"] if p["name"] == name]
        if len(matches) != 1 or any(matches[0].get(k) != selected[k] for k in ("version", "source")):
            raise ValueError(f"expected one resolved RTC {name} manifest for {selected}")
        manifests[name] = Path(matches[0]["manifest_path"])
        actual = features[matches[0]["id"]]
        if "default" in actual or "fastrand" in actual or not set(STR0M_FEATURES[name]).issubset(actual):
            raise ValueError(f"unexpected resolved {name} features: {actual}")
    patch = str0m_visibility_patch(manifests["str0m"].parent)
    output = root / "tools/patches/str0m-rtc-visibility.patch"
    if patch:
        output.write_bytes(patch)
    else:
        output.unlink(missing_ok=True)
    return packages["str0m"], bool(patch)


def rtc_patch_annotation(version, has_visibility_patch):
    if not has_visibility_patch:
        return ""
    return (f'crate.annotation(crate = "str0m", version = "={version}", '
            'patches = ["//tools:patches/str0m-rtc-visibility.patch"], patch_args = ["-p1"], '
            'repositories = ["pulsebeam_crates"])\n')


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--cargo", required=True)
    parser.add_argument("--rustc", required=True)
    parser.add_argument("--proof-manifest-only", action="store_true",
                        help="project UBRN inputs before resolving a new Cargo.lock")
    args = parser.parse_args()
    root = Path(os.environ.get("BUILD_WORKSPACE_DIRECTORY", Path(__file__).resolve().parents[1]))
    rust = tomllib.loads((root / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
    web = root / "agents/pulsebeam-agent-web"
    wasm_pin = tomllib.loads((web / "ubrn.wasm.toml").read_text())["dependencies"]["wasm-bindgen"]
    ubrn = tomllib.loads((root / "tools/generators.toml").read_text())["ubrn"]
    workspace = tomllib.loads((root / "Cargo.toml").read_text())
    native = tomllib.loads((root / "agents/pulsebeam-agent-native/Cargo.toml").read_text())
    uniffi = native["dependencies"]["uniffi"]["version"]
    members = workspace["workspace"]["members"]
    web_config = (web / "ubrn.config.yaml").read_text()
    runtime = re.search(r"^\s+runtimeVersion:\s*(\S+)\s*$", web_config, re.MULTILINE)
    if runtime is None:
        raise ValueError("ubrn.config.yaml must pin web.runtimeVersion")
    proof = root / "tools/rust/wasm_proof"
    proof.mkdir(parents=True, exist_ok=True)
    (proof / "Cargo.toml").write_text(
        '# Generated by //tools:update-rust-pins. Do not edit.\n'
        '[package]\nname = "pulsebeam-wasm-proof-deps"\nversion = "0.0.0"\nedition = "2024"\n'
        '[lib]\npath = "../empty.rs"\n[dependencies]\n'
        'pulsebeam-agent-web = { path = "../../../agents/pulsebeam-agent-web", features = ["uniffi"] }\n'
        'pulsebeam-agent-core = { path = "../../../agents/pulsebeam-agent-core" }\n'
        f'uniffi-runtime-javascript = {{ version = "{runtime[1]}", features = ["wasm32"] }}\n'
        f'wasm-bindgen = "{wasm_pin}"\n'
    )
    if args.proof_manifest_only:
        return
    lock = tomllib.loads((root / "Cargo.lock").read_text())["package"]
    wasm, = [p["version"] for p in lock if p["name"] == "wasm-bindgen"]
    if wasm_pin != f"={wasm}":
        raise ValueError("ubrn.wasm.toml must pin the locked wasm-bindgen version")
    wasm_members = [
        "agents/pulsebeam-agent-web", "agents/pulsebeam-agent-core", "crates/pulsebeam-proto",
        "crates/pulsebeam-core",
    ]
    wasm_specs = {}
    wasm_deps = {}
    for member in wasm_members:
        owner = tomllib.loads((root / member / "Cargo.toml").read_text())
        wasm_deps[member] = []
        for alias, declared in owner.get("dependencies", {}).items():
            spec = {"version": declared} if isinstance(declared, str) else declared.copy()
            if spec.pop("workspace", False):
                inherited = workspace["workspace"]["dependencies"][alias]
                inherited = {"version": inherited} if isinstance(inherited, str) else inherited.copy()
                features = inherited.get("features", []) + spec.get("features", [])
                spec = inherited | spec
                if features:
                    spec["features"] = features
            if "path" in spec:
                continue
            package = spec.get("package", alias)
            combined = wasm_specs.setdefault(package, {"version": spec["version"], "default_features": False, "features": set()})
            combined["default_features"] |= spec.get("default-features", True)
            combined["features"].update(spec.get("features", []))
            wasm_deps[member].append(f"@wasm_crates//:{package}")
    wasm_specs["uniffi-runtime-javascript"] = {"version": runtime[1], "default_features": True, "features": {"wasm32"}}
    (root / "tools/wasm-deps.bzl").write_text(
        "# Generated from normal owner dependencies by //tools:update-rust-pins. Do not edit.\n"
        'load("@crates//:defs.bzl", native_deps = "all_crate_deps")\n\n'
        + "WASM_DEPS = " + json.dumps(wasm_deps, indent=4) + "\n\n"
        + '''def all_crate_deps(**kwargs):
    if kwargs == {"normal": True}:
        return select({
            "@platforms//cpu:wasm32": WASM_DEPS[native.package_name()],
            "//conditions:default": native_deps(**kwargs),
        })
    return native_deps(**kwargs)
'''

    )
    metadata_inputs = [f"//{member}:cargo_metadata_inputs" for member in members]
    (root / "tools/rust-metadata.bzl").write_text(
        "# Generated by //tools:update-rust-pins. Do not edit.\n"
        + "CARGO_METADATA_INPUTS = " + json.dumps(metadata_inputs, indent=4) + "\n"
    )
    cargo = [str(Path(args.cargo).resolve()), "metadata", "--format-version=1"]
    env = os.environ | {"RUSTC": str(Path(args.rustc).resolve()), "RUSTC_WRAPPER": "", "RUSTC_WORKSPACE_WRAPPER": ""}
    resolved = subprocess.check_output(cargo + ["--locked", "--manifest-path", str(root / "Cargo.toml")], env=env)
    rtc_package, has_visibility_patch = rtc_visibility(root, lock, workspace["workspace"]["dependencies"], json.loads(resolved))

    # Isolate Wasm features without introducing a second set of package versions.
    deps = {
        package: {"version": spec["version"], "default-features": spec["default_features"],
                  "features": sorted(spec["features"])}
        for package, spec in wasm_specs.items()
    }
    folder = root / "tools/rust/wasm_crates"
    folder.mkdir(parents=True, exist_ok=True)
    manifest = '# Generated by //tools:update-rust-pins. Do not edit.\n[workspace]\n[package]\n'
    manifest += 'name = "wasm_crates"\nversion = "0.0.0"\nedition = "2024"\n[lib]\npath = "../empty.rs"\n[dependencies]\n'
    for dep, spec in deps.items():
        fields = ", ".join(f"{key} = {json.dumps(value)}" for key, value in spec.items())
        manifest += f"{dep} = {{ {fields} }}\n"
    (folder / "Cargo.toml").write_text(manifest)
    (folder / "Cargo.lock").write_bytes((root / "Cargo.lock").read_bytes())
    subprocess.run(cargo + ["--manifest-path", str(folder / "Cargo.toml")], env=env, check=True, stdout=subprocess.DEVNULL)
    derived = tomllib.loads((folder / "Cargo.lock").read_text())["package"]
    identities = {(p["name"], p["version"], p.get("source")) for p in lock}
    unexpected = [p for p in derived if p["name"] != "wasm_crates" and (p["name"], p["version"], p.get("source")) not in identities]
    if unexpected:
        raise ValueError(f"wasm_crates resolved dependencies outside the authoritative root lock: {unexpected}")
    hashes = json.dumps(rust_archive_hashes(rust), indent=4)
    fragment = f'''# Generated by //tools:update-rust-pins. Do not edit.
RUST_ARCHIVE_SHA256S = {hashes}

host = use_extension("@rules_rust//rust:extensions.bzl", "rust_host_tools")
host.host_tools(name = "pulsebeam_rust_host_tools", version = "{rust}", sha256s = RUST_ARCHIVE_SHA256S)
use_repo(host, "pulsebeam_rust_host_tools")

rust = use_extension("@rules_rust//rust:extensions.bzl", "rust")
rust.toolchain(
    edition = "2024",
    versions = ["{rust}"],
    rust_analyzer_version = "{rust}",
    rustfmt_version = "{rust}",
    sha256s = RUST_ARCHIVE_SHA256S,
)
use_repo(rust, "rust_toolchains")
register_toolchains("@rust_toolchains//:all")

crate = use_extension("@rules_rust//crate_universe:extensions.bzl", "crate")
crate.spec(package = "uniffi", version = "{uniffi}", default_features = False, features = ["cli", "cargo-metadata"], repositories = ["build_tools"])
crate.spec(package = "wasm-bindgen-cli", version = "={wasm}", default_features = False, repositories = ["build_tools"])
crate.annotation(crate = "wasm-bindgen-cli", gen_binaries = ["wasm-bindgen"], repositories = ["build_tools"])
crate.spec(
    package = "uniffi-bindgen-react-native",
    git = "{ubrn['git']}",
    rev = "{ubrn['rev']}",
    repositories = ["build_tools"],
)
crate.annotation(crate = "uniffi-bindgen-react-native", gen_binaries = ["uniffi-bindgen-react-native"], repositories = ["build_tools"])
crate.from_specs(
    name = "build_tools",
    cargo_lockfile = "//tools:rust/build_tools/Cargo.lock",
    lockfile = "//tools:rust/build_tools/Cargo.Bazel.lock",
    supported_platform_triples = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"],
    host_tools = "@pulsebeam_rust_host_tools//:BUILD.bazel",
)
use_repo(crate, "build_tools")

crate.from_cargo(
    name = "wasm_crates",
    manifests = ["//tools:rust/wasm_crates/Cargo.toml"],
    cargo_lockfile = "//tools:rust/wasm_crates/Cargo.lock",
    skip_cargo_lockfile_overwrite = True,
    supported_platform_triples = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "wasm32-unknown-unknown"],
    host_tools = "@pulsebeam_rust_host_tools//:BUILD.bazel",
)
use_repo(crate, "wasm_crates")
'''
    fragment += rtc_patch_annotation(rtc_package["version"], has_visibility_patch)
    (root / "tools/rust-pins.MODULE.bazel").write_text(fragment)


if __name__ == "__main__":
    main()
