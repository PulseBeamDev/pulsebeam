"""Run a standalone Kani harness with the pinned host toolchain."""

load("@rules_python//python:defs.bzl", "py_test")

_TOOLS = {
    "driver": "@kani_linux//:bin/kani-driver",
    "rustc": "@kani_sysroot//:bin/rustc",
    "clang": "@llvm_toolchain_llvm//:bin/clang-20",
    "loader": "@nix_sdk//:lib/ld-linux-x86-64.so.2",
    "patchelf": "@native_agent_patchelf//:patchelf-0.17.2.4.data/scripts/patchelf",
}

_RUNTIME = [
    "@kani_linux//:executables",
    "@kani_linux//:runtime",
    "@kani_sysroot//:sysroot",
    "@llvm_toolchain_llvm//:include",
    "@nix_sdk//:proof_headers",
    "@nix_sdk//:proof_runtime",
]

def standalone_kani_test(name, main, sources, deps = [], args = []):
    input_args = []
    for key, target in (_TOOLS | sources).items():
        input_args.extend(["--" + key, "$(rootpath %s)" % target])
    py_test(
        name = name,
        srcs = [main],
        main = main,
        args = input_args + args,
        data = _TOOLS.values() + sources.values() + _RUNTIME,
        size = "small",
        # The shipping and negative-control solver runs share this watchdog.
        timeout = "moderate",
        target_compatible_with = ["@platforms//os:linux", "@platforms//cpu:x86_64"],
        tags = ["block-network"],
        deps = deps + ["//tools:proof_receipt"],
    )
