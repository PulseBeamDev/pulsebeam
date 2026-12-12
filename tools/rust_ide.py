"""Install stock rules_rust discovery and launch rust-analyzer with Bazel's tools."""

import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile


def launcher(path, analyzer, environment):
    # The editor starts long after setup exits. Only its server inherits these paths.
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as script:
        script.write("#!/bin/sh\n")
        for name, value in environment.items():
            script.write(f"export {name}={shlex.quote(str(value))}\n")
        script.write(f'export PATH={shlex.quote(str(path.parent.parent))}:"$PATH"\n')
        script.write(f'exec {shlex.quote(str(analyzer))} "$@"\n')
    os.chmod(script.name, 0o755)
    os.replace(script.name, path)


def configure(settings, cargo, rustc, toolchain):
    analyzer = Path(settings["rust-analyzer.server.path"])
    directory = Path(settings["rust-analyzer.workspace.discoverConfig"]["command"][0]).parent
    source = Path(toolchain["sysroot_src"]).relative_to(toolchain["sysroot"])
    sysroot = Path(subprocess.check_output([rustc, "--print", "sysroot"], text=True).strip())
    library_path = "DYLD_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
    environment = {
        "CARGO": cargo,
        "RUSTC": rustc,
        "RUST_SRC_PATH": (analyzer.parent.parent / source).resolve(strict=True),
        library_path: (sysroot / "lib").resolve(strict=True),
    }
    # Let rust-analyzer supply the edition from discovery, not an override command.
    formatter = settings.pop("rust-analyzer.rustfmt.overrideCommand", None)
    if formatter:
        [environment["RUSTFMT"]] = formatter
    server = directory / "pulsebeam-rust-analyzer"
    launcher(server, analyzer, environment)
    settings["rust-analyzer.server.path"] = str(server)
    settings["rust-analyzer.check.overrideCommand"] = [
        str(Path(sys.executable).resolve()), str(Path(__file__).resolve().with_name("rust_flycheck.py")),
        str(directory.parent), "$saved_file",
    ]
    settings["rust-analyzer.check.invocationStrategy"] = "once"
    settings["rust-analyzer.check.workspace"] = False


def neovim(settings):
    config = {}
    for key, value in settings.items():
        if key == "rust-analyzer.server.path":
            continue
        parent = config
        *parts, leaf = key.split(".")
        for part in parts:
            parent = parent.setdefault(part, {})
        parent[leaf] = value
    options = {"cmd": [settings["rust-analyzer.server.path"]], "settings": config}
    data = json.dumps(options, indent=2)
    delimiter = "="
    while f"]{delimiter}]" in data:
        delimiter += "="
    return f'require("lspconfig").rust_analyzer.setup(vim.json.decode([{delimiter}[{data}]{delimiter}]))'


def main():
    setup, cargo, rustc, toolchain, *args = sys.argv[1:]
    if not args or args[-1] not in ("neovim", "print"):
        sys.exit("usage: ./bazel run //:rust_ide -- [setup flags] neovim|print")
    root = Path(os.environ["BUILD_WORKSPACE_DIRECTORY"])
    env = os.environ | {"PATH": str(root) + os.pathsep + os.environ["PATH"]}
    snippet = subprocess.check_output([setup, *args[:-1], "print"], env=env, text=True)
    settings = json.loads(snippet)
    configure(settings, Path(cargo).resolve(strict=True), Path(rustc).resolve(strict=True),
              json.loads(Path(toolchain).read_text()))
    print(neovim(settings) if args[-1] == "neovim" else json.dumps(settings, indent=2))


if __name__ == "__main__":
    main()
