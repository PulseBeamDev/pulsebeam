"""Qualify the shipped installer and archived GNU server on the native host."""

import argparse
from functools import partial
import hashlib
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
from threading import Thread
import tomllib

from release.archive_contract import archive_binary, archive_path, native_target, sha256, verify_checksum
from release.listener_contract import loopback_env, request, reserve_ports, stop, wait_for


def production_listeners(binary, root, env):
    [ports] = reserve_ports(1)
    config = root / "server.toml"
    config.write_text(f'''[cluster]
id = "release-contract"
topology = "single_node"
advertise_host = "::1"
[cluster.gossip]
listen = "[::1]:{ports['gossip']}"
''')
    (root / "key-registry.json").write_text(json.dumps({
        "projectId": "p_00000000001R010000000000004",
        "keys": [{
            "keyId": "kid_00000000001R010000000000008",
            "publicKey": "MCowBQYDK2VwAyEA11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo",
        }],
    }))
    policy = root / "leap-seconds.list"
    policy.write_text("#@ 4500000000\n2272060800 10 # 1972 origin\n2287785600 11 # July 1972\n")
    log = root / "server.log"
    with log.open("wb") as output, subprocess.Popen([
        binary, "--config", config, "--data-dir", root / "state", "--data-threads", "1",
        "--rtc-port", str(ports["rtc"]), "--utc-policy", policy,
        "--http-listen", f"127.0.0.1:{ports['http']}", "--internal-listen", f"127.0.0.1:{ports['internal']}",
    ], cwd=root, env=env, stdout=output, stderr=subprocess.STDOUT) as node:
        try:
            wait_for(node, lambda deadline: (
                request(ports["internal"], "/healthz", deadline=deadline)[0] == 200
                and request(ports["http"], "/api/v1/native/admissions", deadline=deadline)[0] == 405
            ), "installed server did not open the production listeners", startup=True)
            assert request(ports["internal"], "/metrics")[0] == 200
            assert request(ports["http"], "/metrics")[0] == 404
        except Exception:
            print(log.read_text(errors="replace"))
            raise
        finally:
            stop(node)


def publication(args):
    package = tomllib.loads(args.manifest.read_text())["package"]
    distribution = tomllib.loads(args.distribution.read_text())["distribution"]
    installer = args.global_assets / "pulsebeam-installer.sh"
    archive = archive_path(args.local)
    archive_digest = verify_checksum(archive)
    installer_digest = verify_checksum(installer)
    version, target = package["version"], native_target()
    tag = distribution["tag-prefix"] + version
    plan = json.loads((args.global_assets / "release-plan.json").read_text())
    assert plan["tag"] == tag and plan["version"] == version
    assert plan["targets"] == distribution["targets"] and target in plan["targets"]
    assert {f"VERSION='{version}'", f"TAG='{tag}'", f"REPOSITORY='{distribution['repository']}'"} <= set(installer.read_text().splitlines())
    stem = archive.name.removesuffix(".tar.xz")
    metadata = json.loads((args.local / (stem + ".json")).read_text())
    assert metadata == {
        "package": package["name"], "target": target, "tag": tag, "version": version,
        "artifacts": {archive.name: {"sha256": archive_digest, "size": archive.stat().st_size}},
    }
    assert not any(args.local.glob("*-update*")), "the distribution still ships an updater"
    binary_digest = archive_binary(archive)
    assert binary_digest == sha256(args.built_binary), "archive server differs from the ELF proof target"
    return installer.resolve(), archive.resolve(), {
        "target": target, "version": version, "tag": tag, "archive": archive.name,
        "archive_sha256": archive_digest, "installer_sha256": installer_digest, "binary_sha256": binary_digest,
    }


