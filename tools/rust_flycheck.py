"""Select a compilation target for rules_rust's positional flycheck command."""

import json
import os
from pathlib import Path
import subprocess
import sys
import xml.etree.ElementTree as ET


RUST_RULE = "^rust_(library|dylib_library|cdylib_library|static_library|proc_macro|binary|test) rule$"


def owner(root, saved):
    saved.relative_to(root)
    try:
        info = json.loads((root / ".rules_rust_analyzer/toolchain_info.json").read_text())
    except (FileNotFoundError, json.JSONDecodeError):
        info = {}
    labels = info.get("file_labels", {})
    if str(saved) in labels:
        return labels[str(saved)]

    directory = saved.parent
    while not any((directory / build).is_file() for build in ("BUILD.bazel", "BUILD")):
        if directory == root:
            raise ValueError(f"no Bazel package for {saved}")
        directory = directory.parent
    package = "//" + "/".join(directory.relative_to(root).parts)
    source = f"{package}:{saved.relative_to(directory)}"
    rules = subprocess.check_output([
        root / "bazel", "query", "--noimplicit_deps", "--output=xml",
        f'kind("{RUST_RULE}", "{package}:*")',
    ], cwd=root)
    matches = {
        rule.attrib["name"] for rule in ET.fromstring(rules).findall("rule")
        if any(src.get("value") == source for src in rule.findall("list[@name='srcs']/label"))
    }
    if not matches:
        raise ValueError(f"no Rust compilation target owns {source}")
    return min(matches.intersection(labels.values()) or matches)


if __name__ == "__main__":
    root, saved = map(Path, sys.argv[1:])
    os.chdir(root)
    flycheck = root / ".rules_rust_analyzer/flycheck.exe"
    saved = saved.absolute()
    os.execl(flycheck, flycheck, owner(root, saved), saved)
