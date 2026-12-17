"""Manifest-versioned npm plans, local login, and explicit publication."""

import argparse
import base64
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import tarfile

if __package__:
    from . import cli_package
else:
    import cli_package

SDK_PACKAGES = {
    "web": "@pulsebeam/web",
    "react": "@pulsebeam/react",
    "server": "@pulsebeam/server",
    "agent": "@pulsebeam/agent",
}
PACKAGES = {**SDK_PACKAGES, "cli": cli_package.CLI}
REGISTRY = "https://registry.npmjs.org/"
VERSION = re.compile(
    r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-((?:[0-9A-Za-z-]+)(?:\.[0-9A-Za-z-]+)*))?"
)


def package_plan(key, manifests):
    name = PACKAGES[key]
    version = manifests[name]["version"]
    match = VERSION.fullmatch(version)
    if not match or (match[4] and any(
        part.isdigit() and len(part) > 1 and part.startswith("0")
        for part in match[4].split(".")
    )):
        raise ValueError("package must contain a canonical release version")
    release = {"name": name, "version": version, "dist_tag": "next" if match[4] else "latest"}
    if key == "cli":
        release.update(tag=cli_package.DISTRIBUTION["cli"]["tag-prefix"] + version,
                       targets=cli_package.DISTRIBUTION["targets"])
    return release


def plan(tag, manifests):
    for key in PACKAGES:
        prefix = cli_package.DISTRIBUTION["cli"]["tag-prefix"] if key == "cli" else f"npm-{key}-v"
        if tag.startswith(prefix):
            release = package_plan(key, manifests)
            if tag[len(prefix):] != release["version"]:
                raise ValueError("tag does not match the package manifest version")
            return release
    raise ValueError("expected a package-scoped tag: " + ", ".join(f"npm-{key}-v*" for key in PACKAGES))


def validate_agent(manifest, files):
    package_plan("agent", {manifest["name"]: manifest})
    for field, expected in (
        ("type", "module"), ("os", ["linux"]), ("cpu", ["x64"]),
        ("libc", ["glibc"]), ("engines", {"node": ">=22 <23"}),
    ):
        if manifest.get(field) != expected:
            raise ValueError(f"agent has invalid {field}")
    dependencies = manifest.get("dependencies", {})
    if not isinstance(dependencies, dict) or any(
        dependencies.get(name) != "0.31.0-6" for name in ("@ubjs/core", "@ubjs/node")
    ):
        raise ValueError("agent requires pinned @ubjs dependencies")
    for group in ("dependencies", "peerDependencies", "optionalDependencies", "devDependencies"):
        requirements = manifest.get(group, {})
        if not isinstance(requirements, dict) or any(
            not isinstance(value, str) or any(marker in value for marker in ("link:", "workspace:", "file:"))
            or re.match(r"^(?:\.{1,2}/|/|~/|[A-Za-z]:[\\/])", value)
            for value in requirements.values()
        ):
            raise ValueError("public dependencies cannot use local workspace paths")
    entry = {"types": "./dist/index.d.ts", "import": "./dist/index.js"}
    if manifest.get("exports") != {".": entry}:
        raise ValueError("agent must export only the bundled root entry")
    library = "package/dist/libpulsebeam_agent_native.so"
    public = {"package/" + path[2:] for path in entry.values()}
    if {name for name in files if name.startswith("package/dist/")} != public | {library}:
        raise ValueError("agent dist must contain only the bundle, declarations and native library")
    if not all(files[name] for name in public):
        raise ValueError("agent public export is empty")
    for document in (
        "THIRD_PARTY_NOTICES.md", "RUST_STANDARD_LIBRARY_NOTICES.html",
        "NODE_ADDON_SOURCE_MANIFEST.json", "NODE_ADDON_SOURCE_NOTICES.json",
        "NODE_ADDON_SOURCE_PROVENANCE.txt", "NODE_ADDON_RUST_STANDARD_LIBRARY_NOTICES.html",
    ):
        if not files.get("package/" + document):
            raise ValueError(f"agent is missing {document}")
    if not files[library].startswith(b"\x7fELF"):
        raise ValueError("agent is missing its ELF native library")


