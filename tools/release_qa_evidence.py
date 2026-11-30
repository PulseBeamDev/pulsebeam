"""Collect non-publishing native release evidence, or verify it from a local checkout."""

import argparse
import hashlib
import json
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tomllib
from uuid import UUID, uuid4

from proof_receipt import require
from qa_evidence import (SHA256, file_path, invocation_interval, one, read_events, same_keys, sha256,
                         test_runs, unique_object)


ARCHES = ("x86_64", "aarch64")
CONFIG = ("--config=local", "--config=release")
PORTABLE = ("install_contract", "elf_contract", "plan_contract")
X86 = ("regional_media_contract", "oci_artifact_contract")
OUTPUTS = {
    "install_contract": "test.outputs/install-receipt.json",
    "elf_contract": "test.log",
    "plan_contract": "test.log",
    "regional_media_contract": "test.outputs/regional-media-receipt.json",
    "oci_artifact_contract": "test.outputs/oci-artifact-receipt.json",
}
INDEX = "index.json"
CLOSURE = "release-deps.txt"
FRESH_OPTIONS = ("--cache_test_results=0", "--nozip_undeclared_test_outputs")
CLOSURE_EXPR = "deps(set(" + " ".join(f"//release:{owner}" for owner in PORTABLE) + "))"


def groups(arch):
    return {"portable": PORTABLE, "x86": X86} if arch == "x86_64" else {"portable": PORTABLE}


def artifact_name(arch):
    return f"acceptance-release-{arch}"


def bep_name(group):
    return f"release-{group}.bep.jsonl"


def receipt_path(owner):
    return f"receipts/{owner}/{Path(OUTPUTS[owner]).name}"


def git(workspace, *args):
    return subprocess.check_output(["git", *args], cwd=workspace, text=True).strip()


def candidate_identity(workspace, expected=None):
    require(git(workspace, "rev-parse", "--show-toplevel") == str(workspace), "expected the candidate checkout root")
    commit = git(workspace, "rev-parse", "--verify", "HEAD")
    require(expected is None or expected == commit, "checkout HEAD does not match the pinned candidate")
    require(not git(workspace, "status", "--porcelain", "--untracked-files=all"), "candidate checkout is dirty")
    return commit, git(workspace, "rev-parse", "--verify", "HEAD^{tree}")


def metadata(commit, tree, arch):
    return {"QA_CANDIDATE": commit, "QA_TREE": tree, "QA_NATIVE_OS": "Linux", "QA_NATIVE_ARCH": arch}


def load_json(path):
    return json.loads(path.read_bytes(), object_pairs_hook=unique_object)


def payload(events, event, field=None):
    return one(events[event], event)[field or event]


