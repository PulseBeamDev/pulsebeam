"""Guard the supported workflow, CI gate, and formal proof membership."""

import argparse
import ast
from pathlib import Path
import re
import sys
from xml.etree import ElementTree


COMMANDS = re.compile(
    r"(?m)^\s*(?:\$\s*)?(?:(?:brew|rustup)\s+(?:install|toolchain|component)|"
    r"cargo\s+(?:build|run|test|nextest)|pnpm\s+(?:run|build|test))"
)


LINUX = {"platforms//os:linux"}
LINUX_X86 = LINUX | {"platforms//cpu:x86_64"}
FORMAL_OWNERS = {
    "//crates/pulsebeam:admission_credit_proof": LINUX_X86,
    "//crates/pulsebeam:admission_model": LINUX,
    "//crates/pulsebeam:admission_progress": LINUX,
    "//crates/pulsebeam:regional_floor_proof": LINUX_X86,
    "//crates/pulsebeam-runtime:migration_ownership_proof": LINUX_X86,
    "//crates/pulsebeam-transport:packet_sequence_proof": LINUX_X86,
    "//crates/pulsebeam:tlc_result_contract": LINUX,
    "//tools:kani_host_contract": LINUX_X86,
    "//tools:proof_receipt_contract": set(),
    "//tools:verus_host_contract": LINUX_X86,
}


def formal_membership(members):
    if not members:
        return ["//:formal expands to no tests"]
    failures = [f"//:formal is missing {label}" for label in sorted(FORMAL_OWNERS.keys() - members.keys())]
    for label in sorted(FORMAL_OWNERS.keys() & members.keys()):
        if members[label] != FORMAL_OWNERS[label]:
            failures.append(f"{label} has incorrect host constraints: {sorted(members[label])}")
    return failures


def check_formal_members(path):
    rules = ElementTree.parse(path).findall("./rule")
    members = {
        rule.attrib["name"]: {
            node.attrib["value"].lstrip("@")
            for node in rule.findall("./list[@name='target_compatible_with']/label")
        }
        for rule in rules
    }
    failures = formal_membership(members)
    if failures:
        return failures
    omitted = "//tools:kani_host_contract"
    controls = (
        (members.keys() - {omitted}, f"//:formal is missing {omitted}"),
        (set(), "//:formal expands to no tests"),
    )
    for kept, expected in controls:
        actual = formal_membership({label: members[label] for label in kept})
        if actual != [expected]:
            return [f"formal membership negative control did not reject: {expected}"]
    return []


GATE_NAME = "name: Run complete non-privileged gate"
# Require one unconditional shell success path, with the checker consuming the
# same invocation's BEP and writing the report before the step can pass.
GATE_STEP = r'''name: Run complete non-privileged gate
        env:
          SUITE: ${{ matrix.suite }}
        shell: bash
        run: |
          set -euo pipefail
          evidence=$(mktemp -d "$RUNNER_TEMP/qa-evidence.XXXXXX")
          read -r invocation < /proc/sys/kernel/random/uuid
          ./bazel test --config=nativelink "//:$SUITE" --keep_going --test_output=errors \
            --zip_undeclared_test_outputs --nobuild_event_json_file_path_conversion \
            --remote_download_regex='bazel-out/.*/testlogs/.*' \
            --invocation_id="$invocation" --build_metadata="QA_CANDIDATE=$GITHUB_SHA" \
            --build_event_json_file="$evidence/test.bep.jsonl"
          python3 -B tools/qa_evidence.py --suite "$SUITE" --bep "$evidence/test.bep.jsonl" \
            --candidate "$GITHUB_SHA" --invocation-id "$invocation" --report "$evidence/qa-evidence.json"'''


def ci_gate(text):
    job = re.search(r"(?m)^jobs:\n  test:\n    strategy:\n      fail-fast: false\n      matrix:\n        suite: \[test, interop\]\n    runs-on: ubuntu-24\.04\n    steps:\n((?: {6}[^\n]*\n?|\n)*)\Z", text)
    if not job:
        return "expected the complete NativeLink gate on the Linux x86_64 runner"
    steps = re.split(r"(?m)^ {6}- ", job[1])[1:]
    gate = [index for index, step in enumerate(steps) if step.startswith(GATE_NAME)]
    if len(gate) != 1 or steps[gate[0]].rstrip() != GATE_STEP or text.count("./bazel test ") != 1:
        return "expected an unconditional invocation per test suite followed by the mandatory QA evidence postcheck"
    expected_uploads = {"bazel-testlogs/**/test.outputs/outputs.zip",
                        "${{ runner.temp }}/qa-evidence.*/test.bep.jsonl",
                        "${{ runner.temp }}/qa-evidence.*/qa-evidence.json"}
    upload = [(index, step.splitlines()) for index, step in enumerate(steps) if "uses: actions/upload-artifact@" in step]
    if len(upload) != 1:
        return "expected one QA evidence upload"
    index, lines = upload[0]
    if index <= gate[0] or "        if: always()" not in lines or not expected_uploads <= {line.strip() for line in lines}:
        return "expected retention of the output archives, BEP, and checked QA evidence index"
    return None


