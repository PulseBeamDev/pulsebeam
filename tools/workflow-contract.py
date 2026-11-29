"""Guard the supported workflow and the root formal proof route."""

import argparse
from pathlib import Path
import re
import shlex
import sys
from xml.etree import ElementTree


COMMANDS = re.compile(
    r"(?m)^\s*(?:\$\s*)?(?:just\s+|(?:brew|rustup)\s+(?:install|toolchain|component)|"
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


def check_formal_route(members):
    if members:
        return [f"//:test omits formal owners: {', '.join(sorted(members))}"]
    return []


def check_ci(path):
    text = path.read_text()
    hosts = re.findall(r"(?m)^\s*runs-on:\s*(\S+)\s*$", text)
    commands = [shlex.split(command) for command in re.findall(r"(?m)^\s*run: (\./bazel test .+)$", text)]
    if hosts != ["ubuntu-24.04"] or not any(
            command[:4] == ["./bazel", "test", "--config=nativelink", "//:test"] for command in commands):
        return [f"{path}: expected the complete NativeLink gate on the Linux x86_64 runner"]
    return []


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--formal-members", type=Path)
    parser.add_argument("--unrouted-formal-members", type=Path)
    parser.add_argument("--ci-workflow", type=Path)
    parser.add_argument("workflow_inputs", nargs="*")
    args = parser.parse_args()
    failures = []
    if args.formal_members:
        failures.extend(check_formal_members(args.formal_members))
    if args.unrouted_formal_members:
        failures.extend(check_formal_route(args.unrouted_formal_members.read_text().split()))
        if not check_formal_route(FORMAL_OWNERS.keys()):
            failures.append("complete omission of the formal route was not rejected")
    if args.ci_workflow:
        failures.extend(check_ci(args.ci_workflow))
    for name in " ".join(args.workflow_inputs).split():
        path = Path(name)
        if path.name == "Justfile":
            failures.append(f"retired workflow file: {path}")
        text = path.read_text()
        for match in COMMANDS.finditer(text):
            line = text.count("\n", 0, match.start()) + 1
            failures.append(f"{path}:{line}: retired build/setup command: {match.group().strip()}")
        if "tool: just" in text:
            failures.append(f"{path}: retired CI tool setup")
    if failures:
        print("\n".join(failures), file=sys.stderr)
        return 1
    print("Workflow contract passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
