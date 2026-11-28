"""Checkout attribution is independent of the declared replay runtime."""

import argparse
import importlib.util
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


TOOLS = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("simulation_runner", TOOLS / "run-simulations.py")
RUNNER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(RUNNER)


class SimulationProvenanceContract(unittest.TestCase):
    def test_proof_uses_runtime_contents_and_logical_roles(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            original, relocated = root / "original", root / "relocated"
            original.mkdir()
            relocated.mkdir()
            for checkout in (original, relocated):
                (checkout / "binary").write_bytes(b"same executable")
                (checkout / "cli").write_bytes(b"same helper")
                (checkout / "unrelated").write_text(checkout.name)

            def media(checkout):
                return RUNNER.runtime_proof("//:replay", checkout / "binary", checkout / "cli")

            def membership(checkout):
                return RUNNER.runtime_proof("//crates/pulsebeam-simulator:membership_replay", checkout / "binary")

            media_proof = media(original)
            membership_proof = membership(original)
            self.assertEqual(media(relocated), media_proof)
            self.assertEqual(membership(relocated), membership_proof)
            self.assertNotIn("incident_cli", membership_proof["inputs"])
            (relocated / "cli").write_bytes(b"changed helper")
            self.assertNotEqual(media(relocated), media_proof)
            self.assertEqual(membership(relocated), membership_proof)
            self.assertNotEqual(
                RUNNER.runtime_proof("//:wrong_owner", original / "binary", original / "cli"), media_proof,
            )

    def test_workspace_status_attributes_clean_dirty_staged_and_untracked_sources(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            tools = Path(OPTIONS.git).absolute().parent
            home = root / ".home"
            home.mkdir()
            env = {
                "PATH": str(tools), "HOME": str(home), "LC_ALL": "C.UTF-8",
                "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull, "GIT_TEMPLATE_DIR": "",
            }

            def git(*args):
                return subprocess.check_output([str(tools / "git"), *args], cwd=root, env=env, text=True).strip()

            def status():
                output = subprocess.check_output(
                    [str(tools / "bash"), str(TOOLS / "simulation-status.sh")], cwd=root, env=env, text=True,
                )
                entries = dict(line.split(" ", 1) for line in output.splitlines())
                self.assertEqual(entries["STABLE_SIM_REVISION"], git("rev-parse", "HEAD"))
                self.assertRegex(entries["STABLE_SIM_FINGERPRINT"], r"^[a-f0-9]{64}$")
                self.assertIn(entries["STABLE_SIM_DIRTY"], ("true", "false"))
                return entries

            git("init", "-q")
            git("config", "user.email", "fixture@example.invalid")
            git("config", "user.name", "Fixture")
            (root / ".gitignore").write_text("ignored\n")
            source = root / "source"
            source.write_text("original")
            git("add", ".")
            git("commit", "-qm", "fixture")
            clean = status()
            self.assertEqual(clean["STABLE_SIM_DIRTY"], "false")
            (root / "ignored").write_text("ignored data")
            self.assertEqual(status(), clean)
            source.write_text("modified")
            dirty = status()
            self.assertEqual(dirty["STABLE_SIM_DIRTY"], "true")
            self.assertNotEqual(dirty["STABLE_SIM_FINGERPRINT"], clean["STABLE_SIM_FINGERPRINT"])
            git("add", "source")
            self.assertEqual(status(), dirty)
            source.write_text("modified again")
            self.assertNotEqual(status()["STABLE_SIM_FINGERPRINT"], dirty["STABLE_SIM_FINGERPRINT"])
            git("reset", "--hard", "HEAD")
            untracked = root / "untracked with spaces"
            untracked.write_text("first")
            first = status()
            untracked.write_text("second")
            self.assertNotEqual(status()["STABLE_SIM_FINGERPRINT"], first["STABLE_SIM_FINGERPRINT"])
            untracked.unlink()
            self.assertEqual(status(), clean)
            source.unlink()
            self.assertNotEqual(status()["STABLE_SIM_FINGERPRINT"], clean["STABLE_SIM_FINGERPRINT"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--git", required=True)
    OPTIONS, remaining = parser.parse_known_args()
    unittest.main(argv=[__file__, *remaining])
