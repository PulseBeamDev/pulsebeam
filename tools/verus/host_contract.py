"""Qualify the separately pinned verifier and the stable build of one proof source."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess

from proof_receipt import proof_identity, write_receipt


VERSION = "0.2026.11.22.1ce6a59"
COMMIT = "1ce6a59bd72713cf486a7660097fe5ac57519617"
TRIPLE = "x86_64-unknown-linux-gnu"
PROPOSITION = "total as int == used as int + charge as int && total <= limit"
FALSE_PROPOSITION = PROPOSITION.replace("total <= limit", "total < limit")
FUNCTION = "bounded_add"
TRUSTED_LIBRARIES = ["pinned vstd prelude", "pinned core u64::checked_add specification"]


class EvidenceError(ValueError):
    pass


def run(command, root, env):
    result = subprocess.run(command, cwd=root, env=env, text=True, capture_output=True, timeout=60)
    return result


def record(root, name, result):
    (root / f"{name}.stdout").write_text(result.stdout)
    (root / f"{name}.stderr").write_text(result.stderr)
    print(f"{name}: exit {result.returncode}\n{result.stdout}{result.stderr}", end="")


def require(condition, message):
    if not condition:
        raise EvidenceError(message)


def audit_source(source):
    # This fixture needs no Rust attributes or conditional source. In particular,
    # neither verifier::external_body nor a proof-only cfg can hide a transition.
    require(not re.search(r"#|\b(?:cfg|cfg_attr|assume|admit|axiom|unsafe|extern|trait|impl|mod)\b", source),
            "the qualification source must not bypass proof or vary by cfg")
    # The audited surface is the Verus wrapper, Option constructors, and the
    # pinned core checked_add contract, not an inferred trust list from proof notes.
    require(re.findall(r"\buse\s+([^;]+);", source) == ["vstd::prelude::*"]
            and re.findall(r"\b(\w+)\s*!(?!=)", source) == ["verus"]
            and set(re.findall(r"\b(\w+)\s*\(", source)) == {FUNCTION, "checked_add", "Some"},
            "qualification source has an unaudited import, call or macro")


def proof_errors(result):
    stderr = re.sub(r"\x1b\[[0-9;]*m", "", result.stderr)
    if result.returncode == 128 and not result.stdout.strip() and (
        "error: could not execute z3 process (No such file or directory (os error 2))" in stderr.splitlines()
    ):
        raise EvidenceError("the pinned Verus solver could not start")
    try:
        diagnostics = [json.loads(line) for line in stderr.splitlines() if line.strip()]
    except json.JSONDecodeError:
        raise EvidenceError("verifier did not emit structured diagnostics") from None
    errors = [item for item in diagnostics if item.get("level") == "error"
              and item["message"] != "aborting due to 1 previous error"]
    return errors


def check_result(result, source, log_dir, *, false_line=None):
    errors = proof_errors(result)
    try:
        report = json.loads(result.stdout)
    except json.JSONDecodeError:
        raise EvidenceError("verifier did not emit a structured result") from None
    version = report["verus"]
    require(version["version"] == VERSION and version["commit"] == COMMIT
            and version["toolchain"].split()[0] == f"1.100.0-{TRIPLE}", "wrong Verus proof compiler")
    stats = report["verification-results"]
    require(stats["is-verifying-entire-crate"] is True and stats["encountered-vir-error"] is False,
            "not a complete crate proof")

    function = f"{source.stem}::{FUNCTION}"
    success = false_line is None
    modules = report["times-ms"]["smt"]["smt-run-module-times"]
    require(len(modules) == 1 and modules[0]["module"] == "", "missing or unexpected checked root module")
    checked = modules[0]["function-breakdown"]
    require(len(checked) == 1 and checked[0]["function"] == function and checked[0]["mode:"] == "exec",
            "missing or unexpected checked business function")
    require(checked[0]["success"] is success and checked[0]["rlimit"] > 0,
            "business function did not reach the expected SMT outcome")
    transcript = (log_dir / "root.smt2").read_text()
    _, marker, body = transcript.partition(f";; Function-Def {function}\n")
    body = body.split("\n;; Function-", 1)[0]
    require(marker and body.startswith(f";; {source}:") and ";; postcondition not satisfied\n" in body,
            "no SMT obligation linked to the expected source and postcondition")
    queries = sum(line.strip() == "(check-sat)" for line in body.splitlines())
    require(queries > 0, "no proof obligations reached SMT")
    require(result.returncode == int(not success) and stats["success"] is success
            and stats["encountered-error"] is not success
            and stats["verified"] == int(success) and stats["errors"] == int(not success),
            "wrong proof status and verified/error counts")
    if success:
        require(not errors, "the proof reported errors")
    else:
        require(len(errors) == 1 and errors[0]["message"] == "postcondition not satisfied"
                and any(span["is_primary"] and span["label"] == "failed this postcondition"
                        and Path(span["file_name"]).resolve() == source.resolve()
                        and span["line_start"] <= false_line <= span["line_end"]
                        and any(FALSE_PROPOSITION in piece["text"] for piece in span["text"])
                        for span in errors[0]["spans"]),
                "negative control did not refute the exact postcondition")
    return {"smt_queries": queries, "resource_units": checked[0]["rlimit"],
            "elapsed_ms": report["times-ms"]["total"]}


def calibrate_result(result, source, log_dir):
    report = json.loads(result.stdout)
    report["times-ms"]["smt"]["smt-run-module-times"][0]["function-breakdown"].clear()
    skipped = subprocess.CompletedProcess(result.args, 0, json.dumps(report), result.stderr)
    expect_rejection("skipped-function", "missing or unexpected checked business function",
                     lambda: check_result(skipped, source, log_dir))


def expect_rejection(name, reason, control):
    try:
        control()
    except EvidenceError as error:
        require(str(error) == reason, f"{name}: wrong rejection: {error}")
        print(f"{name}: rejected ({error})")
    else:
        raise EvidenceError(f"{name}: accepted invalid proof evidence")


def stage_executable(args, source, destination, root, env):
    shutil.copyfile(source, destination)
    destination.chmod(0o700)
    patch = run([args.patchelf, "--set-interpreter", args.loader, destination], root, env)
    require(patch.returncode == 0, f"could not stage {source.name}: {patch.stderr}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("driver", "version", "z3", "rustc", "loader", "patchelf", "source", "erased"):
        parser.add_argument(f"--{name}", type=lambda value: Path(value).absolute(), required=True)
    args = parser.parse_args()
    root = Path(os.environ["TEST_TMPDIR"]).absolute()
    receipt = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).absolute()
    # The driver is linked against the proof compiler; neither program may find
    # a sysroot, solver or driver library in the ambient Rust installation.
    sysroot = args.rustc.parent.parent
    std = sysroot / "lib" / "rustlib" / TRIPLE / "lib"
    require(any(std.glob("libstd-*.rlib")), "pinned target standard library is absent")
    driver = root / "rust_verify"
    solver = root / "z3"
    env = {"HOME": str(root), "LANG": "C", "RUST_BACKTRACE": "0"}
    # The driver re-execs itself for trait checking. Invoking ld-linux as the
    # executable would make current_exe() name the loader, not the driver.
    stage_executable(args, args.driver, driver, root, env)
    stage_executable(args, args.z3, solver, root, env)
    proof_env = env | {
        "LD_LIBRARY_PATH": f"{sysroot / 'lib'}:{args.loader.parent}",
        "VERUS_ROOT": str(args.version.parent), "VERUS_Z3_PATH": str(solver),
    }
    installed = json.loads(args.version.read_text())["verus"]
    require(installed["version"] == VERSION and installed["commit"] == COMMIT
            and installed["toolchain"].split()[0] == f"1.100.0-{TRIPLE}", "wrong verifier distribution")
    tool = run([solver, "--version"], root, proof_env)
    record(receipt, "solver-version", tool)
    require(tool.returncode == 0 and "Z3 version 4.16.0" in tool.stdout, "wrong or unusable solver")

    source_bytes = args.source.read_bytes()
    text = source_bytes.decode()
    audit_source(text)
    require(text.count(PROPOSITION) == 1, "qualification proposition is missing or ambiguous")
    false_source = root / "false_postcondition.rs"
    false_source.write_text(text.replace(PROPOSITION, FALSE_PROPOSITION))
    line = next(i for i, text in enumerate(false_source.read_text().splitlines(), 1) if FALSE_PROPOSITION in text)
    verification_features = ("--no-cheating", "--rlimit", "10", "--crate-type=lib", "--edition=2024")
    proof_flags = [*verification_features, "--output-json", "--time", "--error-format=json",
                   "--sysroot", sysroot, "--log", "smt"]
    cost = {}
    for name, source, false_line in (("positive", args.source, None), ("negative", false_source, line)):
        log_dir = receipt / name
        result = run([driver, *proof_flags, "--log-dir", log_dir, source], root, proof_env)
        record(receipt, name, result)
        cost[name] = check_result(result, source, log_dir, false_line=false_line)
        if name == "positive":
            calibrate_result(result, source, log_dir)

    missing_solver = root / "qualification-missing-z3"
    broken = run([driver, *proof_flags, "--log-dir", receipt / "solver-error", args.source], root,
                 proof_env | {"VERUS_Z3_PATH": str(missing_solver)})
    record(receipt, "solver-error", broken)
    expect_rejection("solver-error", "the pinned Verus solver could not start",
                     lambda: check_result(broken, args.source, receipt / "solver-error"))

    erased = run([args.erased], root, env)
    record(receipt, "stable-erased", erased)
    require(erased.returncode == 0, "the stable erased source failed its boundary cases")
    require(source_bytes == erased.stdout.encode() == args.source.read_bytes(),
            "stable erasure did not compile the exact verified source")
    source_sha256 = hashlib.sha256(source_bytes).hexdigest()
    (receipt / "inputs.json").write_text(json.dumps({
        "function": FUNCTION, "proposition": PROPOSITION, "verus": installed,
        "edition": "2024", "rlimit": 10, "no_cheating": True,
        "sha256": source_sha256,
        "trusted_libraries": TRUSTED_LIBRARIES, "cost": cost,
    }, indent=2) + "\n")
    identity = proof_identity(
        owner="//tools:verus_host_contract", engine="verus",
        sources={"tools/verus/host_proof.rs": source_sha256},
        features=(*verification_features, TRIPLE),
        tools={"verus": VERSION, "commit": COMMIT, "rustc": f"1.100.0-{TRIPLE}", "solver": "Z3 4.16.0"},
        properties=(f"{FUNCTION}: bounded sum postcondition",),
    )
    write_receipt(receipt, identity, domain="all u64 used, charge and limit inputs",
                  trust=TRUSTED_LIBRARIES, cost=cost["positive"])


if __name__ == "__main__":
    main()
