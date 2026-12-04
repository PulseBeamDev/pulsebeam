"""Native CLI release assets assembled by the existing release packager."""

load("@bazel_lib//lib:run_binary.bzl", "run_binary")
load("@rules_pkg//pkg:mappings.bzl", "pkg_attributes", "pkg_files")
load("@rules_pkg//pkg:tar.bzl", "pkg_tar")
load("@rules_python//python:defs.bzl", "py_binary", "py_test")

CLI = "//crates/pulsebeam-cli:pulsebeam-cli"
CLI_MANIFEST = "//release/npm:package.json"
READELF = "@llvm_toolchain_llvm//:bin/llvm-readelf"
TARGETS = {
    "x86_64-unknown-linux-gnu": "x86_64",
    "aarch64-unknown-linux-gnu": "aarch64",
}


def cli_artifacts():
    for triple, cpu in TARGETS.items():
        native.config_setting(
            name = triple,
            constraint_values = ["@platforms//os:linux", "@platforms//cpu:" + cpu],
        )
    compatible = select(
        {":" + t: [] for t in TARGETS} |
        {"//conditions:default": ["@platforms//:incompatible"]},
    )
    prefix = select({":" + t: "pulsebeam-cli-" + t for t in TARGETS})
    pkg_files(
        name = "cli_archive_bin",
        srcs = [CLI],
        prefix = prefix,
        renames = {CLI: "pulsebeam-cli"},
        attributes = pkg_attributes(mode = "0755"),
        target_compatible_with = compatible,
    )
    pkg_files(
        name = "cli_archive_docs",
        srcs = [
            "//crates/pulsebeam-cli:LICENSE",
            "//crates/pulsebeam-cli:README.md",
            "//crates/pulsebeam-libwebrtc-sys:webrtc_notices",
        ],
        prefix = prefix,
        attributes = pkg_attributes(mode = "0644"),
        target_compatible_with = compatible,
    )
    pkg_tar(
        name = "cli_archive",
        srcs = [":cli_archive_bin", ":cli_archive_docs"],
        extension = "tar.xz",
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
            "--triple",
        ] + select({":" + t: [t] for t in TARGETS}) + ["--out", "$(RULEDIR)/cli-artifacts"],
        out_dirs = ["cli-artifacts"],
        target_compatible_with = compatible,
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
        target_compatible_with = compatible,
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
        target_compatible_with = compatible,
    )
