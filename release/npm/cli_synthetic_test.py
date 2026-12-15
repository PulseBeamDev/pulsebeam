"""Prove the npm packaging/publication contract without compiling or publishing."""

import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

from release.npm import cli_package, release

BASE = json.loads(Path(__file__).with_name("package.json").read_text())
OIDC = {
    "GITHUB_ACTIONS": "true",
    "ACTIONS_ID_TOKEN_REQUEST_URL": "fixture",
    "ACTIONS_ID_TOKEN_REQUEST_TOKEN": "fixture",
}


class CliContract(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.manifest = self.root / "package.json"
        self.npm = self.root / "npm"
        self.command = self.enterContext(patch.object(release.subprocess, "run"))

    def bundle(self, base=BASE):
        self.manifest.write_text(json.dumps(base))
        native = []
        wrappers = []
        doc = self.root / "doc"
        doc.write_text("fixture\n")
        binary = self.root / "pulsebeam-cli"
        for platform in cli_package.PLATFORMS.values():
            binary.write_bytes(platform.encode())
            out = self.root / platform / "cli-artifacts"
            cli_package.pack(base, platform, binary, doc, doc, out, doc)
            wrappers.append(out / "cli.tgz")
            native.append(out / f"cli-{platform}.tgz")
        self.assertTrue(all(path.read_bytes() == wrappers[0].read_bytes() for path in wrappers))
        return [*native, wrappers[0]]

    def invoke(self, paths, *, version=BASE["version"], publish=True, tag=True, env=OIDC):
        command = [
            "release.py", "--manifest", str(self.manifest), "--npm", str(self.npm),
            *[arg for path in paths for arg in ("--archive", str(path))],
            *(["--tag", f"npm-cli-v{version}"] if tag else ["--package", "cli"]),
            *(["--publish"] if publish else []),
        ]
        with patch.object(sys, "argv", command), patch.dict(os.environ, env, clear=True), patch(
            "sys.stdout", new_callable=io.StringIO,
        ) as stdout:
            release.main()
            return json.loads(stdout.getvalue())

    def test_archive_payload_and_manifests(self):
        paths = self.bundle()
        expected = cli_package.manifests(BASE)
        self.assertEqual(expected[cli_package.CLI]["optionalDependencies"], dict.fromkeys(
            {"@pulsebeam/cli-linux-x64", "@pulsebeam/cli-linux-arm64"}, BASE["version"],
        ))
        for path, platform in zip(paths[:-1], cli_package.PLATFORMS.values()):
            with self.subTest(platform=platform), tarfile.open(path, "r:gz") as archive:
                name = cli_package.validate_archive(path, expected)
                self.assertEqual(name, "@pulsebeam/cli-" + platform)
                self.assertEqual(expected[name]["os"], ["linux"])
                self.assertEqual(expected[name]["cpu"], [platform.removeprefix("linux-")])
                self.assertEqual(expected[name]["libc"], ["glibc"])
                member = archive.getmember("package/bin/pulsebeam-cli")
                self.assertEqual(member.mode, 0o755)
                self.assertEqual(archive.extractfile(member).read(), platform.encode())
        self.assertEqual(cli_package.validate_archive(paths[-1], expected), "@pulsebeam/cli")

    def test_tagged_publication_orders_native_first(self):
        for version, dist_tag in (("1.2.3", "latest"), ("1.2.3-rc.1", "next")):
            with self.subTest(version=version):
                paths = self.bundle({**BASE, "version": version})
                self.command.reset_mock()
                self.assertEqual(self.invoke(paths[::-1], version=version), {
                    "name": "@pulsebeam/cli", "version": version, "dist_tag": dist_tag,
                    "tag": f"npm-cli-v{version}", "targets": cli_package.DISTRIBUTION["targets"],
                })
                self.assertEqual(self.command.call_count, 3)
                for call, path in zip(self.command.call_args_list, paths):
                    self.assertEqual(call.args[0], [
                        str(self.npm), "publish", str(path), "--access", "public", "--tag", dist_tag,
                        "--provenance", "--ignore-scripts", "--registry", release.REGISTRY,
                    ])
                    self.assertEqual(call.kwargs, {"check": True})

    def test_complete_validation_and_oidc_precede_publication(self):
        paths = self.bundle()
        self.invoke([], publish=False, env={})
        self.invoke(paths, publish=False, env={})
        for inputs, kwargs, message in (
            (paths, {"env": {}}, "OIDC"),
            (paths, {"version": "9.8.7"}, "does not match"),
            (paths[:-1], {}, "missing CLI archives"),
            (paths[1:], {}, "missing CLI archives"),
            (paths + paths[:1], {}, "multiple CLI archives"),
        ):
            with self.subTest(message=message), self.assertRaisesRegex(ValueError, message):
                self.invoke(inputs, **kwargs)
        self.command.assert_not_called()

    def test_local_bootstrap_uses_npm_login_not_oidc(self):
        self.invoke(self.bundle(), tag=False, env={})
        self.assertEqual(self.command.call_count, 3)
        for call in self.command.call_args_list:
            self.assertNotIn("--provenance", call.args[0])

    def test_rejects_legacy_macos_package_before_publishing(self):
        paths = self.bundle()
        legacy = self.root / "cli-darwin-arm64.tgz"
        with tarfile.open(paths[1], "r:gz") as source, tarfile.open(legacy, "w:gz") as archive:
            for member in source:
                with source.extractfile(member) as stream:
                    if member.name != "package/package.json":
                        archive.addfile(member, stream)
                        continue
                    manifest = json.load(stream)
                    manifest.update(name="@pulsebeam/cli-darwin-arm64", os=["darwin"])
                    del manifest["libc"]
                    body = json.dumps(manifest).encode()
                    member.size = len(body)
                    archive.addfile(member, io.BytesIO(body))
        with self.assertRaisesRegex(ValueError, "manifest differs"):
            self.invoke([*paths, legacy])
        self.command.assert_not_called()

    def test_native_failure_does_not_publish_wrapper(self):
        paths = self.bundle()
        self.command.side_effect = subprocess.CalledProcessError(1, ["npm", "publish"])
        with self.assertRaises(subprocess.CalledProcessError):
            self.invoke(paths)
        self.command.assert_called_once()
        self.assertEqual(self.command.call_args.args[0][2], str(paths[0]))

    def test_rejects_altered_archives_before_publishing(self):
        paths = self.bundle()
        wrapper = paths[-1]
        with tarfile.open(wrapper, "r:gz") as archive:
            original = {member.name: archive.extractfile(member).read() for member in archive}
        pkg, launcher = "package/package.json", "package/cli.cjs"
        valid = json.loads(original[pkg])
        ranged = dict.fromkeys(cli_package.NATIVE, "^" + BASE["version"])
        for change, message in (
            ({pkg: json.dumps({**valid, "optionalDependencies": ranged}).encode()}, "manifest differs"),
            ({pkg: json.dumps({**valid, "scripts": {"install": "not allowed"}}).encode()}, "manifest differs"),
            ({launcher: b"altered launcher"}, "launcher differs"),
            ({launcher: b""}, "nonempty"),
            ({"package/../escape": b"extra"}, "layout"),
        ):
            with self.subTest(message=message, change=change):
                with tarfile.open(wrapper, "w:gz") as archive:
                    for name, body in {**original, **change}.items():
                        member = tarfile.TarInfo(name)
                        member.size = len(body)
                        member.mode = 0o755 if name == launcher else 0o644
                        archive.addfile(member, io.BytesIO(body))
                with self.assertRaisesRegex(ValueError, message):
                    self.invoke(paths)
        self.command.assert_not_called()


if __name__ == "__main__":
    unittest.main()