def validate_archive(path, expected):
    with tarfile.open(path, "r:gz") as archive:
        files = {}
        for member in archive.getmembers():
            parts = PurePosixPath(member.name).parts
            if not parts or parts[0] != "package" or ".." in parts:
                raise ValueError("archive contains an unsafe package path")
            if member.isdir():
                continue
            if not member.isfile() or member.name in files or "node_modules" in parts:
                raise ValueError("archive must contain unique regular package files only")
            files[member.name] = archive.extractfile(member).read()
    manifest = json.loads(files["package/package.json"])
    if manifest != expected:
        raise ValueError("packed manifest differs from repository authority")
    if manifest.get("private") or manifest.get("publishConfig", {}).get("access") != "public":
        raise ValueError("package must explicitly support public publication")
    for document in ("README.md", "LICENSE"):
        if not files.get(f"package/{document}"):
            raise ValueError(f"package is missing {document}")
    if manifest["name"] == "@pulsebeam/agent":
        validate_agent(manifest, files)
    else:
        for entry in manifest["exports"]["."].values():
            if not entry.startswith("./dist/") or not files.get("package/" + entry[2:]):
                raise ValueError("public export is missing from the archive")
    for group in ("dependencies", "peerDependencies"):
        for requirement in manifest.get(group, {}).values():
            if any(marker in requirement for marker in ("link:", "workspace:", "file:")):
                raise ValueError("public dependencies cannot use local workspace paths")
    if manifest["name"] == "@pulsebeam/web":
        module = files.get("package/dist/web/wasm-bytes.js", b"")
        encoded = re.search(rb'^let encoded = "([A-Za-z0-9+/=]+)";$', module, re.MULTILINE)
        try:
            wasm = base64.b64decode(encoded[1], validate=True) if encoded else b""
        except ValueError as error:
            raise ValueError("web package contains invalid embedded WASM bytes") from error
        if not wasm.startswith(b"\0asm\x01\0\0\0") or len(wasm) > 8 * 1024 * 1024:
            raise ValueError("web package is missing a valid embedded WASM runtime")
    return manifest


def publish(release, manifest, archive, npm, *, trusted=True):
    if trusted and (os.environ.get("GITHUB_ACTIONS") != "true" or not all(os.environ.get(key) for key in (
        "ACTIONS_ID_TOKEN_REQUEST_URL", "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
    ))):
        raise ValueError("automated publication requires GitHub Actions OIDC")
    if manifest["name"] == "@pulsebeam/react":
        requirement = manifest["dependencies"]["@pulsebeam/web"]
        # Resolve the actual public dependency before publishing a dependent SDK.
        available = subprocess.check_output([
            npm, "view", f"@pulsebeam/web@{requirement}", "version", "--json",
            "--registry", REGISTRY,
        ], text=True)
        if not available.strip() or not json.loads(available):
            raise ValueError("publish a compatible @pulsebeam/web version first")
    subprocess.run([
        npm, "publish", str(archive), "--access", "public",
        "--tag", release["dist_tag"],
        *(["--provenance"] if trusted else []), "--ignore-scripts",
        "--registry", REGISTRY,
    ], check=True)


def cli_publication(args, release, base):
    if not (args.archive or args.publish):
        return
    expected = cli_package.manifests(base)
    archives = {}
    for path in args.archive:
        name = cli_package.validate_archive(path, expected)
        if name in archives:
            raise ValueError(f"multiple CLI archives for {name}")
        archives[name] = path.resolve()
    if missing := expected.keys() - archives.keys():
        raise ValueError("missing CLI archives: " + ", ".join(sorted(missing)))
    if args.publish:
        if args.npm is None:
            raise ValueError("CLI publication requires the Bazel npm CLI")
        npm = str(args.npm.absolute())
        for name in (*cli_package.NATIVE, cli_package.CLI):
            publish({**release, "name": name}, expected[name], archives[name], npm, trusted=args.tag is not None)


def arguments():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", action="append", type=Path, default=[])
    parser.add_argument("--archive", action="append", type=Path, default=[])
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--tag", help="CI Git tag, checked against the manifest")
    action.add_argument("--package", choices=PACKAGES, help="local release using the manifest version")
    action.add_argument("--login", action="store_true", help="log into npm with your local identity")
    parser.add_argument("--npm", type=Path)
    parser.add_argument("--publish", action="store_true")
    return parser.parse_args()


def main():
    args = arguments()
    if args.login:
        if args.npm is None:
            raise ValueError("login needs the Bazel npm CLI")
        # Keep the runfiles symlink path so the JS launcher can locate its runtime.
        subprocess.run([str(args.npm.absolute()), "login", "--registry", REGISTRY], check=True)
        return
    manifests = {document["name"]: document for document in (
        json.loads(path.read_text()) for path in args.manifest
    )}
    release = plan(args.tag, manifests) if args.tag else package_plan(args.package, manifests)
    name = release["name"]
    if name == cli_package.CLI:
        cli_publication(args, release, manifests[name])
    else:
        archives = {}
        for path in args.archive:
            with tarfile.open(path) as archive:
                archive_name = json.load(archive.extractfile("package/package.json"))["name"]
            if archive_name in archives:
                raise ValueError(f"duplicate archive for {archive_name}")
            validate_archive(path, manifests[archive_name])
            archives[archive_name] = path.resolve()
        if args.publish:
            if args.npm is None or name not in archives:
                raise ValueError("publication needs the Bazel CLI and validated archive")
            publish(
                release, manifests[name], archives[name],
                str(args.npm.absolute()), trusted=args.tag is not None,
            )
    print(json.dumps(release, sort_keys=True))


if __name__ == "__main__":
    main()
