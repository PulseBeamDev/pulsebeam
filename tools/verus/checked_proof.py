"""Run and check a single dependency-light Verus source with the pinned tools."""

import argparse
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess

from proof_receipt import proof_identity, write_receipt
from proof_resources import measure


VERSION = "0.2026.11.22.1ce6a59"
COMMIT = "1ce6a59bd72713cf486a7660097fe5ac57519617"
TRIPLE = "x86_64-unknown-linux-gnu"


@dataclass(frozen=True)
class Claim:
    owner: str
    source_path: str
    function: str
    postcondition: str
    false_postcondition: str
    property_name: str
    domain: str
    trust: tuple[str, ...]
    qualify_host: bool = False
    spec_checks: tuple[str, ...] = ()
    exec_checks: tuple[str, ...] = ()
    proof_checks: tuple[str, ...] = ()
    function_mode: str = "exec"
    source_imports: tuple[str, ...] = ("vstd::prelude::*",)
    source_attributes: tuple[str, ...] = ()
    checked_arithmetic: tuple[str, ...] = ("checked_add",)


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


def audit_source(source, claim):
    attributes = re.findall(r"#\[[^\]]*\]", source)
    stripped = re.sub(r"#\[[^\]]*\]", "", source)
    require(set(attributes) <= set(claim.source_attributes) and not re.search(
        r"#|\b(?:cfg|cfg_attr|assume|assume_specification|admit|axiom|unsafe|extern|trait|mod)\b", stripped
    ), "the qualification source must not bypass proof or vary by cfg")
    macros = re.findall(r"\b(?!(?:if|while|match|return|break|yield)\b)(\w+)\s*!\s*[(\[{]", stripped)
    require(tuple(re.findall(r"\buse\s+([^;]+);", stripped)) == claim.source_imports
            and macros == ["verus"],
            "qualification source has an unaudited import or macro")
    if claim.function_mode == "exec" and not claim.exec_checks:
        declarations = re.sub(r"\bpub\s*\(\s*crate\s*\)", "pub", stripped)
        require(set(re.findall(r"\b(\w+)\s*\(", declarations)) == {claim.function, "Some", *claim.checked_arithmetic},
                "qualification arithmetic source has an unaudited call")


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


def check_result(result, source, log_dir, claim, *, false_line=None):
    errors = proof_errors(result)
    try:
        report = json.loads(result.stdout)
    except json.JSONDecodeError:
        raise EvidenceError("verifier did not emit a structured result") from None
    version = report["verus"]
    require(version["version"] == VERSION and version["commit"] == COMMIT
            and version["toolchain"].split()[0] == f"1.100.0-{TRIPLE}", "wrong Verus proof compiler")
    stats = report["verification-results"]
    require(stats.get("is-verifying-entire-crate") is True and stats.get("encountered-vir-error") is False,
            "not a complete crate proof")

    function = f"{source.stem}::{claim.function}"
    success = false_line is None
    modules = report["times-ms"]["smt"]["smt-run-module-times"]
    require(len(modules) == 1 and modules[0]["module"] == "", "missing or unexpected checked root module")
    actual = modules[0]["function-breakdown"]
    checked = {entry["function"]: entry for entry in actual}
    support = {f"{source.stem}::{name}": mode for names, mode in (
        (claim.spec_checks, "spec"), (claim.exec_checks, "exec"), (claim.proof_checks, "proof"),
    ) for name in names}
    require(len(checked) == len(actual) and set(checked) == support.keys() | {function}
            and checked[function]["mode:"] == claim.function_mode, "missing or unexpected checked business function")
    require(all(checked[name]["mode:"] == mode and checked[name]["success"] is True and checked[name]["rlimit"] > 0
                for name, mode in support.items()),
            "supporting proof checks did not succeed")
    require(checked[function]["success"] is success and checked[function]["rlimit"] > 0,
            "business function did not reach the expected SMT outcome")
    transcript = (log_dir / "root.smt2").read_text()
    _, marker, body = transcript.partition(f";; Function-Def {function}\n")
    body = body.split("\n;; Function-", 1)[0]
    require(marker and body.startswith(f";; {source}:") and ";; postcondition not satisfied\n" in body,
            "no SMT obligation linked to the expected source and postcondition")
    queries = sum(line.strip() == "(check-sat)" for line in body.splitlines())
    require(queries > 0, "no proof obligations reached SMT")
    # Whole-crate totals also include loop checks. The per-function breakdown
    # above is the exact coverage contract for named proof obligations.
    require(result.returncode == int(not success) and stats["success"] is success
            and stats["encountered-error"] is not success
            and type(stats["verified"]) is int and stats["verified"] >= len(support) + int(success)
            and stats["errors"] == int(not success),
            "wrong proof status and verified/error counts")
    if success:
        require(not errors, "the proof reported errors")
    else:
        require(len(errors) == 1 and errors[0]["message"] == "postcondition not satisfied"
                and any(span["is_primary"] and span["label"] == "failed this postcondition"
                        and Path(span["file_name"]).resolve() == source.resolve()
                        and span["line_start"] <= false_line <= span["line_end"]
                        and any(claim.false_postcondition in piece["text"] for piece in span["text"])
                        for span in errors[0]["spans"]),
                "negative control did not refute the exact postcondition")
    return {"smt_queries": queries, "resource_units": checked[function]["rlimit"],
            "elapsed_ms": report["times-ms"]["total"]}