def test_evidence(path, owners, identity, invocation, bazel_version):
    events = read_events(path)
    started = payload(events, "started")
    require(str(UUID(invocation)) == invocation and started["uuid"] == invocation
            and started["command"] == "test" and started["buildToolVersion"] == bazel_version,
            "wrong native release Bazel invocation or version")
    runner_workspace = Path(started["workspaceDirectory"])
    require(runner_workspace.is_absolute() and ".." not in runner_workspace.parts
            and Path(started["workingDirectory"]) == runner_workspace,
            "native release invocation did not run at its checkout root")
    finished = payload(events, "buildFinished", "finished")
    require(finished["exitCode"]["name"] == "SUCCESS" and finished["overallSuccess"] is True,
            "native release test invocation did not succeed")
    require(payload(events, "buildMetadata")["metadata"] == identity, "wrong native release BEP identity")
    revision = identity["QA_CANDIDATE"]
    status = unique_object((item["key"], item.get("value")) for item in payload(events, "workspaceStatus")["item"])
    require(status.get("STABLE_SIM_REVISION") == revision and status.get("STABLE_SIM_DIRTY") == "false"
            and status.get("STABLE_SIM_FINGERPRINT") == hashlib.sha256((revision + "\0").encode()).hexdigest(),
            "Bazel did not test the clean pinned release candidate")
    options = payload(events, "optionsParsed")
    flags = options["explicitCmdLine"]
    bep_flag = one([flag for flag in flags if flag.startswith("--build_event_json_file=")], "BEP file option")
    require(Path(bep_flag.split("=", 1)[1]).name == path.name, "wrong release BEP filename")
    expected_flags = [*CONFIG, *FRESH_OPTIONS, f"--invocation_id={invocation}", bep_flag,
                      *(f"--build_metadata={key}={value}" for key, value in identity.items())]
    require(sorted(flags) == sorted(expected_flags) and not options.get("invocationPolicy"),
            "unexpected native release invocation options")
    effective = options["cmdLine"]
    for prefix, values in (("--config=", CONFIG), ("--cache_test_results=", FRESH_OPTIONS[:1]),
                           ("--compilation_mode=", ("--compilation_mode=opt",)),
                           ("--remote_executor=", ("--remote_executor=",)),
                           ("--remote_cache=", ("--remote_cache=",)),
                           ("--workspace_status_command=", ("--workspace_status_command=tools/simulation-status.sh",))):
        require(tuple(flag for flag in effective if flag.startswith(prefix)) == values,
                f"wrong effective native release option: {prefix}")

    labels = [f"//release:{owner}" for owner in owners]
    selection = one(events["pattern"], "release test selection")
    announced = [child["targetConfigured"]["label"] for child in selection["children"] if "targetConfigured" in child]
    require(selection["id"]["pattern"]["pattern"] == labels and sorted(announced) == sorted(labels)
            and not selection["expanded"].get("testSuiteExpansions"), "wrong native release test selection")
    configs = {event["id"]["configuration"]["id"]: event["configuration"] for event in events["configuration"]}
    require(all(event["testResult"].get("executionInfo", {}).get("strategy")
                in {"linux-sandbox", "processwrapper-sandbox", "local", "standalone"} for event in events["testResult"]),
            "native release requires local execution strategy evidence")
    files, entries = {}, []
    for entry, outputs in test_runs(events, labels, *invocation_interval(started, finished), fresh_local=True):
        owner = entry["label"].split(":", 1)[1]
        config = configs[entry["configuration"]]["makeVariable"]
        arch = identity["QA_NATIVE_ARCH"]
        cpus = (arch, "arm64") if arch == "aarch64" else (arch,)
        require(config["TARGET_CPU"] in cpus and config["COMPILATION_MODE"] == "opt",
                f"{owner}: wrong target architecture or release mode")
        bindir = re.fullmatch(r"bazel-out/([\w.-]+-opt)/bin", config["BINDIR"])
        require(bindir is not None, f"{owner}: invalid release output directory")
        log_dir = runner_workspace / ".bazel/output/execroot/_main/bazel-out" / bindir[1] / "testlogs/release" / owner
        output = OUTPUTS[owner]
        for name in {"test.log", output}:
            require(name in outputs and file_path(outputs[name]) == log_dir / name,
                    f"{owner}: missing or substituted BEP output {name}")
        files[receipt_path(owner)] = log_dir / output
        entries.append(entry)
    return runner_workspace, files, entries


def inventory(owners_by_group, arch):
    return ({bep_name(group) for group in owners_by_group}
            | {receipt_path(owner) for owners in owners_by_group.values() for owner in owners}
            | ({CLOSURE} if arch == "aarch64" else set()))


def validate_closure(path):
    labels = set()
    for line in path.read_text().splitlines():
        match = re.fullmatch(r"(\S+) \((?:[0-9a-f]+|null)\)", line)
        require(match is not None and "//" in match[1], "malformed ARM configured closure")
        label = match[1][match[1].index("//"):]
        require(not re.match(r"//(?:agents/pulsebeam-agent-native|crates/pulsebeam-libwebrtc-sys)(?:/|:)", label),
                f"native client SDK or libwebrtc in ARM release closure: {label}")
        labels.add(label)
    roots = {f"//release:{owner}" for owner in PORTABLE} | {"//crates/pulsebeam:server", "//release:local"}
    require(roots <= labels, "ARM configured closure missing portable release roots or payload")


def digests(receipt, fields, prefix=""):
    for field in fields:
        value = receipt[field]
        require(isinstance(value, str) and value.startswith(prefix) and SHA256.fullmatch(value[len(prefix):]),
                f"invalid release digest: {field}")


