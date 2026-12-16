"""Select build tools by execution host and SDKs by target."""

load("@bazel_tools//tools/build_defs/repo:http.bzl", "http_archive")
load("@toolchains_llvm//toolchain:rules.bzl", "llvm_toolchain")
load(":os.bzl", "SDK_EXEC_PATH")


def _cmake(tag, host, darwin):
    # The rules_foreign_cc binary catalogue stops at 4.0.7. Its custom
    # toolchain supplies the executable; Cargo actions also need the modules.
    platform = "macos-universal" if darwin else host
    archive = "cmake-" + tag.cmake_version + "-" + platform
    http_archive(
        name = "cmake",
        urls = ["https://github.com/Kitware/CMake/releases/download/v%s/%s.tar.gz" % (tag.cmake_version, archive)],
        sha256 = tag.cmake_sha256[platform],
        strip_prefix = archive + ("/CMake.app/Contents" if darwin else ""),
        build_file_content = """
exports_files(["bin/cmake"])
filegroup(
    name = "modules",
    srcs = glob(["share/cmake-*/Modules/**", "share/cmake-*/Templates/**"]),
    visibility = ["//visibility:public"],
)
""",
    )


def _native_impl(ctx):
    arch = {"amd64": "x86_64", "x86_64": "x86_64", "aarch64": "aarch64", "arm64": "aarch64"}.get(ctx.os.arch)
    os = {"linux": "linux", "mac os x": "darwin"}.get(ctx.os.name)
    if not os or not arch:
        fail("Native builds require Linux or macOS on x86_64 or aarch64.")
    host = os + "-" + arch
    sysroot = {host: str(Label("@nix_sdk//:sysroot"))}
    if host == "linux-x86_64":
        sysroot["linux-aarch64"] = str(Label("@nix_arm64_sdk//:sysroot"))
    for mod in ctx.modules:
        for tag in mod.tags.toolchain:
            _cmake(tag, host, os == "darwin")
            if os == "linux":
                options = {"linker": {"": "mold"}, "linker_version": tag.mold_version}
            else:
                # -isysroot takes precedence over an ambient SDKROOT.
                sdk_flags = {host: ["-isysroot", SDK_EXEC_PATH, "-mmacosx-version-min=13.0"]}
                options = {
                    "extra_compile_flags": sdk_flags,
                    "extra_link_flags": sdk_flags,
                    "extra_enabled_features": [Label("@nix_sdk//:darwin_sdk")],
                }
            llvm_toolchain(
                name = "llvm_toolchain",
                llvm_versions = tag.llvm_versions,
                extra_llvm_distributions = tag.extra_llvm_distributions,
                exec_os = os,
                sysroot = sysroot,
                **options
            )
    return ctx.extension_metadata(reproducible = True)


native = module_extension(
    implementation = _native_impl,
    os_dependent = True,
    arch_dependent = True,
    tag_classes = {"toolchain": tag_class(attrs = {
        "llvm_versions": attr.string_dict(mandatory = True),
        "extra_llvm_distributions": attr.string_dict(),
        "mold_version": attr.string(mandatory = True),
        "cmake_version": attr.string(mandatory = True),
        "cmake_sha256": attr.string_dict(mandatory = True),
    })},
)
