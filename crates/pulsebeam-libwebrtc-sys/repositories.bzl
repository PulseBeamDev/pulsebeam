"""Pinned WebRTC acquisition. GN generation and compilation are build actions."""

load("@rules_nixpkgs_core//:nixpkgs.bzl", "nixpkgs_package")
load(":runtime_deps.bzl", "DESKTOP_RUNTIME_SHA256")

_WEBRTC = "7cfcf6dc8e6573d09d967d1641fc7bbcf65bd499"
_DEPOT_TOOLS = "ed9c87f6f12f6b87210e7025d4a36a5a72a2ccd4"
_LIBVPX = "fb0a26ad923b58c3663aaa9523992cf779b1563b"

def _run(ctx, args, cwd = "", env = {}):
    result = ctx.execute(args, working_directory = cwd, environment = env, timeout = 3600, quiet = False)
    if result.return_code:
        fail("WebRTC acquisition failed: %s\n%s\n%s" % (args, result.stdout[-4000:], result.stderr[-4000:]))

def _desktop_runtime(ctx):
    urls = {}
    for url in ctx.read("checkout/src/build/linux/sysroot_scripts/generated_package_lists/bullseye.amd64").splitlines():
        package = url.split("/")[-1].split("_")[0]
        if package in DESKTOP_RUNTIME_SHA256:
            if package in urls:
                fail("Duplicate desktop runtime package in pinned sysroot: " + package)
            urls[package] = url
    for package, sha256 in DESKTOP_RUNTIME_SHA256.items():
        if package not in urls:
            fail("Desktop runtime package missing from pinned sysroot: " + package)
        directory = "runtime_debs/" + package
        ctx.download_and_extract(url = urls[package], sha256 = sha256, output = directory, type = "deb")
        payloads = [path for path in ctx.path(directory).readdir() if path.basename.startswith("data.tar.")]
        if len(payloads) != 1:
            fail("Expected one Debian runtime payload for " + package)
        ctx.extract(payloads[0], output = "desktop_runtime")

