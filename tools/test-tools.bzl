"""Pinned executable inputs for repository tool contracts."""

load("@bazel_tools//tools/build_defs/repo:http.bzl", "http_archive")
load("@rules_nixpkgs_core//:nixpkgs.bzl", "nixpkgs_package")


_PROOF_HOST = "x86_64-unknown-linux-gnu"


def _proof_sysroot_impl(ctx):
    dist = "https://static.rust-lang.org/dist/" + ctx.attr.dist_prefix
    release = "%s-%s" % (ctx.attr.channel, _PROOF_HOST)
    target_lib = "lib/rustlib/" + _PROOF_HOST
    ctx.download_and_extract(
        dist + "rustc-%s.tar.xz" % release,
        "",
        ctx.attr.rustc_sha256,
        "tar.xz",
        "rustc-%s/rustc" % release,
    )
    ctx.download_and_extract(
        dist + "rust-std-%s.tar.xz" % release,
        target_lib,
        ctx.attr.std_sha256,
        "tar.xz",
        "rust-std-%s/rust-std-%s/%s" % (release, _PROOF_HOST, target_lib),
    )
    ctx.file("BUILD.bazel", """\
package(default_visibility = ["//visibility:public"])
exports_files(["bin/rustc"])
filegroup(name = "sysroot", srcs = glob(["lib/*.so", "lib/*.so.*", "%s/lib/**"]))
""" % target_lib)


_proof_sysroot = repository_rule(
    implementation = _proof_sysroot_impl,
    attrs = {
        "channel": attr.string(mandatory = True),
        "dist_prefix": attr.string(),
        "rustc_sha256": attr.string(mandatory = True),
        "std_sha256": attr.string(mandatory = True),
    },
)


def _test_tools_impl(ctx):
    nixpkgs_package(
        name = "contract_test_tools",
        nix_file = Label("//tools/host:test-tools.nix"),
        repository = "@nixpkgs",
        build_file_content = 'package(default_visibility = ["//visibility:public"])\nexports_files(["bin/git", "bin/bash", "bin/readlink", "bin/stat", "bin/sha256sum", "bin/uname", "bin/mkdir", "bin/dirname", "bin/flock", "bin/openssl"])\n',
    )
    nixpkgs_package(
        name = "codec_authoring_tools",
        nix_file = Label("//crates/pulsebeam-testdata:scripts/codec-tools.nix"),
        repository = "@nixpkgs",
        build_file_content = 'package(default_visibility = ["//visibility:public"])\nexports_files(["bin/python3", "bin/zstd"])\n',
    )
    nixpkgs_package(
        name = "admission_model_tools",
        attribute_path = "tlaplus",
        repository = "@nixpkgs",
        build_file_content = 'package(default_visibility = ["//visibility:public"])\nexports_files(["bin/tlc", "share/java/tla2tools.jar"])\n',
    )
    http_archive(
        name = "verus_linux",
        urls = ["https://github.com/verus-lang/verus/releases/download/release%2F0.2026.11.22.1ce6a59/verus-0.2026.11.22.1ce6a59-x86-linux.zip"],
        sha256 = "c955d5958877f4f907cce80aa996d4239a481984829d82e325938c7bf242b0db",
        strip_prefix = "verus-x86-linux",
        build_file_content = """\
package(default_visibility = ["//visibility:public"])
exports_files(["rust_verify", "version.json", "z3"])
filegroup(name = "proof_libraries", srcs = ["libverus_builtin.rlib", "libverus_builtin_macros.so", "libverus_state_machines_macros.so", "libvstd.rlib", "vstd.vir"])
""",
    )
    _proof_sysroot(
        name = "verus_sysroot",
        channel = "1.100.0",
        rustc_sha256 = "f1d0b1dec81dab6f523cd098507763487b0d4bd7fd2c87582f154128719be03b",
        std_sha256 = "4591b6486594ded52ecd6135db95bf9355bbd3ca7a380888b141528bbcf9a5d4",
    )
    http_archive(
        name = "kani_linux",
        urls = ["https://github.com/model-checking/kani/releases/download/kani-0.68.0/kani-0.68.0-x86_64-unknown-linux-gnu.tar.gz"],
        sha256 = "32e2b484d73ede0bbf64a2cf0879c4259422497d8aec4ee67d448de9ae7843d3",
        strip_prefix = "kani-0.68.0",
        build_file_content = """\
package(default_visibility = ["//visibility:public"])
exports_files(["bin/kani-driver"])
filegroup(name = "executables", srcs = ["bin/kani-compiler", "bin/cbmc", "bin/goto-cc", "bin/goto-instrument"])
filegroup(name = "runtime", srcs = ["rustc-version", "rust-toolchain-version", "library/kani/kani_lib.c"] + glob(["lib/**"]))
""",
    )
    _proof_sysroot(
        name = "kani_sysroot",
        channel = "nightly",
        dist_prefix = "2026-08-21/",
        rustc_sha256 = "e531815fa551362b5a485e0d286b6c96555312d49359c0b8fe9e8f34c45594b4",
        std_sha256 = "52cd12570c6f967c3d04173e061fdab1cd44ab9613f53df8e04f7ce3b52ea3a3",
    )
    return ctx.extension_metadata(reproducible = True)


test_tools = module_extension(implementation = _test_tools_impl, os_dependent = True, arch_dependent = True)
