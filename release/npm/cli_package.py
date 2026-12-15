"""Build the CLI npm archives and check their packaging contract."""

import argparse
import gzip
import io
import json
from pathlib import Path
import tarfile
import tomllib

CLI = "@pulsebeam/cli"
DISTRIBUTION = tomllib.loads((Path(__file__).parents[1] / "distribution.toml").read_text())
PLATFORMS = {row["target"]: row["npm"] for row in DISTRIBUTION["targets"]}
NATIVE = tuple(f"{CLI}-{platform}" for platform in PLATFORMS.values())
LAUNCHER = Path(__file__).with_name("cli.cjs")
BIN = {"pulsebeam-cli": LAUNCHER.name}
PAYLOAD = "bin/pulsebeam-cli"
DOCS = ("README.md", "LICENSE")
WEBRTC_NOTICES = "THIRD_PARTY_WEBRTC.md"
METADATA = ("version", "description", "license", "repository", "publishConfig")


def manifests(base):
    if (
        set(base) != {"name", "bin", *METADATA}
        or base["name"] != CLI or base["bin"] != BIN
        or base["publishConfig"] != {"access": "public"}
    ):
        raise ValueError("invalid canonical CLI manifest")
    native = {}
    for name, platform in zip(NATIVE, PLATFORMS.values()):
        native[name] = {
            "name": name,
            **{field: base[field] for field in METADATA},
            "os": ["linux"],
            "cpu": [platform.removeprefix("linux-")],
            "libc": ["glibc"],
        }
    return {
        **native,
        CLI: {**base, "optionalDependencies": dict.fromkeys(NATIVE, base["version"])},
    }


def write_archive(path, manifest, docs, payload, executable):
    def add(archive, name, source, size, mode):
        member = tarfile.TarInfo("package/" + name)
        member.size = size
        member.mode = mode
        archive.addfile(member, source)

    packed_manifest = (json.dumps(manifest, indent=2) + "\n").encode()
    with path.open("wb") as stream, gzip.GzipFile(
        filename="", mode="wb", fileobj=stream, mtime=0,
    ) as compressed, tarfile.open(fileobj=compressed, mode="w|") as archive:
        add(archive, "package.json", io.BytesIO(packed_manifest), len(packed_manifest), 0o644)
        for name, source_path in (*docs.items(), (payload, executable)):
            with source_path.open("rb") as source:
                add(archive, name, source, source_path.stat().st_size, 0o755 if name == payload else 0o644)


def pack(base, platform, binary, readme, license_path, out, webrtc_notices):
    if platform not in PLATFORMS.values():
        raise ValueError(f"unsupported CLI platform: {platform}")
    entries = manifests(base)
    native_name = f"{CLI}-{platform}"
    docs = dict(zip(DOCS, (readme, license_path)))
    out.mkdir(parents=True, exist_ok=True)
    write_archive(out / "cli.tgz", entries[CLI], docs, LAUNCHER.name, LAUNCHER)
    native_docs = {**docs, WEBRTC_NOTICES: webrtc_notices}
    write_archive(out / f"cli-{platform}.tgz", entries[native_name], native_docs, PAYLOAD, binary)


def validate_archive(path, expected):
    """Check identity and tar layout, not native executable qualification."""
    with tarfile.open(path, "r:gz") as archive:
        files = {}
        for member in archive:
            if not member.isfile() or member.name in files:
                raise ValueError(f"{path}: CLI archive requires unique regular files")
            files[member.name] = member
        manifest_path = "package/package.json"
        if manifest_path not in files:
            raise ValueError(f"{path}: missing CLI package.json")
        manifest = json.load(archive.extractfile(files[manifest_path]))
        name = manifest.get("name")
        if name not in expected or manifest != expected[name]:
            raise ValueError(f"{path}: packed CLI manifest differs from repository authority")
        executable = "package/" + (LAUNCHER.name if name == CLI else PAYLOAD)
        docs = DOCS if name == CLI else (*DOCS, WEBRTC_NOTICES)
        if set(files) != {manifest_path, executable, *("package/" + doc for doc in docs)}:
            raise ValueError(f"{path}: unexpected CLI archive layout")
        if files[executable].mode != 0o755 or any(not member.size for member in files.values()):
            raise ValueError(f"{path}: CLI archive requires nonempty files and an executable payload")
        if name == CLI and archive.extractfile(files[executable]).read() != LAUNCHER.read_bytes():
            raise ValueError(f"{path}: packed CLI launcher differs from repository authority")
        return name


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ("manifest", "binary", "readme", "license", "out", "webrtc-notices"):
        parser.add_argument("--" + flag, type=Path, required=True)
    parser.add_argument("--triple", choices=PLATFORMS, required=True)
    args = parser.parse_args()
    pack(
        json.loads(args.manifest.read_text()),
        PLATFORMS[args.triple], args.binary, args.readme, args.license, args.out, args.webrtc_notices,
    )


if __name__ == "__main__":
    main()