def check_receipts(directory, arch, workspace):
    version = tomllib.loads((workspace / "crates/pulsebeam/Cargo.toml").read_text())["package"]["version"]
    distribution = tomllib.loads((workspace / "release/distribution.toml").read_text())["distribution"]
    target = f"{arch}-unknown-linux-gnu"
    install = load_json(directory / receipt_path("install_contract"))
    require(target in distribution["targets"] and install["target"] == target and install["version"] == version
            and install["tag"] == distribution["tag-prefix"] + version
            and install["archive"] == f"pulsebeam-{target}.tar.xz", "install receipt is not for this release target/version")
    digests(install, ("archive_sha256", "installer_sha256", "binary_sha256", "installed_sha256", "upgrade_sha256"))
    require(install["binary_sha256"] == install["installed_sha256"] != install["upgrade_sha256"],
            "install receipt does not identify the installed release binary and replacement")
    require(set(install["controls"]) >= {"live-production-listeners", "public-metrics-refused", "path-installed",
                                        "path-opt-out", "replacement-atomic", "bad-checksum-refused"},
            "install receipt missing required installer controls")
    elf = (directory / receipt_path("elf_contract")).read_text()
    require(f"pulsebeam {version}" in elf.splitlines()
            and "Mold linkage, GNU runtime baseline and provisioning-independent ELF metadata passed." in elf.splitlines(),
            "ELF test log lacks native release qualification")
    plan = (directory / receipt_path("plan_contract")).read_text()
    require(re.search(r"^Ran [1-9][0-9]* tests? in .+\n\nOK\s*$", plan, re.M), "plan test log lacks passing tests")
    if arch == "aarch64":
        validate_closure(directory / CLOSURE)
    else:
        regional = load_json(directory / receipt_path("regional_media_contract"))
        require(regional["regional_media"] == "passed" and all(regional[key] == install[key]
                for key in ("target", "archive_sha256", "binary_sha256")),
                "regional receipt is not for the passing installed x86 archive and binary")
        oci = load_json(directory / receipt_path("oci_artifact_contract"))
        digests(oci, ("base_manifest", "image_manifest", "config", "application_layer"), "sha256:")
        require(oci["platform"] == "linux/amd64" and oci["binary_sha256"] == install["binary_sha256"]
                and oci["base_manifest"] != oci["image_manifest"] and set(oci["controls"]) >= {
                    "configured-nonroot-entrypoint", "root-user-refused", "bad-blob-size-refused"},
                "OCI receipt is not for the passing installed x86 release binary")
    return install


def check_job(directory, arch, workspace, commit, tree):
    require(directory.is_dir() and not directory.is_symlink(), f"missing native {arch} artifact directory")
    owners_by_group = groups(arch)
    expected = inventory(owners_by_group, arch)
    found = set()
    for path in directory.rglob("*"):
        require(not path.is_symlink() and (path.is_dir() or path.is_file()), f"invalid release artifact: {path}")
        if path.is_file():
            found.add(path.relative_to(directory).as_posix())
    same_keys(expected | {INDEX}, found, f"native {arch} artifact inventory")
    index = load_json(directory / INDEX)
    identity = metadata(commit, tree, arch)
    require(type(index["schema"]) is int and index["schema"] == 1 and index["identity"] == identity,
            f"wrong native {arch} artifact identity")
    same_keys(expected, index["sha256"], f"native {arch} artifact digests")
    for name in expected:
        require(index["sha256"][name] == sha256(directory / name), f"changed release artifact: {name}")
    invocations = index["invocations"]
    same_keys(owners_by_group, invocations, f"native {arch} invocations")
    tests, runner_roots = [], set()
    for group, owners in owners_by_group.items():
        runner, _, entries = test_evidence(directory / bep_name(group), owners, identity, invocations[group],
                                           (workspace / ".bazelversion").read_text().strip())
        runner_roots.add(runner)
        tests.extend(entries)
    require(len(runner_roots) == 1, f"native {arch} BEPs used different runner checkouts")
    return tests, check_receipts(directory, arch, workspace), list(invocations.values())