def exercise_installer(installer, archive, receipt, root):
    stem = archive.name.removesuffix(".tar.xz")
    upgraded = root / archive.name
    replacement = b"#!/bin/sh\nprintf 'controlled fixture upgrade\\n'\n"
    with tarfile.open(upgraded, "w:xz") as bundle:
        info = tarfile.TarInfo(stem + "/pulsebeam")
        info.mode = 0o755
        info.size = len(replacement)
        bundle.addfile(info, io.BytesIO(replacement))
    checksum = root / (archive.name + ".sha256")
    checksum.write_text(f"{sha256(upgraded)}  {archive.name}\n")
    requests = []

    class Handler(SimpleHTTPRequestHandler):
        def do_GET(self):
            requests.append(self.path)
            if self.path.startswith("/install/"):
                self.path = self.path.removeprefix("/install")
                self.directory = str(archive.parent)
            super().do_GET()

    env = loopback_env(root)
    cargo = root / "cargo tools"
    env["CARGO_HOME"] = str(cargo)
    home = Path(env["HOME"])
    profiles = [home / name for name in (".profile", ".bash_profile", ".zshenv")]
    for profile in profiles:
        profile.write_text("# original profile\n")
    binary = cargo / "bin" / "pulsebeam"
    version = f"pulsebeam {receipt['version']}"
    command = ["sh", installer]
    with ThreadingHTTPServer(("127.0.0.1", 0), partial(Handler, directory=str(root))) as server:
        base = f"http://127.0.0.1:{server.server_port}"
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        thread.start()
        try:
            env["PULSEBEAM_DOWNLOAD_URL"] = f"{base}/install/{archive.name}"
            subprocess.run([*command, "--no-modify-path"], env=env, timeout=20, check=True)
            installed = sha256(binary)
            assert installed == receipt["binary_sha256"]
            assert subprocess.check_output([binary, "--version"], env=env, text=True, timeout=5).strip() == version
            production_listeners(binary, root, env)
            assert not binary.with_name("pulsebeam-update").exists()
            assert not Path(env["XDG_CONFIG_HOME"]).exists(), "installation must not require a receipt"
            assert not (cargo / "env").exists()
            assert all(profile.read_text() == "# original profile\n" for profile in profiles)

            subprocess.run(command, env=env, timeout=20, check=True)
            path_check = subprocess.check_output([
                "sh", "-ec", '. "$HOME/.profile"; command -v pulsebeam; exec pulsebeam --version',
            ], env=env, text=True, timeout=5)
            assert path_check.splitlines() == [str(binary), version]
            assert sha256(binary) == installed
            profile_contents = {profile: profile.read_bytes() for profile in [*profiles, cargo / "env"]}
            assert all(profile.read_text().count(str(cargo / "env")) == 1 for profile in profiles)

            env["PULSEBEAM_DOWNLOAD_URL"] = f"{base}/{archive.name}"
            subprocess.run(command, env=env, timeout=20, check=True)
            assert binary.read_bytes() == replacement, "installer did not replace the installed executable"
            checksum.write_text(f"{'0' * 64}  {archive.name}\n")
            rejected = subprocess.run(command, env=env, capture_output=True, text=True, timeout=20)
            assert rejected.returncode != 0 and "checksum mismatch" in rejected.stderr
            assert binary.read_bytes() == replacement, "failed verification modified the installation"
            assert all(profile.read_bytes() == content for profile, content in profile_contents.items())
            expected = [f"{prefix}/{archive.name}{suffix}" for prefix in ("/install", "/install", "", "")
                        for suffix in ("", ".sha256")]
            assert requests == expected, requests
        finally:
            server.shutdown()
            thread.join()
    return {
        "installed_sha256": installed, "upgrade_sha256": hashlib.sha256(replacement).hexdigest(),
        "controls": ["live-production-listeners", "public-metrics-refused", "path-installed", "path-opt-out",
                     "replacement-atomic", "bad-checksum-refused"],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("local", "global-assets", "manifest", "distribution", "built-binary"):
        parser.add_argument(f"--{option}", required=True, type=Path)
    args = parser.parse_args()
    installer, archive, receipt = publication(args)
    with tempfile.TemporaryDirectory(prefix="pulsebeam-distribution-") as temp:
        receipt.update(exercise_installer(installer, archive, receipt, Path(temp)))
    (Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]) / "install-receipt.json").write_text(
        json.dumps(receipt, indent=2, sort_keys=True) + "\n",
    )


if __name__ == "__main__":
    main()
