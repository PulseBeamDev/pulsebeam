"""Offline cost_close bundle, scope, and report schema v1.

The operator supplies a separately reviewed scope, never an index inside the
measurement bundle. It pins the candidate, baseline provenance, host, jobs,
selection/expanded owners, coverage projections and formal proof processes.
The checker validates retained observations, not the honesty of the collector.
"""

from dataclasses import dataclass, field
from decimal import Decimal
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import resource
import statistics
import subprocess
import time
from uuid import UUID
from xml.etree import ElementTree
from zipfile import ZipFile

# Dispatch imports this module lazily. Use the same validators when dispatch is __main__.
from qa_evidence import (
    ZIP_OUTPUT, configured_id, file_path, invocation_interval, one, read_events, read_member, require,
    require_archive_members, require_unfiltered, same_keys, sha256, suite_selection, test_runs, unique_object,
)

SCHEMA = 1
SCOPE_ENV = "PB_QA_COST_SCOPE"
PHASES = ("warm", "cold", "cache_hit", "invalidation")
SIDES = ("baseline", "candidate")
LOCAL_STRATEGIES = {"linux-sandbox", "processwrapper-sandbox", "local", "standalone"}
MAX_PROOF_KIB = 4 * 1024 * 1024
PROOF_PREFIX = "proof-resources/"
PROOF_FIELDS = {"start_ms", "finish_ms", "elapsed_us", "peak_rss_kib", "exit_status"}
RUST_EDIT_OPTION = "@@rules_rust+//rust/settings:per_crate_rustc_flag"
RUST_EDIT_FLAG = "-Cdebuginfo=limited"
COMMIT = re.compile(r"[0-9a-f]{40}")
ID = re.compile(r"[A-Za-z0-9_.-]+")
LABEL = re.compile(r"//[\w./+-]*:[\w./+-]+")
SHA = re.compile(r"[0-9a-f]{64}")
TIME = re.compile(rb"elapsed_seconds=([0-9]+(?:\.[0-9]{1,3})?)\npeak_rss_kib=([0-9]+)\nexit_status=0\n")
VERBOSE_TIME = {
    "elapsed": rb"^\s*Elapsed \(wall clock\) time \(h:mm:ss or m:ss\): ([0-9:.]+)$",
    "rss": rb"^\s*Maximum resident set size \(kbytes\): ([0-9]+)$",
    "exit": rb"^\s*Exit status: ([0-9]+)$",
}


def load(path):
    return json.loads(path.read_bytes(), object_pairs_hook=unique_object)


def integer(value, name, minimum=1):
    require(type(value) is int and value >= minimum, f"invalid {name}")
    return value


def bep_millis(value, name, minimum=1):
    # BEP's 64-bit integers can be encoded as decimal JSON strings.
    if isinstance(value, str) and re.fullmatch(r"[0-9]+", value):
        value = int(value)
    return integer(value, name, minimum)


def nonempty(value, name):
    require(isinstance(value, str) and bool(value.strip()), f"missing {name}")
    return value


def absolute(value, name):
    path = Path(value)
    require(path.is_absolute() and ".." not in path.parts, f"invalid absolute {name}: {value}")
    return path


def relative(value, name):
    path = Path(value)
    require(path.parts and not path.is_absolute() and ".." not in path.parts and path.as_posix() == value,
            f"invalid relative {name}: {value}")
    return path


def git(workspace, *args):
    return subprocess.check_output(["git", *args], cwd=workspace, text=True,
                                   env={**os.environ, "GIT_NO_LAZY_FETCH": "1"}).strip()


def checkout(workspace, candidate):
    require(git(workspace, "rev-parse", "--show-toplevel") == str(workspace), "expected the candidate checkout root")
    require(git(workspace, "rev-parse", "--verify", "HEAD") == candidate, "checkout HEAD differs from pinned candidate")
    require(not git(workspace, "status", "--porcelain", "--untracked-files=all"), "candidate checkout is dirty")


