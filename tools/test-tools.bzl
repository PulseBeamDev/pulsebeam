"""Pinned executable inputs for repository tool contracts."""

load("@bazel_tools//tools/build_defs/repo:http.bzl", "http_archive")
load("//tools:os.bzl", "locked_nix_package")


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
    locked_nix_package(
        name = "contract_test_tools",
        nix_file = Label("//tools/host:test-tools.nix"),
        build_file_content = 'package(default_visibility = ["//visibility:public"])\nexports_files(["bin/git", "bin/bash", "bin/readlink", "bin/stat", "bin/sha256sum", "bin/uname", "bin/mkdir", "bin/dirname", "bin/flock", "bin/openssl"])\n',
    )
    locked_nix_package(
        name = "codec_authoring_tools",
        nix_file = Label("//crates/pulsebeam-testdata:scripts/codec-tools.nix"),
        build_file_content = 'package(default_visibility = ["//visibility:public"])\nexports_files(["bin/python3", "bin/zstd"])\n',
    )
    locked_nix_package(
        name = "admission_model_tools",
        nix_file = Label("//tools/host:tlc.nix"),
        build_file_content = 'package(default_visibility = ["//visibility:public"])\nexports_files(["bin/tlc", "share/java/tla2tools.jar"])\n',
    )
    http_archive(
        name = "verus_linux",
        urls = ["https://github.com/verus-lang/verus/releases/download/release%2F0.2026.12.13.c2ee748/verus-0.2026.12.13.c2ee748-x86-linux.zip"],
        sha256 = "89abcab3d7c28414c3f6b8a438e67a5d1f45d4432e67a6f565130be60d76e865",
        strip_prefix = "verus-x86-linux",
        build_file_content = """\
package(default_visibility = ["//visibility:public"])
exports_files(["rust_verify", "version.json", "z3"])
filegroup(name = "proof_libraries", srcs = ["libverus_builtin.rlib", "libverus_builtin_macros.so", "libverus_state_machines_macros.so", "libvstd.rlib", "vstd.vir"])
""",
    )
    _proof_sysroot(
        name = "verus_sysroot",
        channel = "1.100.1",
        rustc_sha256 = "e8e8f0a79da23a7526aea34f2da59e96ea8f51e4ef5e5a3831f71f41e63a495e",
        std_sha256 = "27c6ff8ce7d6a968dc98c74e0c214a92a1e7b61d7c2b027189040bc649a4bdc1",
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
