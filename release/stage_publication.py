"""Stage only the distribution assets attested by the native install jobs."""

import argparse
import json
from pathlib import Path
import shutil

from archive_contract import sha256, verify_checksum


INSTALLER = "pulsebeam-installer.sh"


def read_json(path):
    return json.loads(path.read_text())


def inventory(directory, names):
    if {path.name for path in directory.iterdir()} != set(names):
        raise ValueError(f"unexpected asset inventory in {directory}: expected {', '.join(names)}")
    files = [directory / name for name in names]
    if any(path.is_symlink() or not path.is_file() or not path.stat().st_size for path in files):
        raise ValueError(f"expected nonempty regular files in {directory}")
    return files


def stage(inputs, proofs, plan, output):
    global_dir = inputs / "global"
    files = inventory(global_dir, [INSTALLER, INSTALLER + ".sha256", "release-plan.json"])
    if read_json(global_dir / "release-plan.json") != plan:
        raise ValueError("staged release plan differs from the authorized plan")
    installer_digest = verify_checksum(global_dir / INSTALLER)

    for entry in plan["targets"]:
        target = entry["target"]
        bundle = inputs / f"release-{target}"
        stem = f"pulsebeam-{target}"
        archive = stem + ".tar.xz"
        files.extend(inventory(bundle, [archive, archive + ".sha256", stem + ".json"]))
        digest = verify_checksum(bundle / archive)
        metadata = {
            "package": "pulsebeam", "target": target, "tag": plan["tag"], "version": plan["version"],
            "artifacts": {archive: {"sha256": digest, "size": (bundle / archive).stat().st_size}},
        }
        if read_json(bundle / (stem + ".json")) != metadata:
            raise ValueError(f"staged metadata differs from the archive or plan for {target}")
        receipt = read_json(proofs / f"qa-release-proof-{target}" / "receipts/install_contract/install-receipt.json")
        expected = {
            "target": target, "tag": plan["tag"], "version": plan["version"], "archive": archive,
            "archive_sha256": digest, "installer_sha256": installer_digest,
        }
        if any(receipt.get(key) != value for key, value in expected.items()):
            raise ValueError(f"staged archive or installer was not qualified for {target}")

    output.mkdir()
    for asset in files:
        shutil.copy2(asset, output / asset.name)


def stage_cli(inputs, proofs, plan, output, config_path, tag):
    from cli_contract import BIN, PLATFORMS, WRAPPER, archives, cli_config

    config = cli_config(config_path)
    if (plan["name"] != "@pulsebeam/cli" or plan["tag"] != tag
            or tag != config["cli"]["tag-prefix"] + plan["version"] or plan["targets"] != config["targets"]):
        raise ValueError("CLI release identity or platform matrix differs from the authorized plan")

    github_assets, npm_assets = [], []
    wrapper_digest = None
    for target in PLATFORMS:
        native, github = archives(target)
        metadata_name = github.removesuffix(".tar.xz") + ".json"
        bundle = inputs / target
        wrapper, native_path, github_path, checksum, metadata = inventory(bundle, [
            WRAPPER, native, github, github + ".sha256", metadata_name,
        ])
        digest = verify_checksum(github_path)
        expected = {
            "package": BIN, "target": target, "tag": tag, "version": plan["version"],
            "artifacts": {github: {"sha256": digest, "size": github_path.stat().st_size}},
        }
        if read_json(metadata) != expected:
            raise ValueError(f"CLI archive metadata does not match {target} and {tag}")
        digests = {github: digest, native: sha256(native_path), WRAPPER: sha256(wrapper)}
        receipt = read_json(proofs / target / "cli-install-receipt.json")
        if receipt != {"target": target, "version": plan["version"], "tag": tag, "sha256": digests}:
            raise ValueError(f"CLI artifacts were not qualified for {target}")
        if wrapper_digest is None:
            npm_assets.append(wrapper)
            wrapper_digest = digests[WRAPPER]
        elif wrapper_digest != digests[WRAPPER]:
            raise ValueError(f"CLI wrapper differs across platforms ({target})")
        github_assets.extend([github_path, checksum])
        npm_assets.append(native_path)
    output.mkdir()
    for directory, files in [("github", github_assets), ("npm", npm_assets)]:
        destination = output / directory
        destination.mkdir()
        for asset in files:
            shutil.copy2(asset, destination / asset.name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("inputs", "proofs", "output"):
        parser.add_argument(f"--{name}", required=True, type=Path)
    parser.add_argument("--plan", required=True, type=json.loads)
    parser.add_argument("--cli-config", type=Path)
    parser.add_argument("--tag")
    args = parser.parse_args()
    if args.cli_config:
        stage_cli(args.inputs, args.proofs, args.plan, args.output, args.cli_config, args.tag)
    else:
        stage(args.inputs, args.proofs, args.plan, args.output)


if __name__ == "__main__":
    main()