def validate_scope(scope):
    require(type(scope["schema"]) is int and scope["schema"] == SCHEMA, "unsupported cost scope schema")
    require(COMMIT.fullmatch(scope["candidate"]), "invalid pinned candidate commit")
    host = scope["host"]
    require(host["os"] == "Linux" and host["arch"] == "x86_64", "cost scope requires Linux x86_64")
    for key in ("id", "cpu", "kernel"):
        nonempty(host[key], f"host {key}")
    cpus = integer(host["logical_cpus"], "logical CPUs")
    integer(host["memory_bytes"], "host memory")
    integer(scope["jobs"], "jobs")
    require(integer(scope["test_jobs"], "test jobs") <= scope["jobs"] <= cpus, "jobs exceed fixed host parallelism")
    nonempty(scope["bazel_version"], "Bazel version")
    workloads = scope["workloads"]
    require("edit_to_fast" in workloads and "formal" in workloads, "scope must pin edit_to_fast and formal workloads")
    for name, workload in workloads.items():
        require(ID.fullmatch(name), f"invalid workload ID: {name}")
        same_keys(SIDES, workload, f"{name} scope sides")
        for side, spec in workload.items():
            if name != "edit_to_fast" and side == "baseline" and "not_present" in spec:
                same_keys({"not_present"}, spec, f"{name} absent baseline scope")
                nonempty(spec["not_present"], "reason the baseline has no matching obligation")
                continue
            owners = spec["owners"]
            require(isinstance(owners, list) and owners and len(set(owners)) == len(owners)
                    and all(LABEL.fullmatch(owner) for owner in owners), f"{name}/{side}: invalid owner roster")
            selection = spec["selection"]
            require(isinstance(selection, list) and selection and len(set(selection)) == len(selection)
                    and all(LABEL.fullmatch(label) for label in selection) and type(spec["suite"]) is bool
                    and (len(selection) == 1 if spec["suite"] else set(selection) == set(owners)),
                    f"{name}/{side}: invalid Bazel selection")
            for kind, suite in (("edit_to_fast", "//:fast"), ("formal", "//:formal")):
                if name == kind:
                    require(spec["suite"] and selection == [suite], f"{name}/{side}: expected {suite}")
            for phase in PHASES:
                nonempty(spec["preparation"][phase], f"{name}/{side}/{phase} preparation")
            require(LABEL.fullmatch(spec["invalidation_crate"]), f"{name}/{side}: invalid Rust crate edit pin")
            invalidated = spec.get("invalidation_owners", owners)
            require(isinstance(invalidated, list) and invalidated and set(invalidated) <= set(owners)
                    and len(invalidated) == len(set(invalidated)), f"{name}/{side}: invalid expected invalidation scope")
            coverage = spec["coverage"]
            require(isinstance(coverage, dict) and (coverage or name == "formal"), f"{name}/{side}: no coverage pins")
            for metric, pin in coverage.items():
                require(ID.fullmatch(metric) and pin["owner"] in owners and re.compile(pin["pattern"]).groups <= 1,
                        f"{name}/{side}: invalid coverage projection {metric}")
                nonempty(pin["output"], f"{metric} BEP coverage output")
                integer(pin["minimum"], f"{metric} reached-work floor")
            if name == "formal" or "proofs" in spec:
                proofs = spec.get("proofs")
                require(isinstance(proofs, dict) and proofs and proofs.keys() <= set(owners),
                        "invalid formal proof owner roster")
                for processes in proofs.values():
                    require(isinstance(processes, dict) and processes
                            and all(isinstance(role, str) and ID.fullmatch(role) and type(status) is int
                                    for role, status in processes.items()), "invalid formal proof process roster or exit status")
            if side == "baseline":
                provenance = spec["provenance"]
                require(COMMIT.fullmatch(provenance["commit"]) and provenance["commit"] != scope["candidate"],
                        f"{name}: invalid pinned baseline commit")
                integer(provenance["before_change_ms"], "baseline change boundary")
                nonempty(provenance["source"], "baseline pin source")
                require(provenance["mode"] in {"before-image", "retrospective"}, "invalid baseline collection mode")
                if provenance["mode"] == "retrospective":
                    nonempty(provenance["missing_before_image"], "reason for retrospective collection")
        if "invalidation_crate" in workload["baseline"]:
            require(workload["baseline"]["invalidation_crate"] == workload["candidate"]["invalidation_crate"],
                    f"{name}: baseline and candidate must use the same Rust configuration edit")
        old = workload["baseline"].get("coverage", {}).keys()
        require(old <= workload["candidate"]["coverage"].keys(), f"{name}: original workload coverage pins omitted")


