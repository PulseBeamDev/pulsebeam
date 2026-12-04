"""Configure pinned LLVM and a declared SDK for the native host."""

load("@toolchains_llvm//toolchain:rules.bzl", "llvm_toolchain")
load(":os.bzl", "SDK_EXEC_PATH")


def _native_impl(ctx):
    arch = {"amd64": "x86_64", "x86_64": "x86_64", "aarch64": "aarch64", "arm64": "aarch64"}.get(ctx.os.arch)
    os = {"linux": "linux", "mac os x": "darwin"}.get(ctx.os.name)
    if not os or not arch:
        fail("Native builds require Linux or macOS on x86_64 or aarch64.")
    target = os + "-" + arch
    sysroot = {target: str(Label("@nix_sdk//:sysroot"))}
    if os == "linux" and arch == "x86_64":
        sysroot["linux-aarch64"] = str(Label("@nix_arm64_sdk//:sysroot"))
    for mod in ctx.modules:
        for tag in mod.tags.toolchain:
            if os == "linux":
                # Bridge the path-only linker API to a declared mold input.
                mold = ctx.read(Label("@nix_sdk//:mold-path")).strip()
                llvm_toolchain(
                    name = "llvm_toolchain",
                    llvm_version = tag.llvm_version,
                    exec_os = os,
                    sysroot = sysroot,
                    linker = {"": mold},
                    extra_linker_files = Label("@nix_sdk//:linker"),
                )
            else:
                # Unlike --sysroot alone, -isysroot takes precedence over an ambient SDKROOT.
                sdk_flags = {target: ["-isysroot", SDK_EXEC_PATH, "-mmacosx-version-min=13.0"]}
                # With no linker override, toolchains_llvm uses its bundled ld64.lld.
                llvm_toolchain(
                    name = "llvm_toolchain",
                    llvm_version = tag.darwin_llvm_version,
                    exec_os = os,
                    sysroot = sysroot,
                    extra_compile_flags = sdk_flags,
                    extra_link_flags = sdk_flags,
                    extra_enabled_features = [Label("@nix_sdk//:darwin_sdk")],
                )
    return ctx.extension_metadata(reproducible = True)


native = module_extension(
    implementation = _native_impl,
    os_dependent = True,
    arch_dependent = True,
    tag_classes = {"toolchain": tag_class(attrs = {
        "llvm_version": attr.string(mandatory = True),
        "darwin_llvm_version": attr.string(mandatory = True),
    })},
)