def _upstream_impl(ctx):
    linux = ctx.os.name == "linux"
    mac = ctx.os.name == "mac os x"
    x64 = ctx.os.arch in ["amd64", "x86_64"]
    arm64 = ctx.os.arch in ["aarch64", "arm64"]
    if not ((linux or mac) and (x64 or arm64)):
        fail("WebRTC source builds require Linux or macOS on x86_64/ARM64.")
    git = ctx.which("git")
    python = ctx.which("python3")
    if not git or not python:
        fail("WebRTC acquisition requires git and python3 on PATH.")
    ctx.read(ctx.attr.source_manifest)
    source_manifest = ctx.path(ctx.attr.source_manifest)
    _run(ctx, [git, "init", "depot_tools"])
    _run(ctx, [git, "-C", "depot_tools", "fetch", "--depth=1", "https://chromium.googlesource.com/chromium/tools/depot_tools.git", _DEPOT_TOOLS])
    _run(ctx, [git, "-C", "depot_tools", "checkout", "--detach", "FETCH_HEAD"])
    custom_vars = {"checkout_instrumented_libraries": False, "generate_location_tags": False}
    if linux and arm64:
        # This revision's Chromium Clang package for Linux is x86_64-only.
        custom_vars["llvm_force_head_revision"] = True
    ctx.file("checkout/.gclient", "solutions = " + repr([{
        "name": "src",
        "url": "https://webrtc.googlesource.com/src",
        "deps_file": "DEPS",
        "managed": False,
        "custom_deps": {},
        "custom_vars": custom_vars,
        # This checkout builds GN libraries, not upstream tests or Python tools.
        "custom_hooks": [
            {"name": ""},
            {"name": "sysroot_x86"},
            {"name": "Generate component metadata for tests"},
            {"name": "vpython_common"},
        ],
    }]) + ("\ntarget_cpu = ['arm64']\n" if arm64 else "\n"))
    env = {
        "PATH": str(ctx.path("depot_tools")) + ":" + ctx.os.environ.get("PATH", ""),
        "DEPOT_TOOLS_UPDATE": "0",
        "GCLIENT_PY3": "1",
        "VPYTHON_VIRTUALENV_ROOT": str(ctx.path("vpython")),
    }
    gclient = str(ctx.path("depot_tools/gclient.py"))
    developer_dir = ""
    if mac:
        developer_dir = ctx.getenv("DEVELOPER_DIR", "")
        if not developer_dir:
            result = ctx.execute(["/usr/bin/xcode-select", "-p"])
            if result.return_code:
                fail("Select a full Xcode installation via DEVELOPER_DIR: " + result.stderr)
            developer_dir = result.stdout.strip()
        env["DEVELOPER_DIR"] = developer_dir
        sdk = ctx.execute(["/usr/bin/xcrun", "--sdk", "macosx", "--show-sdk-version"], environment = env)
        if sdk.return_code or sdk.stdout.strip() != "15.5":
            fail("The WebRTC Xcode SDK must match the Bazel macOS 15.5 SDK. Select Xcode 16.4 via DEVELOPER_DIR.")
        sdk = ctx.execute(["/usr/bin/xcrun", "--sdk", "macosx", "--show-sdk-build-version"], environment = env)
        if sdk.return_code:
            fail("Could not read macOS SDK build: " + sdk.stderr)
        sdk_version = sdk.stdout.strip()
    ctx.file("host.json", json.encode({"developer_dir": developer_dir, "sdk_build": sdk_version if mac else ""}))
    _run(ctx, [python, gclient, "sync", "--no-history", "--shallow", "--nohooks", "--revision", "src@" + _WEBRTC], str(ctx.path("checkout")), env)
    clang = "checkout/src/third_party/llvm-build/Release+Asserts"
    clang_version = "llvmorg-24-init-17044-gc3223914-1"
    if linux:
        if x64:
            ctx.download_and_extract(
                url = "https://commondatastorage.googleapis.com/chromium-browser-clang/Linux_x64/clang-" + clang_version + ".tar.xz",
                sha256 = "4312432fd57f94766b62264161ec4afabeaca066fc812cf038efa88c154ef4da",
                output = clang,
            )
            ctx.file(clang + "/cr_build_revision", clang_version + "\n")
        else:
            ctx.download_and_extract(
                url = "https://github.com/llvm/llvm-project/releases/download/llvmorg-23.1.7/LLVM-23.1.7-Linux-ARM64.tar.xz",
                sha256 = "66cef051e42dd9b131130495079886549a51c6c03766636a7ec3d505c04ff153",
                stripPrefix = "LLVM-23.1.7-Linux-ARM64",
                output = "checkout/src/third_party/pulsebeam-llvm",
            )
        # GN builds host tools with the exec sysroot and libraries with the target sysroot.
        # Hashes are from the pinned Chromium build dependency's sysroots.json.
        sysroots = {"arm64": "278c36fe3a785d7f89fbe3f46956899a3bd49fe665f68dc667d6f626a951fcd6"}
        if x64:
            sysroots["amd64"] = "f851add76bdae472fb6c94b4f920bc4a132d85ac607951391297f636af7e934e"
        for cpu, digest in sysroots.items():
            url = "https://commondatastorage.googleapis.com/chrome-linux-sysroot/" + digest
            sysroot = "checkout/src/build/linux/debian_bullseye_" + cpu + "-sysroot"
            ctx.download_and_extract(url = url, sha256 = digest, output = sysroot, type = "tar.xz")
            ctx.file(sysroot + "/.stamp", url)
    _run(ctx, [python, gclient, "runhooks"], str(ctx.path("checkout")), env)
    # Bootstrap virtualenvs contain absolute output-base paths and are not GN
    # inputs. Keeping them prevents Bazel from sharing the repository contents.
    ctx.delete("vpython")
    result = ctx.execute([git, "-C", "checkout/src/third_party/libvpx/source/libvpx", "rev-parse", "HEAD"])
    if result.return_code or result.stdout.strip() != _LIBVPX:
        fail("WebRTC DEPS libvpx pin differs from the qualified revision " + _LIBVPX)
    _run(ctx, [python, source_manifest, "checkout/src", "sources.sha256"])
    ctx.file("BUILD.bazel", '''package(default_visibility = ["//visibility:public"])
# The manifest identifies the immutable compiler checkout without a file glob.
exports_files(["sources.sha256", "host.json"])
filegroup(name = "clang++", srcs = ["checkout/src/third_party/llvm-build/Release+Asserts/bin/clang++"])
filegroup(name = "clang_tools", srcs = glob(["checkout/src/third_party/llvm-build/Release+Asserts/**"]))
''')
    if mac:
        # Xcode is an explicit runner input, not part of the cached source tree.
        return ctx.repo_metadata(reproducible = False)
    if arm64:
        return ctx.repo_metadata(reproducible = True)
    desktop = [
        "usr/lib/x86_64-linux-gnu/lib" + soname for soname in [
            "X11.so.6", "gio-2.0.so.0", "glib-2.0.so.0", "gobject-2.0.so.0",
            "Xcomposite.so.1", "Xdamage.so.1", "Xext.so.6", "Xfixes.so.3",
            "Xrandr.so.2", "Xrender.so.1", "Xtst.so.6", "gbm.so.1", "drm.so.2",
            "xcb.so.1", "gmodule-2.0.so.0", "mount.so.1", "ffi.so.7", "Xi.so.6",
            "wayland-server.so.0", "Xau.so.6", "Xdmcp.so.6", "blkid.so.1",
            "pcre2-8.so.0", "bsd.so.0", "md.so.0",
        ]
    ] + ["lib/x86_64-linux-gnu/lib" + soname for soname in ["z.so.1", "selinux.so.1", "pcre.so.3", "expat.so.1"]]
    # Chromium removes executable sections from its sysroot DSOs. Restore matching
    # runtime packages separately, leaving GN's compile sysroot unchanged.
    _desktop_runtime(ctx)
    # Rust derives RPATHs from the interface artifact: keep both aliases adjacent.
    _run(ctx, [python, "-c", "import os, sys; from pathlib import Path; Path('desktop_link').mkdir(); [os.symlink('../' + sys.argv[1] + '/' + lib, 'desktop_link/' + name) for lib in sys.argv[2:] for name in (Path(lib).name, Path(lib).name.split('.so')[0] + '.so')]", "desktop_runtime"] + desktop)
    build = ctx.read("BUILD.bazel")
    imports = []
    for i, library in enumerate(desktop):
        name = "desktop_" + str(i)
        runtime = "desktop_link/" + library.split("/")[-1]
        interface = runtime.split(".so")[0] + ".so"
        imports.append(":" + name)
        # Defer Rust linkage to the final arguments, after the scoped closure flags.
        build += '\ncc_import(name = "%s", interface_library = "%s", shared_library = "%s", alwayslink = True)\n' % (name, interface, runtime)
    # ELF RUNPATH is not transitive: retain the declared closure as direct dependencies.
    link_files = ["desktop_runtime/" + library for library in desktop]
    linkopts = ["-Wl,--push-state,--no-as-needed"] + ["$(location %s)" % library for library in link_files] + ["-Wl,--pop-state"]
    ctx.file("desktop_runtime.bzl", '''load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

def _desktop_runtime_files_impl(ctx):
    # cc_import exposes CcInfo only. Rust tests need its actual solib artifacts
    # in default runfiles, at the paths already embedded in their RUNPATH.
    files = depset([
        library.dynamic_library
        for dep in ctx.attr.deps
        for linker_input in dep[CcInfo].linking_context.linker_inputs.to_list()
        for library in linker_input.libraries
        if library.dynamic_library
    ])
    return [DefaultInfo(files = files, runfiles = ctx.runfiles(transitive_files = files))]

desktop_runtime_files = rule(
    implementation = _desktop_runtime_files_impl,
    attrs = {"deps": attr.label_list(providers = [CcInfo])},
)
''')
    build += '\ndesktop_runtime_files(name = "desktop_runtime_files", deps = %s)\n' % repr(imports)
    build += '\ncc_library(name = "desktop", deps = %s, data = [":desktop_runtime_files"], additional_linker_inputs = %s, linkopts = %s)\n' % (repr(imports), repr(link_files), repr(linkopts))
    ctx.file("BUILD.bazel", 'load("@rules_cc//cc:defs.bzl", "cc_import", "cc_library")\nload(":desktop_runtime.bzl", "desktop_runtime_files")\n' + build)
    return ctx.repo_metadata(reproducible = True)

