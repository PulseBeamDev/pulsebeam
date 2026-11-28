"""Import the locked OS-only SDK using maintained Nix repository rules."""

load("@rules_nixpkgs_core//:nixpkgs.bzl", "nixpkgs_local_repository", "nixpkgs_package")


def _os_impl(ctx):
    nixpkgs_local_repository(
        name = "nixpkgs",
        nix_flake_lock_file = Label("//tools/host:flake.lock"),
    )
    nixpkgs_package(
        name = "nix_sdk",
        nix_file = Label("//tools/host:sdk.nix"),
        repository = "@nixpkgs",
        build_file_content = """\
package(default_visibility = ["//visibility:public"])

# A single directory becomes a Clang module-map umbrella. The projected
# headers symlink outside it, so declare the headers as textual inputs.
filegroup(
    name = "sysroot",
    srcs = glob(["include/**", "lib/**", "usr/include/**", "usr/lib/**"]),
)

filegroup(name = "linker", srcs = ["bin/mold", "mold-path"])
exports_files(["mold-path"])
""",
    )
    nixpkgs_package(
        name = "host_runtime",
        nix_file = Label("//tools/host:runtime.nix"),
        nix_file_deps = [str(Label("//tools/nativelink:server.py"))],
        repository = "@nixpkgs",
        build_file_content = 'package(default_visibility = ["//visibility:public"])\nfilegroup(name = "tools", srcs = glob(["bin/**", "etc/**"]) + ["runtime-root", "sandbox-policy.sha256"])\nexports_files(["runtime-root", "sandbox-policy.sha256"])\n',
    )
    return ctx.extension_metadata(reproducible = True)


os_inputs = module_extension(implementation = _os_impl)