def check_release(artifacts, workspace):
    """Check both retained jobs against HEAD of the clean, independently pinned checkout."""
    workspace = workspace.resolve()
    commit, tree = candidate_identity(workspace)
    require(artifacts.is_dir(), "missing native release artifact root")
    same_keys({artifact_name(arch) for arch in ARCHES}, {path.name for path in artifacts.iterdir()},
              "native release jobs")
    report = {"schema": 1, "stage": "native-release", "candidate": commit, "tree": tree, "tests": [], "jobs": {}}
    installs, invocation_ids = [], []
    for arch in ARCHES:
        tests, install, ids = check_job(artifacts / artifact_name(arch), arch, workspace, commit, tree)
        report["jobs"][arch] = {"invocations": ids, "archive_sha256": install["archive_sha256"],
                                "binary_sha256": install["binary_sha256"], "installer_sha256": install["installer_sha256"]}
        report["tests"].extend(entry | {"architecture": arch} for entry in tests)
        installs.append(install)
        invocation_ids.extend(ids)
    x86, arm = installs
    require(len(set(invocation_ids)) == len(invocation_ids), "native release invocations were reused")
    require(x86["installer_sha256"] == arm["installer_sha256"]
            and all(x86[key] != arm[key] for key in ("archive_sha256", "binary_sha256")),
            "incompatible x86 and ARM release artifacts")
    return report


def collect(directory, workspace, candidate, arch):
    """Run existing release owners on their native GitHub runner and retain exact outputs."""
    require(platform.system() == "Linux" and platform.machine() == arch, f"expected a native Linux {arch} runner")
    commit, tree = candidate_identity(workspace, candidate)
    identity = metadata(commit, tree, arch)
    directory.mkdir()
    bazel = ["./bazel", "--nosystem_rc", "--nohome_rc"]
    bazel_version = (workspace / ".bazelversion").read_text().strip()
    invocations = {}
    owners_by_group = groups(arch)
    for group, owners in owners_by_group.items():
        invocation = invocations[group] = str(uuid4())
        bep = directory / bep_name(group)
        # The launcher already injects --config=local for ARM test commands, but not cquery.
        config = CONFIG if arch == "x86_64" else CONFIG[1:]
        subprocess.run([*bazel, "test", *config, *FRESH_OPTIONS, f"--invocation_id={invocation}",
                        f"--build_event_json_file={bep}",
                        *(f"--build_metadata={key}={value}" for key, value in identity.items()),
                        *(f"//release:{owner}" for owner in owners)], cwd=workspace, check=True)
        runner, files, _ = test_evidence(bep, owners, identity, invocation, bazel_version)
        require(runner == workspace, "release BEP names another checkout")
        for name, source in files.items():
            require(source.is_file() and not source.is_symlink(), f"missing actual release output: {source}")
            destination = directory / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, destination)
    if arch == "aarch64":
        with (directory / CLOSURE).open("x") as stream:
            subprocess.run([*bazel, "cquery", *CONFIG, CLOSURE_EXPR, "--output=label"], cwd=workspace,
                           stdout=stream, check=True)
    require(candidate_identity(workspace, candidate) == (commit, tree), "release checkout changed during capture")
    files = inventory(owners_by_group, arch)
    with (directory / INDEX).open("x") as stream:
        json.dump({"schema": 1, "identity": identity, "invocations": invocations,
                   "sha256": {name: sha256(directory / name) for name in files}}, stream, sort_keys=True, indent=2)
        stream.write("\n")
    check_job(directory, arch, workspace, commit, tree)


def main():
    parser = argparse.ArgumentParser(description="Collect one native release job's retained evidence.")
    parser.add_argument("--artifacts", type=Path, required=True)
    parser.add_argument("--candidate", required=True)
    parser.add_argument("--architecture", choices=ARCHES, required=True)
    args = parser.parse_args()
    try:
        collect(args.artifacts.resolve(), Path.cwd().resolve(), args.candidate, args.architecture)
    except (KeyError, OSError, RuntimeError, TypeError, ValueError, subprocess.CalledProcessError) as error:
        print(f"Native release evidence rejected: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
