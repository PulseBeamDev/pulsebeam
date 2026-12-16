"""Import the locked OS-only SDK using maintained Nix repository rules."""

load("@rules_nixpkgs_core//:nixpkgs.bzl", "nixpkgs_local_repository", "nixpkgs_package")


_LINUX_SDK_BUILD = """\
package(default_visibility = ["//visibility:public"])

# A single directory becomes a Clang module-map umbrella. The projected
# headers symlink outside it, so declare the headers as textual inputs.
filegroup(
    name = "sysroot",
    srcs = glob(["include/**", "lib/**", "usr/include/**", "usr/lib/**"]),
)

exports_files(["lib/ld-linux-x86-64.so.2"])
filegroup(
    name = "proof_runtime",
    srcs = [
        "lib/libc.so.6", "lib/libdl.so.2",
        "lib/libgcc_s.so.1", "lib/libm.so.6", "lib/libpthread.so.0",
        "lib/librt.so.1", "lib/libstdc++.so.6", "lib/libz.so.1",
    ],
)

filegroup(name = "proof_headers", srcs = glob(["include/**"]))
"""

_DARWIN_SDK_BUILD = """\
load("@rules_cc//cc/toolchains:args.bzl", "cc_args")
load("@rules_cc//cc/toolchains:feature.bzl", "cc_feature")

package(default_visibility = ["//visibility:public"])

filegroup(
    name = "sysroot",
    srcs = glob(["System/Library/**", "usr/include/**", "usr/lib/**", "SDKSettings.*"]),
)

# rustc needs an absolute SDKROOT for its own SDK lookup, independently of
# the linker's sysroot flag. rules_rust substitutes ${pwd} in the link env.
cc_args(
    name = "sdkroot_env",
    actions = ["@rules_cc//cc/toolchains/actions:link_actions"],
    env = {"SDKROOT": "${{pwd}}/%s", "MACOSX_DEPLOYMENT_TARGET": "13.0"},
)

cc_feature(
    name = "darwin_sdk",
    args = [":sdkroot_env"],
    feature_name = "pulsebeam_darwin_sdk",
)
"""

SDK_EXEC_PATH = Label("@nix_sdk//:sysroot").workspace_root


_FLAKE_LOCK = Label("//tools/host:flake.lock")


def locked_nix_package(nix_file_deps = [], repository = Label("@nixpkgs//:nixpkgs"), **kwargs):
    # rules_nixpkgs tracks dependency paths, not their contents, on repin.
    # Make the lock a direct input of each package.
    nixpkgs_package(
        repository = repository,
        nix_file_deps = [str(_FLAKE_LOCK)] + nix_file_deps,
        **kwargs
    )


def _package_set(name, node):
    nixpkgs_local_repository(
        name = name,
        nix_file_deps = [_FLAKE_LOCK],
        nix_file_content = """
let
  lock = builtins.fromJSON (builtins.readFile ./tools/host/flake.lock);
  src = lock.nodes.%s.locked;
in import (fetchTarball {
  url = "https://github.com/${src.owner}/${src.repo}/archive/${src.rev}.tar.gz";
  sha256 = src.narHash;
})
""" % node,
    )


def _os_impl(ctx):
    mac = ctx.os.name == "mac os x"
    intel_mac = mac and ctx.os.arch in ("x86_64", "amd64")
    _package_set("nixpkgs", "deployment" if intel_mac else "nixpkgs")
    _package_set("deployment_sdk", "deployment")
    deployment = Label("@deployment_sdk//:deployment_sdk")
    locked_nix_package(
        name = "nix_sdk",
        repository = Label("@nixpkgs//:nixpkgs") if mac else deployment,
        nix_file = Label("//tools/host:sdk.nix"),
        build_file_content = _DARWIN_SDK_BUILD % SDK_EXEC_PATH if mac else _LINUX_SDK_BUILD,
    )
    locked_nix_package(
        name = "nix_arm64_sdk",
        repository = deployment,
        nix_file = Label("//tools/host:sdk.nix"),
        nixopts = ["--argstr", "targetSystem", "aarch64-linux"],
        build_file_content = _LINUX_SDK_BUILD,
    )
    locked_nix_package(
        name = "host_runtime",
        nix_file = Label("//tools/host:runtime.nix"),
        nix_file_deps = [str(Label("//tools/nativelink:server.py"))],
        build_file_content = 'package(default_visibility = ["//visibility:public"])\nfilegroup(name = "tools", srcs = glob(["bin/**", "etc/**"]) + ["runtime-root", "sandbox-policy.sha256"])\nexports_files(["runtime-root", "sandbox-policy.sha256"])\n',
    )
    return ctx.extension_metadata(reproducible = True)


os_inputs = module_extension(implementation = _os_impl, os_dependent = True)
