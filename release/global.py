"""Generate package-scoped release plans and the shell installer."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import tomllib


def main():
    parser = argparse.ArgumentParser()
    for name in ("manifest", "config", "template"):
        parser.add_argument("--" + name, required=True)
    destination = parser.add_mutually_exclusive_group()
    destination.add_argument("--out")
    destination.add_argument("--github-output", type=Path)
    parser.add_argument("--tag")
    args = parser.parse_args()
    package = tomllib.loads(Path(args.manifest).read_text())["package"]
    metadata = tomllib.loads(Path(args.config).read_text())
    config = metadata["distribution"]
    if package["name"] != config["name"]:
        parser.error("manifest does not name the server package")
    version = package["version"]
    if not re.fullmatch(r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?", version):
        parser.error("manifest has an invalid release version")
    tag = config["tag-prefix"] + version
    if args.tag and args.tag != tag:
        parser.error(f"tag {args.tag!r} does not match authoritative package version ({tag})")
    plan = {"version": version, "tag": tag, "prerelease": "-" in version.split("+", 1)[0], "targets": [row["target"] for row in metadata["targets"]]}
    if args.out:
        out = Path(args.out)
        out.mkdir(parents=True, exist_ok=True)
        installer = Path(args.template).read_text()
        targets = "|".join(plan["targets"])
        for key, value in {"VERSION": version, "TAG": tag, "REPOSITORY": config["repository"], "TARGETS": targets}.items():
            installer = installer.replace(f"@{key}@", value)
        path = out / f"{package['name']}-installer.sh"
        path.write_text(installer)
        path.chmod(0o755)
        (out / (path.name + ".sha256")).write_text(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n")
        (out / "release-plan.json").write_text(json.dumps(plan, indent=2) + "\n")
    elif args.github_output:
        with args.github_output.open("a") as output:
            print("plan=" + json.dumps(plan), file=output)
            print("matrix=" + json.dumps(metadata["targets"]), file=output)
    else:
        print(json.dumps(plan))


if __name__ == "__main__":
    main()
