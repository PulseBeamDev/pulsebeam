"""Path-only Cargo workspace for binding generators, never for compilation."""

from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import tempfile
import tomllib


def project(member, workspace, defaults):
    manifest = tomllib.loads((member / "Cargo.toml").read_text())
    package = manifest["package"]
    lib = manifest["lib"]
    name = package["name"]
    lines = ["[package]", f'name = {json.dumps(name)}']
    for field in ("version", "edition"):
        value = package[field]
        if value == {"workspace": True}:
            value = defaults[field]
        lines.append(f"{field} = {json.dumps(value)}")
    lines.extend([
        "[lib]",
        f'name = {json.dumps(lib.get("name", name.replace("-", "_")))}',
        f'crate-type = {json.dumps(lib["crate-type"])}',
        "[features]",
    ])
    features = manifest.get("features", {})
    for feature, enables in features.items():
        local = [item for item in enables if item.startswith("agent_core/") or item in features]
        lines.append(f"{json.dumps(feature)} = {json.dumps(local)}")
    if name != "pulsebeam-agent-core":
        core = manifest["dependencies"]["agent_core"]
        lines.extend([
            "[dependencies.agent_core]",
            f'package = {json.dumps(core["package"])}',
            f'path = {json.dumps(core["path"])}',
        ])

    target = workspace / member
    (target / "src").mkdir(parents=True)
    (target / "src/lib.rs").touch()
    (target / "Cargo.toml").write_text("\n".join(lines) + "\n")
    shutil.copyfile(member / "uniffi.toml", target / "uniffi.toml")


@contextmanager
def metadata_workspace(host, cargo, rustc):
    config = tomllib.loads(Path("Cargo.toml").read_text())["workspace"]
    members = ["agents/pulsebeam-agent-core", f"agents/pulsebeam-agent-{host}"]
    with tempfile.TemporaryDirectory(prefix="pulsebeam-bindings-") as temp:
        workspace = Path(temp) / "workspace"
        for member in members:
            project(Path(member), workspace, config["package"])
        (workspace / "Cargo.toml").write_text(
            f'[workspace]\nresolver = {json.dumps(config["resolver"])}\nmembers = {json.dumps(members)}\n'
        )
        home = Path(temp) / "cargo-home"
        home.mkdir()
        yield workspace, os.environ | {
            "CARGO": str(Path(cargo).resolve()),
            "RUSTC": str(Path(rustc).resolve()),
            "CARGO_HOME": str(home),
            "CARGO_NET_OFFLINE": "true",
            "RUSTC_WRAPPER": "",
            "RUSTC_WORKSPACE_WRAPPER": "",
        }
