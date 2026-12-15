"""Exercise the release assembly without credentials or a publisher."""

import json
from pathlib import Path
import tempfile
import unittest

from archive_contract import sha256
from stage_publication import INSTALLER, stage


class PublicationTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.inputs, self.proofs, self.output = (root / name for name in ("inputs", "proofs", "output"))
        self.plan = {
            "tag": "pulsebeam-v1.2.3", "version": "1.2.3", "prerelease": False,
            "targets": [{"target": "x86_64-unknown-linux-gnu"}, {"target": "aarch64-unknown-linux-gnu"}],
        }
        global_dir = self.inputs / "global"
        global_dir.mkdir(parents=True)
        self.installer = global_dir / INSTALLER
        self.write_asset(self.installer, "installer")
        self.write_json(global_dir / "release-plan.json", self.plan)
        self.assets = {INSTALLER, INSTALLER + ".sha256", "release-plan.json"}
        for entry in self.plan["targets"]:
            target = entry["target"]
            bundle = self.inputs / f"release-{target}"
            bundle.mkdir()
            archive = self.write_bundle(target, f"archive {target}")
            proof = self.proofs / f"qa-release-proof-{target}" / "receipts/install_contract"
            proof.mkdir(parents=True)
            self.write_json(proof / "install-receipt.json", {
                "target": target, "version": self.plan["version"], "tag": self.plan["tag"],
                "archive": archive.name, "archive_sha256": sha256(archive),
                "installer_sha256": sha256(self.installer),
            })
            nested = proof / "logs"
            nested.mkdir()
            (nested / "release-portable.bep.jsonl").write_text("proof, not a release asset")
            self.assets.update([archive.name, archive.name + ".sha256", archive.with_suffix("").with_suffix(".json").name])

    def write_json(self, path, data):
        path.write_text(json.dumps(data))

    def write_asset(self, path, content):
        path.write_text(content)
        path.with_name(path.name + ".sha256").write_text(f"{sha256(path)}  {path.name}\n")

    def write_bundle(self, target, content):
        bundle = self.inputs / f"release-{target}"
        stem = f"pulsebeam-{target}"
        archive = bundle / (stem + ".tar.xz")
        self.write_asset(archive, content)
        self.write_json(bundle / (stem + ".json"), {
            "package": "pulsebeam", "target": target, "version": self.plan["version"], "tag": self.plan["tag"],
            "artifacts": {archive.name: {"sha256": sha256(archive), "size": archive.stat().st_size}},
        })
        return archive

    def assemble(self):
        stage(self.inputs, self.proofs, self.plan, self.output)

    def test_stages_only_exact_public_assets(self):
        self.assemble()
        self.assertEqual({path.name for path in self.output.iterdir()}, self.assets)
        self.assertTrue(all(path.is_file() for path in self.output.iterdir()))

    def test_rejects_extra_asset_and_missing_checksum(self):
        bundle = self.inputs / "release-x86_64-unknown-linux-gnu"
        unexpected = bundle / "proof"
        unexpected.mkdir()
        with self.assertRaisesRegex(ValueError, "unexpected asset inventory"):
            self.assemble()
        unexpected.rmdir()
        next(bundle.glob("*.sha256")).unlink()
        with self.assertRaisesRegex(ValueError, "unexpected asset inventory"):
            self.assemble()
        self.assertFalse(self.output.exists())

    def test_rejects_substituted_archive_with_valid_sidecar_and_metadata(self):
        self.write_bundle("aarch64-unknown-linux-gnu", "substitute")
        with self.assertRaisesRegex(ValueError, "not qualified for aarch64"):
            self.assemble()
        self.assertFalse(self.output.exists())

    def test_rejects_substituted_installer_with_valid_sidecar(self):
        self.write_asset(self.installer, "substitute")
        with self.assertRaisesRegex(ValueError, "not qualified for"):
            self.assemble()
        self.assertFalse(self.output.exists())


if __name__ == "__main__":
    unittest.main()