def calibrate_result(result, source, log_dir, claim):
    report = json.loads(result.stdout)
    report["times-ms"]["smt"]["smt-run-module-times"][0]["function-breakdown"].clear()
    skipped = subprocess.CompletedProcess(result.args, 0, json.dumps(report), result.stderr)
    expect_rejection("skipped-function", "missing or unexpected checked business function",
                     lambda: check_result(skipped, source, log_dir, claim))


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


def run_claim(claim, *, fragments=(), compose=None):
    parser = argparse.ArgumentParser(description=__doc__)
    paths = ("driver", "version", "z3", "rustc", "loader", "patchelf", "source")
    if claim.qualify_host:
        paths += ("erased",)
    for name in paths:
        parser.add_argument(f"--{name}", type=lambda value: Path(value).absolute(), required=True)
    parser.add_argument("--fragment", type=lambda value: Path(value).absolute(), action="append", default=[])
    args = parser.parse_args()
    root = Path(os.environ["TEST_TMPDIR"]).absolute()
    receipt = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).absolute()
    require(len(args.fragment) == len(fragments), "wrong number of proof fragments")
    require(not fragments or compose is not None and not claim.qualify_host,
            "composed inputs require a recipe and cannot use host calibration")
    inputs = dict(zip((claim.source_path, *fragments), (args.source, *args.fragment), strict=True))
    originals = {name: path.read_bytes() for name, path in inputs.items()}
    proof_source = args.source
    if compose is not None:
        proof_source = root / "composed_proof.rs"
        proof_source.write_text(compose(*(raw.decode() for raw in originals.values())))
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

    source_bytes = proof_source.read_bytes()
    text = source_bytes.decode()
    audit_source(text, claim)
    require(text.count(claim.postcondition) == 1, "calibration proposition is missing or ambiguous")
    false_source = root / "false_postcondition.rs"
    false_text = text.replace(claim.postcondition, claim.false_postcondition)
    false_source.write_text(false_text)
    line = next(i for i, value in enumerate(false_text.splitlines(), 1) if claim.false_postcondition in value)
    verification_features = ("--no-cheating", "--rlimit", "10", "--crate-type=lib", "--edition=2024")
    proof_flags = [*verification_features, "--output-json", "--time", "--error-format=json",
                   "--sysroot", sysroot, "--log", "smt"]
    cost = {}
    for name, source, false_line in (("positive", proof_source, None), ("negative", false_source, line)):
        log_dir = receipt / name
        result = measure([driver, *proof_flags, "--log-dir", log_dir, source], name, cwd=root, env=proof_env)
        record(receipt, name, result)
        cost[name] = check_result(result, source, log_dir, claim, false_line=false_line)
        if name == "positive" and claim.qualify_host:
            calibrate_result(result, source, log_dir, claim)

    if claim.qualify_host:
        qualify_host(args, driver, proof_flags, root, receipt, env, proof_env, claim, source_bytes)
    require(source_bytes == proof_source.read_bytes()
            and all(path.read_bytes() == originals[name] for name, path in inputs.items()),
            "verified source changed during the proof")
    source_sha256 = hashlib.sha256(source_bytes).hexdigest()
    (receipt / "inputs.json").write_text(json.dumps({
        "function": claim.function, "calibrated_clause": claim.postcondition, "verus": installed,
        "edition": "2024", "rlimit": 10, "no_cheating": True,
        "sha256": source_sha256,
        "trusted_libraries": claim.trust, "cost": cost,
    }, indent=2) + "\n")
    identity = proof_identity(
        owner=claim.owner, engine="verus",
        sources={name: hashlib.sha256(raw).hexdigest() for name, raw in originals.items()},
        features=(*verification_features, TRIPLE),
        tools={"verus": VERSION, "commit": COMMIT, "rustc": f"1.100.0-{TRIPLE}", "solver": "Z3 4.16.0"},
        properties=(f"{claim.function}: {claim.property_name}",),
    )
    write_receipt(receipt, identity, domain=claim.domain, trust=claim.trust, cost=cost["positive"])


def qualify_host(args, driver, proof_flags, root, receipt, env, proof_env, claim, source_bytes):
    missing_solver = root / "qualification-missing-z3"
    broken = measure([driver, *proof_flags, "--log-dir", receipt / "solver-error", args.source],
                     "solver-error", cwd=root, env=proof_env | {"VERUS_Z3_PATH": str(missing_solver)})
    record(receipt, "solver-error", broken)
    expect_rejection("solver-error", "the pinned Verus solver could not start",
                     lambda: check_result(broken, args.source, receipt / "solver-error", claim))

    erased = measure([args.erased], "stable-erased", cwd=root, env=env)
    record(receipt, "stable-erased", erased)
    require(erased.returncode == 0, "the stable erased source failed its boundary cases")
    require(source_bytes == erased.stdout.encode() == args.source.read_bytes(),
            "stable erasure did not compile the exact verified source")
