"""Qualify Kani's standalone compiler and CBMC against a shipped Rust leaf."""

import argparse
from collections import Counter
from copy import deepcopy
from dataclasses import dataclass, replace
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess

from proof_receipt import proof_identity, write_receipt
from proof_resources import measure


HARNESS = "extend_across_wrap"
ASSERTION = "extension preserves consecutive coordinates"
COVER = "sequence wrap reached"
RUSTC = "rustc 1.100.0-nightly (8925ea358 2026-08-20)"
TRIPLE = "x86_64-unknown-linux-gnu"
DOMAIN = "all first u32 values followed by two consecutive wrapped coordinates"


class EvidenceError(ValueError):
    pass


def require(condition, message):
    if not condition:
        raise EvidenceError(message)


def run(command, cwd, env):
    return subprocess.run(command, cwd=cwd, env=env, text=True, capture_output=True, timeout=60)


def record(receipts, name, result):
    (receipts / f"{name}.stdout").write_text(result.stdout)
    (receipts / f"{name}.stderr").write_text(result.stderr)
    print(f"{name}: exit {result.returncode}\n{result.stdout}{result.stderr}", end="")


def install(args, root, env):
    archive = args.driver.parent.parent
    bin_dir = root / "bin"
    bin_dir.mkdir()
    # The release driver determines its mode and bundle root from the executable.
    for entry in ("lib", "library", "rust-toolchain-version", "rustc-version"):
        (root / entry).symlink_to(archive / entry)
    (root / "toolchain").symlink_to(args.rustc.parent.parent)

    tools = {name: archive / "bin" / name for name in (
        "kani-compiler", "cbmc", "goto-cc", "goto-instrument",
    )}
    # goto-cc invokes a GCC-compatible preprocessor for the bundled C models.
    tools.update(kani=args.driver, gcc=args.clang)
    for name, source in tools.items():
        binary = bin_dir / name
        shutil.copyfile(source, binary)
        binary.chmod(0o700)
        patched = run([args.patchelf, "--set-interpreter", args.loader, "--remove-rpath", binary], root, env)
        require(patched.returncode == 0, f"could not stage {source.name}: {patched.stderr}")
    return bin_dir


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


@dataclass(frozen=True)
class Binding:
    source: Path
    leaf: Path
    harness_sha256: str
    leaf_sha256: str
    extra_sources: tuple[tuple[Path, str], ...] = ()

    def matches(self):
        return all(sha256(path) == digest for path, digest in (
            (self.source, self.harness_sha256), (self.leaf, self.leaf_sha256), *self.extra_sources,
        ))


PROPERTY_COUNTS = {
    "Success": "passed", "Failure": "failed", "Unreachable": "unreachable",
    "Undetermined": "undetermined", "SolverError": "solver_error", "Satisfied": "satisfied",
    "Unsatisfiable": "unsatisfiable", "Covered": "covered", "Uncovered": "uncovered",
}
SAFETY_CATEGORIES = {
    "assertion", "arithmetic_overflow", "array_bounds", "pointer_dereference", "unreachable",
    "safety_check", "sanity_check", "reachability_check",
}


def internal_infeasible(check, binding):
    # CBMC's invalid-discriminant guard for the exhaustive Ordering match is
    # internal to extend; neither the harness assertion nor its cover is exempt.
    return (check["category"] == "unreachable" and check["description"] == "unreachable code"
            and check["function"] == "rtp_serial::extend" and check["location"]["file"] == str(binding.leaf))


def allocated_pointer_guard(check):
    # This Kani assertion rules out pointers to unallocated memory.
    return (check["category"] == "unsupported_construct"
            and check["function"] == "kani::mem::cbmc::same_allocation"
            and check["location"]["file"] == "library/kani/src/lib.rs"
            and check["description"] == "Kani does not support reasoning about pointer to unallocated memory")