def selected(events, spec):
    if spec["suite"]:
        labels = suite_selection(events, spec["selection"][0])
    else:
        expansion = one(events["pattern"], "test selection")
        require(expansion["id"]["pattern"]["pattern"] == spec["selection"]
                and not expansion["expanded"].get("testSuiteExpansions"), "wrong direct Bazel test selection")
        labels = [child["targetConfigured"]["label"] for child in expansion["children"] if "targetConfigured" in child]
    require(len(labels) == len(set(labels)), "duplicate selected owner")
    same_keys(spec["owners"], labels, "independently pinned cost owners")
    return labels


def starlark_options(events, spec, phase):
    canonical = one([event["structuredCommandLine"] for event in events["structuredCommandLine"]
                     if event["id"]["structuredCommandLine"]["commandLineLabel"] == "canonical"],
                    "canonical command line")
    options = one([section["optionList"]["option"] for section in canonical["sections"]
                   if section["sectionLabel"] == "command options"], "canonical command options")
    starlark = unique_object((option["optionName"], option["optionValue"])
                             for option in options if option["optionName"].startswith("@@"))
    # Bazel reports the workspace warning policy and the edit as one ordered flag list.
    flags = ["//@-Dwarnings"]
    if phase == "invalidation":
        flags.append(f"{spec['invalidation_crate']}@{RUST_EDIT_FLAG}")
    require(starlark.pop(RUST_EDIT_OPTION, None) == f"[{', '.join(flags)}]",
            "missing or unexpected Rust configuration edit")
    return tuple(sorted(starlark.items()))


def options_and_output_base(events, scope, spec, phase):
    parsed = one(events["optionsParsed"], "optionsParsed")["optionsParsed"]
    options = parsed["cmdLine"]
    require(not parsed.get("invocationPolicy"), "cost runs cannot override the invocation policy")
    require_unfiltered(options)
    for flag, expected in {"config": "local", "jobs": str(scope["jobs"]), "local_test_jobs": str(scope["test_jobs"]),
                           "remote_cache": "", "remote_executor": "",
                           "workspace_status_command": "tools/simulation-status.sh"}.items():
        require([arg for arg in options if arg.startswith(f"--{flag}=")] == [f"--{flag}={expected}"],
                f"wrong effective cost option: {flag}")
    cache = [arg for arg in options if arg.startswith("--cache_test_results=")]
    expected_cache = ([], ["--cache_test_results=auto"], ["--cache_test_results=1"], ["--cache_test_results=yes"])
    require(cache in expected_cache if phase in {"cache_hit", "invalidation"} else cache == ["--cache_test_results=0"],
            "wrong effective cost option: cache_test_results")
    for flag in ("build_event_json_file", "profile"):
        path = one([arg.split("=", 1)[1] for arg in options if arg.startswith(f"--{flag}=")], f"{flag} destination")
        absolute(path, f"{flag} destination")
    root = one([arg.split("=", 1)[1] for arg in parsed["startupOptions"] if arg.startswith("--output_base=")],
               "effective output base")
    base = absolute(root, "output base")
    # Effective options must be equal across repetitions, phases and revisions, except
    # for intentionally varied cache state and per-invocation capture destinations.
    variable = ("--build_event_json_file=", "--profile=", "--invocation_id=", "--build_metadata=", "--cache_test_results=")
    normalized = tuple(arg for arg in options if not arg.startswith(variable))
    startup = tuple(arg.replace(str(base), "<output-base>") for arg in parsed["startupOptions"])
    return (startup, normalized, starlark_options(events, spec, phase)), base


@dataclass
class Artifacts:
    root: Path
    files: dict
    used: set = field(default_factory=set)

    def take(self, name):
        path = self.root / relative(name, "artifact")
        require(path.resolve() == path and path.is_file() and path.stat().st_size > 0,
                f"missing, empty or aliased cost artifact: {path}")
        require(name not in self.used, f"reused cost artifact: {name}")
        require(SHA.fullmatch(self.files[name]) and sha256(path) == self.files[name], f"cost artifact digest mismatch: {name}")
        self.used.add(name)
        return path


