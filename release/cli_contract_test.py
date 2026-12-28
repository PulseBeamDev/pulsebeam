"""Non-publishing checks of CLI release staging and the clean npx witness."""

import argparse
import json
from pathlib import Path
import tempfile
import tomllib
import unittest

from archive_contract import sha256
from cli_contract import BIN, PLATFORMS, WRAPPER, archives, compare_invocations, isolated_npm_env, native_target, registry
from release.npm.cli_package import CLI, pack
from stage_publication import stage_cli


class CliReleaseTest(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.inputs, self.proofs, self.output = (self.root / name for name in ("inputs", "proofs", "output"))
        self.manifest = json.loads(ARGS.manifest.read_text())
        self.version = self.manifest["version"]
        self.tag = f"npm-cli-v{self.version}"
        self.plan = {"name": CLI, "version": self.version, "dist_tag": "latest", "tag": self.tag,
                     "targets": tomllib.loads(ARGS.config.read_text())["targets"]}
        self.document = self.root / "doc"
        self.document.write_text("documentation\n")
        self.binary = self.root / BIN
        self.binary.write_text('#!/bin/sh\ncase "$*" in\n"--help"|"key --help"|"incident --help"|"ownership --help"|"token --help") printf "%s\\n" "$*" ;;\n*) echo bad argument >&2; exit 2 ;;\nesac\n')
        self.binary.chmod(0o755)

    def populate(self):
        for target in PLATFORMS:
            self.bundle(target)

    def bundle(self, target, *, wrapper=None):
        native, github = archives(target)
        bundle, proof = self.inputs / target, self.proofs / target
        bundle.mkdir(parents=True, exist_ok=True)
        proof.mkdir(parents=True, exist_ok=True)
        pack(self.manifest, PLATFORMS[target], self.binary, self.document, self.document, bundle)
        if wrapper is not None:
            (bundle / WRAPPER).write_bytes(wrapper)
        archive = bundle / github
        archive.write_text(f"fixture for {target}")
        digest = sha256(archive)
        (bundle / (github + ".sha256")).write_text(f"{digest}  {github}\n")
        (bundle / (github.removesuffix(".tar.xz") + ".json")).write_text(json.dumps({
            "package": BIN, "target": target, "version": self.version, "tag": self.tag,
            "artifacts": {github: {"sha256": digest, "size": archive.stat().st_size}},
        }))
        (proof / "cli-install-receipt.json").write_text(json.dumps({
            "target": target, "version": self.version, "tag": self.tag,
            "sha256": {github: digest, native: sha256(bundle / native), WRAPPER: sha256(bundle / WRAPPER)},
        }))
        return bundle / native, bundle / WRAPPER

    def stage(self, tag=None, config=None):
        stage_cli(self.inputs, self.proofs, self.plan, self.output, config or ARGS.config, tag or self.tag)

    def test_stages_only_qualified_gnu_linux_targets(self):
        self.populate()
        self.stage()
        self.assertEqual({p.name for p in (self.output / "npm").iterdir()}, {
            "cli.tgz", "cli-linux-x64.tgz", "cli-linux-arm64.tgz",
        })
        self.assertEqual({p.name for p in (self.output / "github").iterdir()}, {
            f"pulsebeam-cli-{cpu}-unknown-linux-gnu.tar.xz{suffix}"
            for cpu in ("x86_64", "aarch64") for suffix in ("", ".sha256")
        })

    def test_rejects_changed_release_target_matrix(self):
        config = self.root / "distribution.toml"
        x64, arm64 = self.plan["targets"]
        for targets in ([x64], [x64, arm64, arm64], [x64, arm64, dict(arm64, target="aarch64-apple-darwin")],
                        [dict(x64, npm=arm64["npm"]), dict(arm64, npm=x64["npm"])]):
            with self.subTest(targets=targets):
                config.write_text('[cli]\nname = "pulsebeam-cli"\ntag-prefix = "npm-cli-v"\n' + "".join(
                    f'[[targets]]\ntarget = "{row["target"]}"\nnpm = "{row["npm"]}"\n' for row in targets
                ))
                with self.assertRaisesRegex(ValueError, "platform matrix"):
                    self.stage(config=config)
                self.assertFalse(self.output.exists())

    def test_rejects_unqualified_inputs(self):
        self.populate()
        target = next(iter(PLATFORMS))
        with self.assertRaisesRegex(ValueError, "identity"):
            self.stage("npm-cli-v9.0.0")
        self.bundle(target, wrapper=b"different wrapper with valid receipt")
        with self.assertRaisesRegex(ValueError, "wrapper differs"):
            self.stage()
        native, _ = self.bundle(target)
        native.write_bytes(b"substituted binary package")
        with self.assertRaisesRegex(ValueError, "not qualified"):
            self.stage()
        self.bundle(target)
        (self.proofs / target / "cli-install-receipt.json").unlink()
        with self.assertRaises(FileNotFoundError):
            self.stage()
        self.assertFalse(self.output.exists())

    def test_receipt_binds_release_identity_and_each_archive(self):
        self.populate()
        target = "aarch64-unknown-linux-gnu"
        path = self.proofs / target / "cli-install-receipt.json"
        receipt = json.loads(path.read_text())
        stale_version = self.version + "-stale"
        for field, change in (
            ("target", {"target": "x86_64-unknown-linux-gnu"}),
            ("version", {"version": stale_version}),
            ("tag", {"tag": "npm-cli-v" + stale_version}),
            *((name, {"sha256": {**receipt["sha256"], name: "0" * 64}})
              for name in (*archives(target), WRAPPER)),
        ):
            with self.subTest(field=field):
                path.write_text(json.dumps({**receipt, **change}))
                with self.assertRaisesRegex(ValueError, f"not qualified for {target}"):
                    self.stage()
                self.assertFalse(self.output.exists())

    def test_clean_npx_resolves_only_matching_optional_dependency(self):
        try:
            target = native_target()
        except ValueError as error:
            self.skipTest(str(error))
        native, wrapper = self.bundle(target)
        packages = {CLI: wrapper, f"{CLI}-{PLATFORMS[target]}": native}
        home = self.root / "home"
        home.mkdir()
        with registry(packages, self.version) as (url, hits):
            compare_invocations(self.binary, [ARGS.npx, "--yes", CLI], isolated_npm_env(home, url), home)
        self.assertEqual(set(hits), packages.keys())


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    for name in ("npx", "config", "manifest"):
        parser.add_argument(f"--{name}", type=lambda arg: Path(arg).absolute(), required=True)
    ARGS = parser.parse_args()
    unittest.main(argv=[__file__])