def check_report(report, binding, harness_id, *, failure_type=None, proven_guard=None):
    negative = failure_type is not None

    def one_harness(records, detail):
        require(len(records) == 1 and records[0]["harness_id"] == harness_id, detail)
        return records[0]

    require(binding.matches(), "staged proof input does not match the declared domain input")
    metadata, tools = report["metadata"], report["tools"]
    require(metadata["version"] == "1.0" and metadata["target"] == TRIPLE
            and metadata["build_mode"] == "release", "wrong Kani report format, target or build mode")
    require(metadata["kani_version"] == tools["kani"] == "0.68.0" and tools["rustc"] == RUSTC
            and tools["cbmc"] == "6.11.0 (cbmc-6.11.0)", "wrong Kani, compiler or CBMC")
    verification = report["verification_results"]
    summary = verification["summary"]
    expected = {"total_harnesses": 1, "executed": 1, "successful": int(not negative), "failed": int(negative)}
    require(summary["status"] == "completed"
            and all(type(summary[key]) is int and summary[key] == value for key, value in expected.items()),
            "Kani did not complete exactly one harness with the expected outcome")

    project = report["project"]
    metadata = report["harness_metadata"]
    require(len(metadata) == 1 and metadata[0]["pretty_name"] == harness_id, "wrong declared harness")
    harness_meta = metadata[0]
    require(project["crate_name"] == [binding.source.stem]
            and project["output_dir"] == str(binding.source.parent)
            and harness_meta["crate_name"] == binding.source.stem
            and harness_meta["source"]["file"] == str(binding.source),
            "report does not identify the freshly staged proof")
    require(harness_meta["attributes"] == {"kind": "Proof", "should_panic": False}
            and harness_meta["is_automatically_generated"] is False, "wrong proof harness kind")
    error = one_harness(report["error_details"], "missing harness error disposition")
    require(error["has_errors"] is negative, "unexpected harness error disposition")
    if negative:
        require(error["error_type"] == failure_type and error["exit_status"] == "properties_failed",
                f"the negative control did not complete with {failure_type}: {error}")
    cbmc = one_harness(report["cbmc"], "missing CBMC result")
    require(cbmc["cbmc_metadata"]["version"] == "6.11.0"
            and cbmc["configuration"]["solver"] == "cadical", "wrong CBMC run configuration")

    harness = one_harness(verification["results"], "wrong executed harness")
    require(harness["status"] == ("Failure" if negative else "Success"), "wrong harness status")
    checks = harness["checks"]
    require(checks and len({check["id"] for check in checks}) == len(checks), "empty or duplicate Kani properties")
    counts = Counter(check["status"] for check in checks)
    require(counts.keys() <= PROPERTY_COUNTS.keys(), "unknown Kani property status")
    details = one_harness(report["property_details"], "missing property totals")["property_details"]
    expected_totals = {"total_properties": len(checks)} | {
        count: counts[status] for status, count in PROPERTY_COUNTS.items()
    }
    require(details == expected_totals, "property totals do not match the actual checks")

    unexpected = sorted({(check["category"], check["status"], check["function"]) for check in checks
                         if check["category"] not in SAFETY_CATEGORIES | {"cover", "unwind"}
                         and not (proven_guard is not None and check["status"] == "Success" and proven_guard(check))})
    require(not unexpected, f"unexpected or unsupported property category: {unexpected}")
    return checks, {"properties": len(checks), "elapsed_ms": summary["duration_ms"]}


def named_checks(checks, source, function, category, description):
    return [check for check in checks if check["category"] == category
            and check["description"] == description and check["function"] == function
            and check["location"]["file"] == str(source)]


def check_result(report, exit_status, binding, *, negative):
    checks, cost = check_report(report, binding, HARNESS,
                                failure_type="verification_failure" if negative else None)

    def named(category, description):
        return named_checks(checks, binding.source, HARNESS, category, description)

    assertion = named("assertion", json.dumps(ASSERTION))
    require(len(assertion) == 1, "missing or duplicate required wrap assertion")
    cover = named("cover", COVER)
    require(len(cover) == 1 and cover[0]["status"] == "Satisfied", "the required wrap cover was not reached")
    require(any(check["function"] == "rtp_serial::extend" and check["location"]["file"] == str(binding.leaf)
                for check in checks), "missing checks in the staged Rust leaf")
    unwinds = [check for check in checks if check["category"] == "unwind"]

    if negative:
        failures = [check for check in checks if check["status"] == "Failure"]
        require(exit_status == 1 and len(failures) == 1 and failures == unwinds
                and failures == named("unwind", "unwinding assertion loop 0"),
                "the reduced bound did not fail precisely at the qualification loop")
        return

    require(exit_status == 0 and assertion[0]["status"] == "Success", "required wrap assertion did not pass")
    # This finite loop is simplified away at the sufficient bound. The real
    # low-bound control above independently proves the unwind assertion was enabled.
    def resolved(check):
        if check["category"] == "cover":
            return check["status"] == "Satisfied"
        return check["status"] == "Success" or (
            check["status"] == "Unreachable" and internal_infeasible(check, binding)
        )

    require(all(resolved(check) for check in checks), "the successful harness reported an unresolved obligation")
    return cost


def calibrate(report, binding):
    wrong_cover = deepcopy(report)
    checks = wrong_cover["verification_results"]["results"][0]["checks"]
    cover = next(check for check in checks if check["category"] == "cover" and check["description"] == COVER)
    cover["status"] = "Unsatisfiable"
    totals = wrong_cover["property_details"][0]["property_details"]
    totals["satisfied"] -= 1
    totals["unsatisfiable"] += 1

    no_harness = deepcopy(report)
    no_harness["verification_results"]["summary"].update(total_harnesses=0, executed=0, successful=0)
    no_harness["verification_results"]["results"].clear()
    no_harness["harness_metadata"].clear()

    internal = deepcopy(report)
    checks = internal["verification_results"]["results"][0]["checks"]
    internal_guard = next(check for check in checks if internal_infeasible(check, binding))
    totals = internal["property_details"][0]["property_details"]
    if internal_guard["status"] == "Success":
        internal_guard["status"] = "Unreachable"
        totals["passed"] -= 1
        totals["unreachable"] += 1
    check_result(internal, 0, binding, negative=False)
    print("internal-infeasibility: accepted the audited compiler guard")
    internal_guard.update(category="unsupported_construct", status="Failure")
    totals["unreachable"] -= 1
    totals["failed"] += 1

    for name, changed, inputs, reason in (
        ("unreached-cover", wrong_cover, binding, "the required wrap cover was not reached"),
        ("unsupported-construct", internal, binding, "unexpected or unsupported property category"),
        ("no-selected-harness", no_harness, binding, "Kani did not complete exactly one harness"),
        ("stale-input", report, replace(binding, leaf_sha256="0" * 64), "staged proof input does not match"),
    ):
        # Keep the process exit code successful; the evidence itself must reject.
        try:
            check_result(changed, 0, inputs, negative=False)
        except EvidenceError as error:
            require(reason in str(error), f"{name}: wrong rejection: {error}")
            print(f"{name}: rejected ({error})")
        else:
            raise EvidenceError(f"{name}: accepted incomplete or stale evidence")


