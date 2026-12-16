"""Provision matched Chromium tooling and pinned Firefox archives with Nixpkgs."""

load("//tools:os.bzl", "locked_nix_package")


def _browsers_impl(ctx):
    for package in ["chromium", "chromedriver"]:
        source = {"nix_file": Label("//tools/host:chromium.nix")} if package == "chromium" else {"attribute_path": package}
        locked_nix_package(
            name = "browser_" + package,
            # The Nix launchers address their runtime inputs in the store.
            build_file_content = '''package(default_visibility = ["//visibility:public"])
filegroup(name = "executable", srcs = [%s])
''' % repr("bin/" + package),
            **source
        )

    matrix = json.decode(ctx.read(Label("//tools:browser-matrix.json")))
    for artifact in matrix["platforms"]["linux-x86_64"]["artifacts"]:
        locked_nix_package(
            name = "browser_" + artifact["name"],
            nix_file = Label("//tools/host:browser.nix"),
            nixopts = [arg for key in ["name", "version", "url", "sha256", "archive"] for arg in ["--argstr", key, artifact[key]]],
            build_file_content = '''package(default_visibility = ["//visibility:public"])
filegroup(name = "files", srcs = glob(["**"]))
filegroup(name = "executable", srcs = [%s])
''' % repr(artifact["executable"]),
        )
    return ctx.extension_metadata(reproducible = True)


browsers = module_extension(implementation = _browsers_impl)
