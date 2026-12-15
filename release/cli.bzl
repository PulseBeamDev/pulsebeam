"""Native CLI release assets assembled by the existing release packager."""

load("@bazel_lib//lib:run_binary.bzl", "run_binary")
load("@rules_pkg//pkg:mappings.bzl", "pkg_attributes", "pkg_files")
load("@rules_pkg//pkg:tar.bzl", "pkg_tar")
load("@rules_python//python:defs.bzl", "py_binary", "py_test")

CLI = "//crates/pulsebeam-cli:pulsebeam-cli"
CLI_MANIFEST = "//release/npm:package.json"
READELF = "@llvm_toolchain_llvm//:bin/llvm-readelf"
TRIPLE = "$(TARGET_CPU)-unknown-linux-gnu"
LINUX = ["@platforms//os:linux"] + select({
    "@platforms//cpu:x86_64": [],
    "@platforms//cpu:aarch64": [],
    "//conditions:default": ["@platforms//:incompatible"],
})


def cli_artifacts():
    pkg_files(
        name = "cli_archive_bin",
        srcs = [CLI],
        renames = {CLI: "pulsebeam-cli"},
        attributes = pkg_attributes(mode = "0755"),
        target_compatible_with = LINUX,
    )
    pkg_files(
        name = "cli_archive_docs",
        srcs = [
            "//crates/pulsebeam-cli:LICENSE",
            "//crates/pulsebeam-cli:README.md",
            "//crates/pulsebeam-libwebrtc-sys:webrtc_notices",
        ],
        attributes = pkg_attributes(mode = "0644"),
        target_compatible_with = LINUX,
    )
    pkg_tar(
        name = "cli_archive",
        srcs = [":cli_archive_bin", ":cli_archive_docs"],
        extension = "tar.xz",
        package_dir = "pulsebeam-cli-" + TRIPLE,
        mtime = 0,
        portable_mtime = False,
    )
    run_binary(
        name = "cli_local",
        tool = ":packager",
        srcs = [":cli_archive", CLI_MANIFEST, "distribution.toml"],
        args = [
            "--distribution", "cli",
            "--archive", "$(location :cli_archive)",
            "--manifest", "$(location %s)" % CLI_MANIFEST,
            "--config", "$(location distribution.toml)",
            "--triple", TRIPLE,
            "--out", "$(RULEDIR)/cli-artifacts",
        ],
        out_dirs = ["cli-artifacts"],
        target_compatible_with = LINUX,
    )
    sources = ["archive_contract.py", "cli_contract.py", "elf_contract.py"]
    tools = {
        "--distribution": "distribution.toml",
        "--npx": "//release/npm:npx",
        "--readelf": READELF,
    }
    tool_args = [arg for option, label in tools.items() for arg in [option, "$(rootpath %s)" % label]]
    py_binary(
        name = "qualify_cli",
        srcs = sources,
        main = "cli_contract.py",
        imports = ["."],
        args = tool_args,
        data = tools.values(),
        target_compatible_with = LINUX,
    )
    archives = {
        "--github": ":cli_local",
        "--packages": "//release/npm:cli_local",
        "--binary": CLI,
    }
    py_test(
        name = "cli_install_contract",
        srcs = sources,
        main = "cli_contract.py",
        imports = ["."],
        args = tool_args + [arg for option, label in archives.items() for arg in [option, "$(rootpath %s)" % label]],
        data = tools.values() + archives.values(),
        size = "medium",
        target_compatible_with = LINUX,
    )
