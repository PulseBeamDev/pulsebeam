"""Qualify byte-identical standalone and npm CLI assets on their target host."""

import argparse
from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import platform
import subprocess
import tarfile
import tempfile
from threading import Thread
import tomllib
from urllib.parse import unquote

from archive_contract import archive_binary, sha256, verify_checksum
from elf_contract import validate as validate_elf


PLATFORMS = {
    "x86_64-unknown-linux-gnu": "linux-x64",
    "aarch64-unknown-linux-gnu": "linux-arm64",
}
BIN = "pulsebeam-cli"
DOCS = ("LICENSE", "README.md")
WRAPPER = "cli.tgz"


def cli_config(path):
    config = tomllib.loads(path.read_text())
    platforms = sorted((row["target"], row["npm"]) for row in config["targets"])
    if platforms != sorted(PLATFORMS.items()) or config["cli"]["name"] != BIN:
        raise ValueError("unexpected CLI platform matrix or binary name")
    return config


def native_target():
    os_name, machine = platform.system(), platform.machine()
    cpu = "aarch64" if machine == "arm64" else machine
    target = f"{cpu}-unknown-linux-gnu"
    if os_name != "Linux" or target not in PLATFORMS:
        raise ValueError(f"unsupported CLI host: {os_name}/{machine}")
    return target


def archives(target):
    native = f"cli-{PLATFORMS[target]}.tgz"
    github = f"{BIN}-{target}.tar.xz"
    return native, github


def inspect_native(path, target, readelf):
    loader = {
        "x86_64-unknown-linux-gnu": "/lib64/ld-linux-x86-64.so.2",
        "aarch64-unknown-linux-gnu": "/lib/ld-linux-aarch64.so.1",
    }[target]
    needed = validate_elf(path, readelf, interpreter=loader)
    baseline = {"libc.so.6", "libdl.so.2", "libgcc_s.so.1", "libm.so.6", "libpthread.so.0", "librt.so.1", "libstdc++.so.6", Path(loader).name}
    assert needed <= baseline, needed - baseline


def npm_manifest(path):
    with tarfile.open(path, "r:gz") as bundle:
        return json.load(bundle.extractfile("package/package.json"))


@contextmanager
def registry(tarballs, version):
    hits = []
    names = {"@pulsebeam/cli": {}, **{
        f"@pulsebeam/cli-{platform_key}": {
            "os": ["linux"], "cpu": [platform_key.removeprefix("linux-")], "libc": ["glibc"],
        } for platform_key in PLATFORMS.values()
    }}

    class Registry(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            path = unquote(self.path.lstrip("/"))
            if path in names:
                archive = tarballs.get(path)
                manifest = npm_manifest(archive) if archive else names[path]
                manifest = {**manifest, "name": path, "version": version}
                manifest["dist"] = {"tarball": f"{url}{path}/-/{version}.tgz"}
                body = json.dumps({"name": path, "dist-tags": {"latest": version}, "versions": {version: manifest}}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            suffix = f"/-/{version}.tgz"
            if not path.endswith(suffix):
                self.send_error(404)
                return
            name = path.removesuffix(suffix)
            hits.append(name)
            if name not in tarballs:
                self.send_error(404)
                return
            archive = tarballs[name]
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(archive.stat().st_size))
            self.end_headers()
            with archive.open("rb") as stream:
                while block := stream.read(1024 * 1024):
                    self.wfile.write(block)

    with ThreadingHTTPServer(("127.0.0.1", 0), Registry) as server:
        url = f"http://127.0.0.1:{server.server_port}/"
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield url, hits
        finally:
            server.shutdown()
            thread.join()


def compare_invocations(standalone, prefix, env, cwd):
    commands = ("key", "incident", "ownership", "token")
    checks = [(["--help"], 0), (["bench"], 2), (["not-a-command"], 2)]
    checks.extend(([command, "--help"], 0) for command in commands)
    for args, rc in checks:
        def invoke(command):
            proc = subprocess.run([*map(str, command), *args], env=env, cwd=cwd, capture_output=True, timeout=90)
            assert proc.returncode == rc, (command, proc.returncode, proc.stdout, proc.stderr)
            return proc.stdout if rc == 0 else proc.stderr

        expected = invoke([standalone])
        actual = invoke(prefix)
        assert actual.endswith(expected) and expected, (actual, expected)


def isolated_npm_env(home, url):
    env = {key: value for key, value in os.environ.items() if not key.lower().startswith("npm_config_")}
    for key in ("BASH_ENV", "ENV", "NODE_PATH", "NODE_OPTIONS", "LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH", "DYLD_FALLBACK_LIBRARY_PATH"):
        env.pop(key, None)
    # The Bazel JS launcher runs from installed runfiles, not the execroot.
    env.update(BAZEL_BINDIR=".", HOME=str(home), npm_config_registry=url, npm_config_cache=str(home / "cache"),
               npm_config_globalconfig=str(home / "npmrc-global"), npm_config_userconfig=str(home / "npmrc-user"),
               npm_config_ignore_scripts="true", npm_config_audit="false", npm_config_fetch_retries="0",
               npm_config_update_notifier="false",
               NO_PROXY="127.0.0.1", LANG="C", LC_ALL="C")
    return env


def qualify(args, temp):
    target = native_target()
    config = cli_config(args.distribution)["cli"]
    native, github = archives(target)
    standalone = temp / BIN
    github_archive = args.github / github
    npm_archive = args.packages / native
    wrapper = args.packages / WRAPPER
    version = npm_manifest(wrapper)["version"]
    assert npm_manifest(npm_archive)["version"] == version
    assert npm_manifest(npm_archive)["name"] == f"@pulsebeam/cli-{PLATFORMS[target]}"
    digest = archive_binary(github_archive, binary=BIN, documents=DOCS, out=standalone)
    assert digest == sha256(args.binary)
    with tarfile.open(npm_archive, "r:gz") as bundle:
        item = bundle.getmember(f"package/bin/{BIN}")
        assert item.isfile() and item.mode == 0o755
        with bundle.extractfile(item) as stream:
            assert digest == hashlib.file_digest(stream, "sha256").hexdigest()
    inspect_native(standalone, target, args.readelf)
    # A scratch HOME/cache, no inherited npm configuration, scripts disabled, and
    # only one real platform archive available from the loopback registry.
    packages = {npm_manifest(path)["name"]: path for path in (wrapper, npm_archive)}
    with registry(packages, version) as (url, hits):
        compare_invocations(standalone, [args.npx.absolute(), "--yes", "@pulsebeam/cli"], isolated_npm_env(temp, url), temp)
        assert set(hits) == packages.keys(), hits
    return {
        "target": target, "version": version, "tag": config["tag-prefix"] + version,
        "sha256": {github: verify_checksum(github_archive), native: sha256(npm_archive), WRAPPER: sha256(wrapper)},
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("distribution", "github", "packages", "npx", "binary", "readelf"):
        parser.add_argument(f"--{key}", required=True, type=Path)
    parser.add_argument("--receipt", type=Path)
    args = parser.parse_args()
    if args.receipt is None:
        test_outputs = os.environ.get("TEST_UNDECLARED_OUTPUTS_DIR")
        if test_outputs is None:
            parser.error("--receipt is required outside Bazel tests")
        args.receipt = Path(test_outputs) / "cli-install-receipt.json"
    with tempfile.TemporaryDirectory(dir=os.environ.get("TEST_TMPDIR")) as directory:
        receipt = qualify(args, Path(directory))
    args.receipt.write_text(json.dumps(receipt, sort_keys=True) + "\n")


if __name__ == "__main__":
    main()
