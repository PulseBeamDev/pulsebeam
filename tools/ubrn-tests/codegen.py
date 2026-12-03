"""Exercise pinned UBRN with an offline, fixture-only Cargo metadata workspace."""

import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile


def workspace_in(temp, source):
    workspace = temp / "workspace"
    workspace.mkdir()
    shutil.copyfile(source / "Cargo.toml", workspace / "Cargo.toml")
    for directory in ("fixture", "imported", "defaults"):
        shutil.copytree(source / directory, workspace / directory)
    # Cargo metadata needs a target; this package supplies only literal UDL metadata.
    (workspace / "defaults/src/lib.rs").touch()
    return workspace


def main():
    parser = argparse.ArgumentParser()
    for name in ("generator", "cargo", "rustc", "source", "library"):
        parser.add_argument("--" + name, type=lambda value: Path(value).resolve(), required=True)
    parser.add_argument("--bindings", type=lambda value: Path(value).resolve())
    parser.add_argument("--abi-out", type=lambda value: Path(value).resolve())
    parser.add_argument("--negative", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="enum-codegen-") as tmp:
        temp = Path(tmp)
        workspace = workspace_in(temp, args.source)
        home = temp / "cargo-home"
        home.mkdir()
        env = os.environ | {
            "CARGO": str(args.cargo), "RUSTC": str(args.rustc), "CARGO_HOME": str(home),
            "CARGO_NET_OFFLINE": "true", "RUSTC_WRAPPER": "", "RUSTC_WORKSPACE_WRAPPER": "",
        }

        def generate(flavor, source, output, *, abi=None, reject=()):
            mode = ["--library"] if source == args.library else []
            platform = ["--lib-colocated"] if flavor == "napi" else ["--abi-dir", str(abi)]
            command = [
                str(args.generator), "generate", flavor, "bindings", *mode, *platform,
                "--no-format", "--ts-dir", str(output), str(source),
            ]
            if not reject:
                subprocess.run(command, cwd=workspace, env=env, check=True)
                return
            result = subprocess.run(command, cwd=workspace, env=env, capture_output=True, text=True)
            if result.returncode == 0 or not all(term in result.stderr for term in reject):
                raise AssertionError(
                    f"Expected generation to fail with {reject}, got exit {result.returncode}:\n"
                    f"{result.stdout}{result.stderr}"
                )

        config = workspace / "fixture/uniffi.toml"
        if args.negative:
            override_cases = (
                ('["NoSuchEnum"]', "NoSuchEnum"),
                ('["ImplicitId"]', "ImplicitId"),
                ('["ImplicitID", "ImplicitID"]', "ImplicitID"),
                ('["Payload"]', "Payload"),
                ('["FlatFault"]', "FlatFault"),
                ('["ImportedKind"]', "ImportedKind"),
            )
            # Verify the invocation itself before treating a failed generation as evidence.
            generate("napi", args.library, temp / "control")
            for name, origins in (
                ("collision", ("Collision", "FooBar", "Foo_Bar")),
                ("binding_collision", ("HttpID", "HttpId")),
            ):
                generate("napi", workspace / f"defaults/src/{name}.udl", temp / "bad",
                         reject=("enum_defaults", *origins))
            for entries, rust_name in override_cases:
                config.write_text('[bindings.typescript]\nflatEnumStyle = "kebab-case"\n'
                                  f'numericEnums = {entries}\n')
                generate("napi", args.library, temp / "bad", reject=("enum_fixture", rust_name))
            for switch, invalid in (("flatEnumStyle", '"pascalCase"'), ("numericEnums", '"ImplicitID"')):
                config.write_text(f'[bindings.typescript]\n{switch} = {invalid}\n')
                generate("napi", args.library, temp / "bad", reject=("enum_fixture", switch))
            return

        output = args.bindings
        imported_config = workspace / "imported/uniffi.toml"
        generate("napi", args.library, output / "napi")
        generate("wasm", args.library, output / "web", abi=args.abi_out)
        generate("napi", workspace / "defaults/src/enum_defaults.udl", output / "udl")
        defaults_api = (output / "udl/enum_defaults.ts").read_text()
        if not re.search(r"\bchoice\s*:\s*Choice\.DefaultVariant\b", defaults_api):
            raise AssertionError("Generated UDL default must reference the non-first declared case")
        config.write_text('[bindings.typescript]\nflatEnumStyle = "numeric"\n')
        imported_config.unlink()
        generate("napi", args.library, output / "legacy")
        for flavor in ("napi", "web"):
            shutil.copyfile(args.source / "types.ts", output / flavor / "types.ts")
        shutil.copyfile(args.source / "udl-types.ts", output / "udl/types.ts")


if __name__ == "__main__":
    main()