def add_tool_arguments(parser, *sources):
    for name in ("driver", "rustc", "clang", "loader", "patchelf", *sources):
        parser.add_argument(f"--{name}", type=lambda val: Path(val).absolute(), required=True)


def stage_toolchain(args, root, receipts):
    sysroot = args.rustc.parent.parent
    sdk = args.loader.parent.parent
    bundle = root / "kani"
    bundle.mkdir()
    env = {"HOME": str(root), "LANG": "C"}
    bin_dir = install(args, bundle, env)
    clang_headers = args.clang.parent.parent / "lib" / "clang" / "20" / "include"
    env |= {
        "PATH": str(bin_dir),
        "LD_LIBRARY_PATH": f"{sysroot / 'lib'}:{sdk / 'lib'}",
        "C_INCLUDE_PATH": f"{clang_headers}:{sdk / 'include'}",
        "RUSTFLAGS": "--edition=2024",
    }
    require((bundle / "rustc-version").read_text().strip() == RUSTC
            and (bundle / "rust-toolchain-version").read_text().strip() == f"nightly-2026-08-21-{TRIPLE}",
            "unexpected Kani bundle toolchain")
    rustc = run([args.loader, args.rustc, "--version"], root, env)
    record(receipts, "rustc-version", rustc)
    require(rustc.returncode == 0 and rustc.stdout.strip() == RUSTC, "wrong or unusable nightly compiler")
    return bin_dir, env


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    add_tool_arguments(parser, "harness", "leaf")
    args = parser.parse_args()
    root = Path(os.environ["TEST_TMPDIR"]).absolute()
    receipts = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).absolute()
    bin_dir, env = stage_toolchain(args, root, receipts)
    flags = ["--harness", HARNESS, "--exact", "-Z", "unstable-options"]
    harness_sha256, leaf_sha256 = sha256(args.harness), sha256(args.leaf)
    for name, bound in (("positive", 4), ("insufficient-unwind", 1)):
        cwd = root / name
        cwd.mkdir()
        source = cwd / args.harness.name
        shutil.copyfile(args.harness, source)
        leaf = cwd / "rtp_serial.rs"
        leaf.symlink_to(args.leaf)
        binding = Binding(source, leaf, harness_sha256, leaf_sha256)
        require(binding.matches(), f"{name}: could not stage the declared proof inputs")
        output = receipts / f"{name}.json"
        require(not output.exists(), f"{name}: refusing to reuse an existing report")
        result = measure(
            [bin_dir / "kani", source, *flags, "--unwind", str(bound), "--export-json", output],
            role=name, cwd=cwd, env=env,
        )
        record(receipts, name, result)
        require(output.is_file(), f"{name}: Kani did not export a verification result")
        report = json.loads(output.read_text())
        observed_cost = check_result(report, result.returncode, binding, negative=bound == 1)
        if name == "positive":
            cost = observed_cost
            proof_bound = bound
            calibrate(report, binding)

    (receipts / "inputs.json").write_text(json.dumps({
        "leaf": "crates/pulsebeam-core/src/rtp_serial.rs",
        "harness_sha256": harness_sha256,
        "leaf_sha256": leaf_sha256,
        "assertion": ASSERTION, "cover": COVER, "rustc": RUSTC, "target": TRIPLE,
        "flags": flags, "rustflags": env["RUSTFLAGS"], "unwind": {"positive": 4, "control": 1},
        "domain": DOMAIN,
    }, indent=2) + "\n")
    identity = proof_identity(
        owner="//tools:kani_host_contract", engine="kani",
        sources={"tools/kani/host_proof.rs": harness_sha256,
                 "crates/pulsebeam-core/src/rtp_serial.rs": leaf_sha256},
        features=(*flags, TRIPLE, env["RUSTFLAGS"], f"unwind={proof_bound}"),
        tools={"kani": "0.68.0", "cbmc": "6.11.0", "rustc": RUSTC, "solver": "cadical"},
        properties=(f"{HARNESS}: assertion: {ASSERTION}", f"{HARNESS}: cover: {COVER}"),
    )
    write_receipt(receipts, identity, domain=DOMAIN,
                  trust=("Kani compiler and CBMC machine model", "audited infeasible Ordering guard"), cost=cost)