_upstream = repository_rule(
    implementation = _upstream_impl,
    attrs = {
        "source_manifest": attr.label(default = Label("//crates/pulsebeam-libwebrtc-sys:source_manifest.py"), allow_single_file = True),
    },
)

def _webrtc_impl(ctx):
    _upstream(name = "webrtc_upstream")
    nixpkgs_package(
        name = "webrtc_host",
        nix_file = Label("//crates/pulsebeam-libwebrtc-sys:gn/host.nix"),
        repository = "@nixpkgs",
        build_file_content = 'package(default_visibility = ["//visibility:public"])\nfilegroup(name = "tools", srcs = glob(["bin/**"]) + ["host-bin"])\nexports_files(["bin/python3", "host-bin"])\n',
    )
    nixpkgs_package(
        name = "webrtc_test_tools",
        nix_file = Label("//crates/pulsebeam-libwebrtc-sys:gn/test-tools.nix"),
        repository = "@nixpkgs",
        build_file_content = 'package(default_visibility = ["//visibility:public"])\nfilegroup(name = "tools", srcs = glob(["bin/**"]))\nexports_files(["bin/openssl"])\n',
    )
    return ctx.extension_metadata(reproducible = True)

webrtc = module_extension(implementation = _webrtc_impl, os_dependent = True, arch_dependent = True)