def check_ci(path):
    text = path.read_text()
    if failure := ci_gate(text):
        return [f"{path}: {failure}"]
    gate_block = f"      - {GATE_STEP}\n"
    controls = {
        "missing interop": text.replace("[test, interop]", "[test]"),
        "premature evidence upload": text.replace(gate_block, "") + gate_block,
        "omitted postcheck": text.replace(GATE_STEP, GATE_STEP.rsplit("\n          python3", 1)[0]),
        "conditional postcheck": text.replace("          python3", "          false && python3"),
        "allowed gate failure": text.replace(GATE_NAME, GATE_NAME + "\n        continue-on-error: true"),
        "extra Bazel test": text.replace("          python3", "          ./bazel test //:fast\n          python3"),
        "omitted evidence artifact": text.replace("            ${{ runner.temp }}/qa-evidence.*/qa-evidence.json", ""),
    }
    return [f"{path}: CI accepted {control}" for control, changed in controls.items() if not ci_gate(changed)]


def check_go_sdk(module, go_mod):
    # rules_go prefers the toolchain directive over the language version.
    versions = dict(re.findall(r"(?m)^(go|toolchain)[ \t]+(?:go)?([0-9.]+)[ \t]*(?://.*)?$", go_mod.read_text()))
    version = versions.get("toolchain", versions.get("go"))
    calls = [node for node in ast.walk(ast.parse(module.read_text()))
             if isinstance(node, ast.Call) and ast.unparse(node.func) == "go_sdk.from_file"]
    if not version or len(calls) != 1:
        return ["expected one go_sdk.from_file with a version in server/go/go.mod"]
    options = {item.arg: ast.literal_eval(item.value) for item in calls[0].keywords}
    if options.get("go_mod") != "//server/go:go.mod":
        return ["Go SDK must follow server/go/go.mod"]
    archives = options.get("sdks", {})
    if set(archives) != {"linux_amd64", "linux_arm64", "darwin_amd64", "darwin_arm64"}:
        return ["expected pinned Go SDK archives for Linux and Darwin on amd64 and arm64"]
    failures = []
    for platform, (name, checksum) in archives.items():
        expected = f"go{version}.{platform.replace('_', '-')}.tar.gz"
        if name != expected or not re.fullmatch("[a-f0-9]{64}", checksum):
            failures.append(f"expected {expected} and its SHA-256 in {module}")
    return failures


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--formal-members", type=Path)
    parser.add_argument("--ci-workflow", type=Path)
    parser.add_argument("--go-sdk", nargs=2, type=Path)
    parser.add_argument("workflow_inputs", nargs="*")
    args = parser.parse_args()
    failures = []
    if args.formal_members:
        failures.extend(check_formal_members(args.formal_members))
    if args.go_sdk:
        failures.extend(check_go_sdk(*args.go_sdk))
    if args.ci_workflow:
        failures.extend(check_ci(args.ci_workflow))
    for name in " ".join(args.workflow_inputs).split():
        path = Path(name)
        text = path.read_text()
        for match in COMMANDS.finditer(text):
            line = text.count("\n", 0, match.start()) + 1
            failures.append(f"{path}:{line}: retired build/setup command: {match.group().strip()}")
        if ".github" in path.parts and path.suffix in {".yml", ".yaml"}:
            for line, content in enumerate(text.splitlines(), 1):
                step = re.match(r"""\s*(?:-\s*)?uses:\s*["']?([^\s"'#]+)""", content)
                if step and not step[1].startswith("./") and not re.fullmatch(r"[^@]+@[0-9a-f]{40}", step[1]):
                    failures.append(f"{path}:{line}: pin external action to a commit: {step[1]}")
    if failures:
        print("\n".join(failures), file=sys.stderr)
        return 1
    print("Workflow contract passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
