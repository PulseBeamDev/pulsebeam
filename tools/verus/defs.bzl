"""Pinned native Verus proof actions."""

load("@rules_python//python:defs.bzl", "py_test")

def verus_proof_test(name, main, source, stable_erasure = None, fragments = []):
    inputs = [
        ("driver", "@verus_linux//:rust_verify"),
        ("version", "@verus_linux//:version.json"),
        ("z3", "@verus_linux//:z3"),
        ("rustc", "@verus_sysroot//:bin/rustc"),
        ("loader", "@nix_sdk//:lib/ld-linux-x86-64.so.2"),
        ("patchelf", "@native_agent_patchelf//:patchelf-0.17.2.4.data/scripts/patchelf"),
        ("source", source),
    ]
    if stable_erasure:
        inputs.append(("erased", stable_erasure))
    inputs.extend([("fragment", label) for label in fragments])
    py_test(
        name = name,
        srcs = [main],
        main = main,
        args = [arg for flag, label in inputs for arg in ["--" + flag, "$(rootpath %s)" % label]],
        data = [label for _, label in inputs] + [
            "@nix_sdk//:proof_runtime",
            "@verus_linux//:proof_libraries",
            "@verus_sysroot//:sysroot",
        ],
        deps = ["//tools/verus:checked_proof"],
        size = "small",
        tags = ["block-network"],
        target_compatible_with = ["@platforms//os:linux", "@platforms//cpu:x86_64"],
    )
