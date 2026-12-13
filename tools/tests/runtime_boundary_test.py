"""The SFU consumes runtime services, never a backend scheduler directly."""

from pathlib import Path
import sys
import tomllib
import unittest


ROOT = Path(__file__).resolve().parents[2]
ENGINE_GRAPH = Path(sys.argv.pop(1))


def dependency_packages(table, kinds):
    for name, value in table.items():
        if name in kinds:
            for alias, dependency in value.items():
                yield dependency.get("package", alias) if isinstance(dependency, dict) else alias
        elif isinstance(value, dict):
            yield from dependency_packages(value, kinds)


class RuntimeBoundaryTests(unittest.TestCase):
    def test_sfu_has_no_direct_backend_dependencies(self):
        document = tomllib.loads((ROOT / "crates/pulsebeam/Cargo.toml").read_text())
        packages = set(dependency_packages(document, {"dependencies", "dev-dependencies", "build-dependencies"}))
        self.assertTrue(packages.isdisjoint({"tokio", "tokio-util", "pulsebeam-agent-quic", "quiche"}), packages)

    def test_transport_cargo_manifests_do_not_depend_on_runtime_or_fabric(self):
        for owner in ("crates/pulsebeam-rtc", "agents/pulsebeam-agent-quic"):
            with self.subTest(owner=owner):
                document = tomllib.loads((ROOT / owner / "Cargo.toml").read_text())
                packages = set(dependency_packages(document, {"dependencies", "build-dependencies"}))
                self.assertTrue(packages.isdisjoint({"pulsebeam-runtime", "pulsebeam-fabric", "pulsebeam"}), packages)

    def test_production_transport_bazel_graph_excludes_runtime_fabric_and_simulation(self):
        dependencies = ENGINE_GRAPH.read_text().splitlines()
        self.assertIn("//crates/pulsebeam-rtc:pulsebeam-rtc", dependencies)
        self.assertIn("//agents/pulsebeam-agent-quic:pulsebeam-agent-quic", dependencies)
        self.assertTrue(any("//quiche-" in label for label in dependencies))
        for dependency in dependencies:
            self.assertNotRegex(dependency, r"^//crates/pulsebeam(?:-runtime|-fabric)?[:/]")
            self.assertNotRegex(dependency, r"//noq(?:-proto)?-\d")
            self.assertNotIn("//crates/pulsebeam-sim-net:", dependency)
            self.assertNotIn("turmoil-net-", dependency)


if __name__ == "__main__":
    unittest.main()
