"""Stage only the distribution assets attested by the native install jobs."""

import argparse
import json
from pathlib import Path
import shutil

from archive_contract import verify_checksum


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

    for target in plan["targets"]:
        bundle = inputs / target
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
        receipt = read_json(proofs / target / "install-receipt.json")
        expected = {
            "target": target, "tag": plan["tag"], "version": plan["version"], "archive": archive,
            "archive_sha256": digest, "installer_sha256": installer_digest,
        }
        if any(receipt.get(key) != value for key, value in expected.items()):
            raise ValueError(f"staged archive or installer was not qualified for {target}")

    output.mkdir()
    for asset in files:
        shutil.copy2(asset, output / asset.name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("inputs", "proofs", "output"):
        parser.add_argument(f"--{name}", required=True, type=Path)
    parser.add_argument("--plan", required=True, type=json.loads)
    args = parser.parse_args()
    stage(args.inputs, args.proofs, args.plan, args.output)


if __name__ == "__main__":
    main()
