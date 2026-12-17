"""Exercise release identity, packed artifacts, and publication boundaries."""

import argparse
import copy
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

from release.npm import release

parser = argparse.ArgumentParser()
parser.add_argument("--manifest", action="append", type=Path, required=True)
parser.add_argument("--archive", action="append", type=Path, required=True)
parser.add_argument("--npm", type=Path, required=True)
parser.add_argument("--login", type=Path, required=True)
parser.add_argument("--publisher", action="append", type=Path, required=True)
args, unittest_args = parser.parse_known_args()
MANIFESTS = {document["name"]: document for document in (
    json.loads(path.read_text()) for path in args.manifest
)}


class ReleaseContract(unittest.TestCase):
    def test_bazel_provisioned_npm_cli(self):
        self.assertEqual(subprocess.check_output([
            str(args.npm.resolve()), "--version",
        ], text=True).strip(), "12.2.3")

    def test_npm_launcher_without_bazel_test_environment(self):
        environment = {key: value for key, value in os.environ.items() if key not in (
            "TEST_SRCDIR", "RUNFILES", "RUNFILES_DIR", "RUNFILES_MANIFEST_FILE",
        )}
        run = subprocess.run

        def probe(command, **kwargs):
            self.assertIn(command[1], ("login", "publish"))
            result = run([command[0], "--version"], capture_output=True, text=True, **kwargs)
            self.assertEqual(result.stdout.strip(), "12.2.3")
            return result

        for login in (True, False):
            invocation = argparse.Namespace(
                login=login, npm=args.npm, manifest=args.manifest, archive=args.archive,
                tag=None, package="server", publish=True,
            )
            with self.subTest(login=login), patch.dict(os.environ, environment, clear=True), patch.object(
                release, "arguments", return_value=invocation
            ), patch("subprocess.run", side_effect=probe) as command, patch("sys.stdout", new_callable=io.StringIO):
                release.main()
                command.assert_called_once()

    def test_package_scoped_versions(self):
        for key, name in release.SDK_PACKAGES.items():
            version = MANIFESTS[name]["version"]
            self.assertEqual(release.plan(f"npm-{key}-v{version}", MANIFESTS), {
                "name": name, "version": version,
                "dist_tag": "next" if "-" in version else "latest",
            })
        for tag in ("v0.1.0", "pulsebeam-v0.1.0", "npm-react-v9.0.0", "npm-unknown-v0.1.0"):
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                release.plan(tag, MANIFESTS)

    def test_local_versions_match_ci_plans(self):
        for key, name in release.SDK_PACKAGES.items():
            for version, channel in (("0.2.0", "latest"), ("0.3.0-rc.1", "next")):
                with self.subTest(key=key, version=version):
                    manifests = copy.deepcopy(MANIFESTS)
                    manifests[name]["version"] = version
                    expected = {"name": name, "version": version, "dist_tag": channel}
                    self.assertEqual(release.package_plan(key, manifests), expected)
                    self.assertEqual(release.plan(f"npm-{key}-v{version}", manifests), expected)

    def test_prereleases_never_replace_latest(self):
        manifests = copy.deepcopy(MANIFESTS)
        manifests["@pulsebeam/react"]["version"] = "0.2.0-rc.1"
        self.assertEqual(release.plan("npm-react-v0.2.0-rc.1", manifests)["dist_tag"], "next")
        for version in ("01.2.0", "0.2.0-rc.01", "0.2.0+build", "0.2.0-", "0.2.0/other"):
            manifests["@pulsebeam/react"]["version"] = version
            with self.subTest(version=version), self.assertRaises(ValueError):
                release.plan("npm-react-v" + version, manifests)

    def test_local_commands_with_fixture_npm(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            npm = root / "npm"
            trace = root / "calls.jsonl"
            npm.write_text(
                f"#!{sys.executable}\n"
                "import json, os, sys\n"
                "with open(os.environ['NPM_FIXTURE_TRACE'], 'a') as trace:\n"
                "    trace.write(json.dumps(sys.argv[1:]) + '\\n')\n"
                "if sys.argv[1] == 'view':\n"
                "    print(json.dumps('0.1.0'))\n"
            )
            npm.chmod(0o755)
            environment = {key: value for key, value in os.environ.items() if key not in (
                "GITHUB_ACTIONS", "ACTIONS_ID_TOKEN_REQUEST_URL", "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
            )}
            environment["NPM_FIXTURE_TRACE"] = str(trace)
            subprocess.run([
                str(args.login.resolve()), "--login", "--npm", str(npm),
            ], env=environment, check=True)
            self.assertEqual(json.loads(trace.read_text()), ["login", "--registry", release.REGISTRY])
            for publisher in args.publisher:
                key = publisher.name.removeprefix("publish_")
                name = release.PACKAGES[key]
                manifest = next(path for path in args.manifest if json.loads(path.read_text())["name"] == name)
                archive = None
                for path in args.archive:
                    with tarfile.open(path) as packed:
                        if json.load(packed.extractfile("package/package.json"))["name"] == name:
                            archive = path
                            break
                self.assertIsNotNone(archive)
                trace.write_text("")
                output = subprocess.check_output([
                    str(publisher.resolve()), "--package", key, "--publish",
                    "--manifest", str(manifest.resolve()), "--archive", str(archive.resolve()),
                    "--npm", str(npm),
                ], env=environment, text=True)
                self.assertEqual(json.loads(output), release.package_plan(key, MANIFESTS))
                calls = [json.loads(line) for line in trace.read_text().splitlines()]
                if key == "react":
                    self.assertEqual(calls.pop(0), [
                        "view", "@pulsebeam/web@" + MANIFESTS[name]["dependencies"]["@pulsebeam/web"],
                        "version", "--json", "--registry", release.REGISTRY,
                    ])
                self.assertEqual(calls, [[
                    "publish", str(archive.resolve()), "--access", "public",
                    "--tag", release.package_plan(key, MANIFESTS)["dist_tag"],
                    "--ignore-scripts", "--registry", release.REGISTRY,
                ]])

    def test_actual_public_archives(self):
        names = set()
        for path in args.archive:
            with tarfile.open(path) as archive:
                name = json.load(archive.extractfile("package/package.json"))["name"]
            release.validate_archive(path, MANIFESTS[name])
            names.add(name)
        self.assertEqual(names, set(release.SDK_PACKAGES.values()))

    def test_agent_release_contract_is_wired(self):
        manifest = MANIFESTS["@pulsebeam/agent"]
        self.assertEqual(release.plan("npm-agent-v" + manifest["version"], MANIFESTS)["name"], manifest["name"])
        self.assertIn("publish_agent", {path.name for path in args.publisher})
        archives = []
        for path in args.archive:
            with tarfile.open(path) as archive:
                if json.load(archive.extractfile("package/package.json"))["name"] == manifest["name"]:
                    archives.append(path)
        self.assertEqual(len(archives), 1)
        invocation = argparse.Namespace(
            login=False, npm=args.npm, manifest=args.manifest, archive=archives,
            tag="npm-agent-v" + manifest["version"], package=None, publish=True,
        )
        with patch.object(release, "arguments", return_value=invocation), patch.object(
            release, "publish"
        ) as publish, patch("sys.stdout", new_callable=io.StringIO):
            release.main()
            self.assertEqual(publish.call_args.args[2], archives[0].resolve())
            invocation.archive = archives * 2
            with self.assertRaisesRegex(ValueError, "duplicate archive"):
                release.main()
            publish.assert_called_once()

    def test_rejects_missing_export(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "bad.tgz"
            with tarfile.open(path, "w:gz") as archive:
                for name, body in {
                    "package/package.json": json.dumps(MANIFESTS["@pulsebeam/server"]).encode(),
                    "package/README.md": b"readme", "package/LICENSE": b"license",
                }.items():
                    member = tarfile.TarInfo(name)
                    member.size = len(body)
                    archive.addfile(member, io.BytesIO(body))
            with self.assertRaisesRegex(ValueError, "public export"):
                release.validate_archive(path, MANIFESTS["@pulsebeam/server"])

    def test_rejects_invalid_web_runtime(self):
        manifest = MANIFESTS["@pulsebeam/web"]
        files = {
            "package/package.json": json.dumps(manifest).encode(),
            "package/README.md": b"readme",
            "package/LICENSE": b"license",
            **{"package/" + entry[2:]: b"entry" for entry in manifest["exports"]["."].values()},
        }
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "bad.tgz"
            for module in (b"", b'let encoded = "YmFk";', b'let encoded = "===";'):
                with self.subTest(module=module):
                    with tarfile.open(path, "w:gz") as archive:
                        for name, body in {**files, "package/dist/web/wasm-bytes.js": module}.items():
                            member = tarfile.TarInfo(name)
                            member.size = len(body)
                            archive.addfile(member, io.BytesIO(body))
                    with self.assertRaisesRegex(ValueError, "embedded WASM"):
                        release.validate_archive(path, manifest)

    def test_publication_requires_oidc(self):
        with patch.dict(os.environ, {}, clear=True), patch("subprocess.run") as command:
            with self.assertRaisesRegex(ValueError, "OIDC"):
                release.publish({}, MANIFESTS["@pulsebeam/server"], Path("package.tgz"), "npm")
            command.assert_not_called()

    def test_publish_uses_validated_archive_and_explicit_channel(self):
        environment = {
            "GITHUB_ACTIONS": "true", "ACTIONS_ID_TOKEN_REQUEST_URL": "fixture",
            "ACTIONS_ID_TOKEN_REQUEST_TOKEN": "fixture",
        }
        manifest = MANIFESTS["@pulsebeam/react"]
        with patch.dict(os.environ, environment, clear=True), patch("subprocess.run") as command, patch(
            "subprocess.check_output", return_value='"0.1.0"'
        ) as view:
            release.publish({"dist_tag": "next"}, manifest, Path("validated.tgz"), "bazel-npm")
            self.assertIn("@pulsebeam/web@" + manifest["dependencies"]["@pulsebeam/web"], view.call_args.args[0])
            command.assert_called_once_with([
                "bazel-npm", "publish", "validated.tgz", "--access", "public",
                "--tag", "next", "--provenance", "--ignore-scripts",
                "--registry", release.REGISTRY,
            ], check=True)
            view.return_value = ""
            command.reset_mock()
            with self.assertRaisesRegex(ValueError, "compatible"):
                release.publish({"dist_tag": "latest"}, manifest, Path("validated.tgz"), "bazel-npm")
            command.assert_not_called()

    def test_local_react_checks_web_and_propagates_npm_failures(self):
        manifest = MANIFESTS["@pulsebeam/react"]
        with patch.dict(os.environ, {}, clear=True), patch("subprocess.run") as command, patch(
            "subprocess.check_output", return_value="[]"
        ) as view:
            with self.assertRaisesRegex(ValueError, "compatible"):
                release.publish({"dist_tag": "latest"}, manifest, Path("validated.tgz"), "npm", trusted=False)
            command.assert_not_called()
            view.return_value = '"0.1.0"'
            command.side_effect = subprocess.CalledProcessError(1, "npm")
            with self.assertRaises(subprocess.CalledProcessError):
                release.publish({"dist_tag": "latest"}, manifest, Path("validated.tgz"), "npm", trusted=False)


if __name__ == "__main__":
    unittest.main(argv=[__file__] + unittest_args)