def timing(path):
    raw = path.read_bytes()
    if match := TIME.fullmatch(raw):
        wall, rss = Decimal(match[1].decode()), int(match[2])
    else:
        fields = {name: one(re.findall(pattern, raw, re.MULTILINE), f"raw GNU time {name}: {path}")
                  for name, pattern in VERBOSE_TIME.items()}
        require(fields["exit"] == b"0" and raw.endswith(b"\n"), f"incomplete or unsuccessful GNU time record: {path}")
        parts = fields["elapsed"].decode().split(":")
        require(len(parts) in {2, 3} and all(re.fullmatch(r"[0-9]+", unit) for unit in parts[:-1])
                and re.fullmatch(r"[0-9]+(?:\.[0-9]{1,3})?", parts[-1]), f"invalid GNU time elapsed field: {path}")
        wall = sum(Decimal(unit) * 60 ** power for power, unit in enumerate(reversed(parts)))
        rss = int(fields["rss"])
    require(wall > 0 and rss > 0, f"empty time/RSS measurement: {path}")
    return wall, rss


def bazel_profile(path, invocation, version, base, edited_crate, proof_owners):
    # Bind the trace header to the BEP and check the gzip trailer without loading the trace into memory.
    proof_windows = {}
    try:
        with gzip.open(path, "rb") as stream:
            header, separator, tail = stream.readline(1 << 16).partition(b',"traceEvents":[')
            require(separator, "missing Bazel profile trace header")
            metadata = json.loads(header + b"}", object_pairs_hook=unique_object)["otherData"]
            require(metadata["build_id"] == invocation and metadata["output_base"] == str(base)
                    and metadata["bazel_version"] in {version, f"release {version}"}, "wrong Bazel profile invocation identity")
            ending = tail[-128:]
            if edited_crate:
                target = edited_crate.split(":", 1)[1].rsplit("/", 1)[-1]
                compile_name = re.compile(rf"Compiling Rust (?:bin|rlib) {re.escape(target)} \([0-9]+ files?\)")
            compiles, spawns = [], []
            if edited_crate or proof_owners:
                for line in stream:
                    ending = (ending + line[-128:])[-128:]
                    if b'"action processing"' not in line and b'"subprocess.run"' not in line:
                        continue
                    event = json.loads(line.strip().removesuffix(b","), object_pairs_hook=unique_object)
                    if event.get("cat") == "action processing":
                        mnemonic = event.get("args", {}).get("mnemonic")
                        owner = event["name"].removeprefix("Testing ")
                        if mnemonic == "TestRunner" and event["name"] == f"Testing {owner}" and owner in proof_owners:
                            require(event.get("ph") == "X" and owner not in proof_windows,
                                    f"{owner}: invalid or duplicate TestRunner profile action")
                            epoch = integer(metadata["profile_start_ts"], "Bazel profile epoch") * 1000
                            start = epoch + integer(event["ts"], f"{owner} profile action start", minimum=0)
                            end = start + integer(event["dur"], f"{owner} profile action duration")
                            proof_windows[owner] = (start // 1000, (end + 999) // 1000)
                        elif edited_crate and mnemonic == "Rustc" and compile_name.fullmatch(event["name"]):
                            compiles.append(event)
                    elif edited_crate and event["name"] == "subprocess.run":
                        spawns.append(event)
            else:
                while chunk := stream.read(1 << 20):
                    ending = (ending + chunk[-128:])[-128:]
            if edited_crate:
                compile_action = one(compiles, f"{edited_crate} Rustc action")
                require(any(spawn["tid"] == compile_action["tid"] and spawn["dur"] > 0
                            and compile_action["ts"] <= spawn["ts"]
                            and spawn["ts"] + spawn["dur"] <= compile_action["ts"] + compile_action["dur"]
                            for spawn in spawns), f"{edited_crate}: missing local Rustc subprocess in edit profile")
            require(re.search(rb"\]\s*}\s*\Z", ending), "incomplete Bazel profile")
    except EOFError as error:
        raise ValueError(f"truncated Bazel profile: {path}") from error
    return proof_windows


def passing_xml(path):
    raw = path.read_bytes()
    require(b"<!DOCTYPE" not in raw, f"invalid test XML: {path}")
    try:
        root = ElementTree.fromstring(raw)
    except ElementTree.ParseError as error:
        raise ValueError(f"truncated or malformed test XML: {path}") from error
    cases = list(root.iter("testcase"))
    require(root.tag in {"testsuites", "testsuite"} and cases and any(case.find("skipped") is None for case in cases)
            and not any(node.tag in {"failure", "error"} for node in root.iter()), f"no reached passing test case: {path}")


def collected_outputs(artifacts, label, outputs, refs, base, *, proof_archive):
    if proof_archive:
        require(ZIP_OUTPUT in refs and ZIP_OUTPUT in outputs, f"{label}: missing retained BEP proof outputs ZIP: {ZIP_OUTPUT}")
    require({"test.log", "test.xml"} <= refs.keys() <= outputs.keys(), f"{label}: missing raw test output references")
    package, target = label[2:].split(":")
    log = file_path(outputs["test.log"])
    log_parts = log.relative_to(base).parts
    tail = ("testlogs", *Path(package).parts, *Path(target).parts, "test.log")
    require(len(log_parts) == 4 + len(tail) and log_parts[0] == "execroot" and log_parts[2] == "bazel-out"
            and log_parts[4:] == tail, f"{label}: wrong test log URI")
    retained = {}
    for output, name in refs.items():
        path = file_path(outputs[output])
        require(".." not in path.parts and path.is_relative_to(log.parent), f"{label}: output outside test log directory")
        if proof_archive and output == ZIP_OUTPUT:
            require(path == log.parent / "test.outputs/outputs.zip", f"{label}: wrong proof outputs ZIP URI")
        retained[output] = artifacts.take(name)
    passing_xml(retained["test.xml"])
    return retained


def reached(metric, pin, retained):
    source = retained[pin["owner"]][pin["output"]]
    if "member" in pin:
        with ZipFile(source) as archive:
            _, raw = read_member(archive, re.escape(pin["member"]))
    else:
        raw = source.read_bytes()
    pattern = re.compile(pin["pattern"], re.MULTILINE)
    matches = list(pattern.finditer(raw.decode("utf-8")))
    if pattern.groups:
        require(len(matches) == 1 and re.fullmatch(r"[0-9]+", matches[0][1] or ""), f"missing/ambiguous coverage: {metric}")
        count = int(matches[0][1])
    else:
        count = len(matches)
    require(count >= pin["minimum"], f"insufficient reached coverage: {metric}: {count} < {pin['minimum']}")
    return count


def proof_cost(path, owner, processes, action_start, action_end):
    expected = {f"{PROOF_PREFIX}{role}.json": (role, status) for role, status in processes.items()}
    costs = {}
    with ZipFile(path) as archive:
        require_archive_members(archive, owner)
        members = {item.filename: item for item in archive.infolist()
                   if (item.filename.startswith(PROOF_PREFIX) and item.filename != PROOF_PREFIX)
                   or item.filename == PROOF_PREFIX.rstrip("/")}
        same_keys(expected, members, f"{owner} proof processes")
        for name, (role, expected_status) in expected.items():
            entry = members[name]
            context = f"{owner}/{role}"
            require(not entry.is_dir() and entry.file_size > 0, f"{context}: empty proof resource member")
            record = json.loads(archive.read(entry), object_pairs_hook=unique_object)
            require(isinstance(record, dict), f"{context}: expected a proof resource object")
            same_keys(PROOF_FIELDS, record, f"{context} proof resource fields")
            require(all(type(value) is int for value in record.values()), f"{context}: proof resources must be integers")
            require(record["exit_status"] == expected_status, f"{context}: wrong proof exit status (expected {expected_status})")
            start, end = record["start_ms"], record["finish_ms"]
            require(action_start <= start <= end <= action_end, f"{context}: proof timing is outside its TestRunner action")
            elapsed = record["elapsed_us"]
            require(elapsed > 0 and abs(elapsed - (end - start) * 1000) <= 1_000_000,
                    f"{context}: proof elapsed time disagrees with its interval")
            rss = record["peak_rss_kib"]
            require(rss > 0, f"{context}: empty proof RSS measurement")
            require(rss <= MAX_PROOF_KIB, f"{context}: per-proof RSS exceeds 4 GiB")
            costs[role] = rss
    return costs


@dataclass
class Observation:
    report: dict
    wall: Decimal
    options: tuple
    base: Path
    workspace: Path
    outputs: dict


def read_sample(root, invocation, scope, side, spec, phase):
    sample_dir = root / invocation
    manifest = sample_dir / "sample.json"
    require(manifest.resolve() == manifest and manifest.is_file(), f"missing or aliased cost sample: {invocation}")
    sample = load(manifest)
    require("proof_times" not in sample, "detached sample.proof_times is not valid proof evidence")
    require(sample["invocation"] == invocation and sample["phase"] == phase
            and sample["preparation"] == spec["preparation"][phase], f"wrong cost invocation or preparation: {invocation}")
    require(sample["host"] == scope["host"], f"cost sample host mismatch: {invocation}")
    provenance = spec.get("provenance") if side == "baseline" else None
    commit = provenance["commit"] if provenance else scope["candidate"]
    require(all(sample[point]["commit"] == commit and sample[point]["dirty"] is False
                for point in ("checkout_before", "checkout_after")), f"wrong or dirty checkout observation: {invocation}")
    artifacts = Artifacts(sample_dir, sample["files"])
    events = read_events(artifacts.take("bep.jsonl"))
    wall, rss = timing(artifacts.take("time.txt"))
    started = one(events["started"], "started")["started"]
    workspace = absolute(started["workspaceDirectory"], "collection workspace")
    require(started["uuid"] == invocation and started["command"] == "test"
            and started["buildToolVersion"] == scope["bazel_version"] and Path(started["workingDirectory"]) == workspace,
            f"wrong BEP invocation, Bazel version or checkout root: {invocation}")
    finished = one(events["buildFinished"], "finished")["finished"]
    require(finished["exitCode"]["name"] == "SUCCESS" and finished["overallSuccess"] is True, "cost Bazel test failed")
    status = unique_object((item["key"], item.get("value"))
                           for item in one(events["workspaceStatus"], "workspaceStatus")["workspaceStatus"]["item"])
    require(status.get("STABLE_SIM_REVISION") == commit and status.get("STABLE_SIM_DIRTY") == "false"
            and status.get("STABLE_SIM_FINGERPRINT") == hashlib.sha256((commit + "\0").encode()).hexdigest(),
            f"BEP did not test the clean pinned {side} revision")
    start, finish = invocation_interval(started, finished)
    timer_start = integer(sample["start_ms"], "timing start")
    timer_end = integer(sample["finish_ms"], "timing finish")
    require(timer_start <= start <= finish <= timer_end and abs(wall * 1000 - (timer_end - timer_start)) <= 1000,
            "raw timing does not span this BEP invocation")
    if provenance:
        boundary = provenance["before_change_ms"]
        require(finish <= boundary if provenance["mode"] == "before-image" else start >= boundary,
                f"baseline collection timing contradicts {provenance['mode']} provenance")
    options, base = options_and_output_base(events, scope, spec, phase)
    edited_crate = spec["invalidation_crate"] if phase == "invalidation" else None
    proof_scope = spec.get("proofs", {})
    proof_windows = bazel_profile(artifacts.take("profile.gz"), invocation, scope["bazel_version"], base,
                                 edited_crate, proof_scope)
    labels = selected(events, spec)
    same_keys(labels, sample["outputs"], "retained output owners")
    retained, tests, proofs, signatures = {}, [], {}, {}
    results = {configured_id(event["id"]["testResult"]): event["testResult"] for event in events["testResult"]}
    invalidated = spec.get("invalidation_owners", labels)
    for test, outputs in test_runs(events, labels, start, finish, fresh_local=phase in {"warm", "cold"}):
        label, mode = test["label"], test["mode"]
        require(label not in retained, f"{label}: expected one configuration per cost owner")
        result = results[label, test["configuration"]]
        processes = proof_scope.get(label)
        attempted = bep_millis(result["testAttemptStartMillisEpoch"], f"{label} BEP attempt start")
        duration = bep_millis(result.get("testAttemptDurationMillis", None if processes else 0),
                              f"{label} BEP attempt duration", minimum=0)
        if phase == "cache_hit" or (phase == "invalidation" and label not in invalidated):
            require(mode == "cached-local", f"{label}: expected a local cache hit")
        else:
            require(mode == "executed" and result.get("executionInfo", {}).get("strategy") in LOCAL_STRATEGIES,
                    f"{label}: expected fresh local strategy")
            require(attempted + duration <= finish, f"{label}: incomplete test attempt interval")
        retained[label] = collected_outputs(artifacts, label, outputs, sample["outputs"][label], base,
                                            proof_archive=bool(processes))
        if processes and mode == "executed":
            # BEP reports a start and a separately measured duration, not a wall-clock end.
            # The enclosing action bounds both timestamps; cache hits reuse the verified warm artifact.
            require(label in proof_windows, f"{label}: missing TestRunner profile action")
            action_start, action_end = proof_windows[label]
            require(start <= action_start <= action_end <= finish and action_start <= attempted + duration <= action_end,
                    f"{label}: TestRunner profile action does not enclose the BEP attempt end estimate")
            proofs[label] = proof_cost(retained[label][ZIP_OUTPUT], label, processes, action_start, action_end)
        files = {output: (outputs[output], sample["files"][name]) for output, name in sample["outputs"][label].items()}
        signatures[label] = (attempted, duration, files)
        tests.append(test)
    coverage = {metric: reached(metric, pin, retained) for metric, pin in spec["coverage"].items()}
    same_keys(artifacts.used, artifacts.files, "cost sample raw artifacts")
    return Observation({"invocation": invocation, "commit": commit, "start_ms": timer_start, "finish_ms": timer_end,
                        "elapsed_seconds": float(wall), "peak_rss_kib": rss, "coverage": coverage, "proof_rss_kib": proofs,
                        "preparation": sample["preparation"], "sample_sha256": sha256(manifest), "tests": tests},
                       wall, options, base, workspace, signatures)


def read_side(root, index, scope, side, spec, seen):
    same_keys(PHASES, index, "cost sample phases")
    phases = {}
    for phase in PHASES:
        ids = index[phase]
        require(isinstance(ids, list) and (len(ids) >= 3 if phase == "warm" else len(ids) == 1),
                f"{side}/{phase}: expected {'at least three' if phase == 'warm' else 'one'} distinct cost samples")
        phases[phase] = []
        for invocation in ids:
            require(str(UUID(invocation)) == invocation and invocation not in seen, "invalid or reused cost invocation UUID")
            seen.add(invocation)
            phases[phase].append(read_sample(root, invocation, scope, side, spec, phase))
    warm = sorted(phases["warm"], key=lambda item: item.report["start_ms"])
    cold, hit, invalidation = (phases[phase][0] for phase in PHASES[1:])
    all_runs = [*warm, cold, hit, invalidation]
    require(all(item.options == warm[0].options and item.workspace == warm[0].workspace for item in all_runs),
            f"{side}: sample configuration, jobs or checkout path mismatch")
    require(all(item.base == warm[0].base for item in [*warm, hit, invalidation]) and cold.base != warm[0].base,
            f"{side}: cold sample must use a separate output base; warm, hit and invalidation must share one")
    # Both cache-result selection and the Rust edit can change Bazel's global
    # configuration ID. Within each run test_runs already binds it to the BEP graph.
    require(hit.outputs == warm[-1].outputs, f"{side}: cache-hit artifacts do not identify the latest warm outputs")
    for label in set(spec["owners"]) - set(spec.get("invalidation_owners", spec["owners"])):
        require(invalidation.outputs[label] == hit.outputs[label], f"{label}: cache evidence changed outside invalidation scope")
    sequence = [*warm, hit, invalidation]
    require(all(a.report["finish_ms"] <= b.report["start_ms"] for a, b in zip(sequence, sequence[1:])),
            f"{side}: overlapping warm samples or incorrect cache observation order")
    return phases, statistics.median(item.wall for item in warm), warm[0].options


def compare(directory, scope, evidence_class):
    """Contract tests exercise this parser with fixture-only evidence."""
    index_path = directory / "index.json"
    require(index_path.resolve() == index_path, "cost bundle index must not be aliased")
    index = load(index_path)
    require(type(index["schema"]) is int and index["schema"] == SCHEMA and index["evidence_class"] == evidence_class,
            "expected a measured cost bundle (fixture evidence is not acceptance)")
    same_keys(scope["workloads"], index["workloads"], "independently pinned cost workloads")
    seen, intervals, cold_bases, reused_bases = set(), [], set(), set()
    report = {"stage": "cost", "schema": SCHEMA, "candidate": scope["candidate"],
              "host": scope["host"], "jobs": scope["jobs"], "test_jobs": scope["test_jobs"],
              "bazel_version": scope["bazel_version"], "workloads": {}}
    for name, workload in scope["workloads"].items():
        inputs = index["workloads"][name]
        same_keys(SIDES, inputs, f"{name} evidence sides")
        results, medians, options = {}, {}, {}
        aggregate = {"runs": {}, "baseline_provenance": workload["baseline"].get("provenance", workload["baseline"])}
        for side, spec in workload.items():
            if side == "baseline" and "not_present" in spec:
                require(inputs[side] is None, f"{name}: unexpected measurement for an independently absent baseline")
                medians[side] = Decimal(0)
                aggregate["incremental_workload"] = True
                continue
            results[side], medians[side], options[side] = read_side(directory, inputs[side], scope, side, spec, seen)
            aggregate["runs"][side] = {phase: [item.report for item in runs] for phase, runs in results[side].items()}
            cold_base = results[side]["cold"][0].base
            require(cold_base not in cold_bases, f"{name}/{side}: reused cold output base")
            cold_bases.add(cold_base)
            reused_bases.add(results[side]["warm"][0].base)
            intervals.extend((item.report["start_ms"], item.report["finish_ms"])
                             for runs in results[side].values() for item in runs)
        if "baseline" in results:
            require(options["baseline"] == options["candidate"], f"{name}: baseline/candidate configuration mismatch")
            for metric in workload["baseline"]["coverage"]:
                old = max(item.report["coverage"][metric] for item in results["baseline"]["warm"])
                new = min(item.report["coverage"][metric] for item in results["candidate"]["warm"])
                require(new >= old, f"{name}: lower reached coverage for {metric}: {new} < {old}")
        added = medians["candidate"] - medians["baseline"]
        if name == "edit_to_fast":
            require(added <= 0, "slower median edit-to-fast (warm test execution)")
            invalidation_delta = results["candidate"]["invalidation"][0].wall - results["baseline"]["invalidation"][0].wall
            require(invalidation_delta <= 0, "slower edit-to-fast after invalidation")
            aggregate["added_invalidation_seconds"] = float(invalidation_delta)
        aggregate["warm_median_seconds"] = {side: float(value) for side, value in medians.items()}
        aggregate["added_median_seconds"] = float(added)
        report["workloads"][name] = aggregate
    require(not cold_bases & reused_bases, "reused a cold output base for a non-cold sample")
    intervals.sort()
    require(all(a[1] <= b[0] for a, b in zip(intervals, intervals[1:])), "overlapping timed observations on the fixed host")
    return report


def check_cost(directory, scope_path, workspace):
    started = time.perf_counter()
    require(scope_path is not None, f"cost needs an independently pinned scope (--cost-scope or {SCOPE_ENV})")
    directory, scope_path, workspace = directory.resolve(), scope_path.resolve(), workspace.resolve()
    require(not scope_path.is_relative_to(directory), "the cost scope must be supplied separately from the measurement bundle")
    scope_raw = scope_path.read_bytes()
    scope = json.loads(scope_raw, object_pairs_hook=unique_object)
    validate_scope(scope)
    checkout(workspace, scope["candidate"])
    baselines = {workload["baseline"]["provenance"]["commit"] for workload in scope["workloads"].values()
                 if "provenance" in workload["baseline"]}
    for commit in sorted(baselines):
        require(git(workspace, "rev-parse", "--verify", f"{commit}^{{commit}}") == commit,
                f"invalid independently pinned baseline Git commit: {commit}")
    report = compare(directory, scope, "measured")
    checkout(workspace, scope["candidate"])
    report["scope_sha256"] = hashlib.sha256(scope_raw).hexdigest()
    report["checker_profile"] = {"elapsed_seconds": time.perf_counter() - started,
                                 "peak_rss_kib": resource.getrusage(resource.RUSAGE_SELF).ru_maxrss}
    return report
