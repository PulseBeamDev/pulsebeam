"""Enforce Cargo dependency direction across runtime, fabric and edge."""

from pathlib import Path
import tomllib
import unittest

CRATES = Path(__file__).resolve().parents[2] / "crates"
DEPENDENCIES = {"dependencies", "dev-dependencies", "build-dependencies"}
BACKENDS = {"tokio", "tokio-util"}


def dependencies(table):
    for name, value in table.items():
        if name in DEPENDENCIES:
            for alias, dependency in value.items():
                yield dependency.get("package", alias) if isinstance(dependency, dict) else alias
        elif isinstance(value, dict):
            yield from dependencies(value)


def manifest(owner):
    return tomllib.loads((CRATES / owner / "Cargo.toml").read_text())


class RuntimeBoundaryTests(unittest.TestCase):
    def assert_no_dependency(self, owner, forbidden):
        invalid = set(dependencies(manifest(owner))) & forbidden
        self.assertFalse(invalid, f"{owner} has forbidden dependencies: {sorted(invalid)}")

    def test_sfu_has_no_direct_backend_dependencies(self):
        self.assert_no_dependency("pulsebeam", BACKENDS)

    def test_runtime_has_no_fabric_or_edge_dependency(self):
        self.assert_no_dependency("pulsebeam-runtime", {"pulsebeam-fabric", "pulsebeam"})

    def test_fabric_uses_runtime_not_backend_or_edge(self):
        self.assert_no_dependency("pulsebeam-fabric", BACKENDS | {"pulsebeam"})
        self.assertIn("pulsebeam-runtime", set(dependencies({
            "dependencies": manifest("pulsebeam-fabric")["dependencies"],
        })))


if __name__ == "__main__":
    unittest.main()
