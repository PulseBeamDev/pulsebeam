"""Run libtest simulations in separate processes with owned replay evidence."""

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import hashlib
import json
import math
import os
from pathlib import Path
import re
import signal
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import time


# Only replay-affecting settings, never an environment dump. Seed and corpus
# are captured separately. Keep unset values absent on replay as well.
SETTINGS = ("RUST_LOG", "PULSEBEAM_REGIONAL_SCALE_ROOMS")
ITERATION_OWNER = "//crates/pulsebeam-simulator:iterate"
PROPERTY_INPUT = "PULSEBEAM_SIM_PROPERTY_INCIDENT"
PROPERTY_FILE = "property-incident.scenario.json"
REPLAY_RECEIPT = "concrete-replay.receipt"
REGIONAL_PREMISE = "[simulation-premise] regional-path "
REACHED_ID = re.compile(r"[a-z][a-z0-9]*(?:-[a-z0-9]+)*", re.ASCII)
SELECTION = ("filter", "exact", "exclude_prefix", "skip", "run_skipped", "seeds", "from_seed",
             "jobs", "discovery_timeout", "case_timeout", "history_search")
REPLAY_LIMITS = ("Requires the same owner and replay runtime contents. "
                 "Checkout attribution belongs to the invoking build event, not the replay bundle. "
                 "Regression RNG states use the current strategy, not historical scenarios.")


def write_json(path, value):
    temporary = path.with_suffix(".tmp")
    temporary.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")
    temporary.replace(path)


def sha256(path):
    with Path(path).open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def replay_bytes(source, descriptor, kind):
    relative = Path(descriptor["path"])
    case = source.name.removeprefix("case-")
    root = source.parent if source.name.startswith("case-") and case.isascii() and case.isdecimal() else source
    path = (source / relative).resolve()
    if relative.is_absolute() or not path.is_relative_to(root) or not path.is_file():
        raise ValueError(f"retained {kind} input is not a file inside the owning run")
    data = path.read_bytes()
    if hashlib.sha256(data).hexdigest() != descriptor["sha256"]:
        raise ValueError(f"retained {kind} input checksum mismatch")
    return data


def property_owner(data, case, seed):
    incident = json.loads(data)
    if type(incident) is not dict or incident.get("family") != case:
        raise ValueError("property incident requires its recorded exact case")
    if type(incident.get("version")) is not int or incident["version"] != 2:
        raise ValueError("unsupported property incident version; use its original revision")
    recorded = incident.get("seed")
    if type(recorded) is not int or not 0 <= recorded < 2**64 or (seed is not None and recorded != seed):
        raise ValueError("property incident requires its recorded simulation seed")


def runtime_proof(owner, binary, incident_cli=None, *, calibrator=None):
    runtime = {"simulator": binary, "runner": __file__, "python": sys.executable}
    if incident_cli is not None:
        runtime["incident_cli"] = incident_cli
    if calibrator is not None:
        runtime["calibrator"] = calibrator
    inputs = {role: sha256(path) for role, path in runtime.items()}
    key = hashlib.sha256(json.dumps({"owner": owner, "inputs": inputs}, sort_keys=True).encode()).hexdigest()
    return {"sha256": key, "inputs": inputs}


# This wire format retains assertion results, never user, track, or credential strings.
MEDIA_CLAIMS_FILE = "media-claims.json"
MEDIA_CLAIM_GRADES = {"source_frames_received": "encoded", "source_frames_decoded": "decoded"}
MEDIA_CLAIM_ENUMS = {
    "predicate": MEDIA_CLAIM_GRADES.keys(),
    "source_endpoint": {"libwebrtc"},
    "receiver_endpoint": {"libwebrtc"},
    "direction": {"publish_to_subscribe"},
    "path": {"single_node"},
    "grade": set(MEDIA_CLAIM_GRADES.values()),
    "fault": {"none", "corrupt_h264_payload"},
}
MEDIA_CLAIM_COUNTS = {"source_slot", "receiver_slot", "source_generation", "receiver_generation", "sample_min_frames"}
QUALIFICATION_TOKENS = {
    "predicate", "source_endpoint", "receiver_endpoint", "direction", "path", "grade",
    "codec", "structure", "admission", "startup", "protection", "fault",
}
QUALIFICATION_CLAIM = QUALIFICATION_TOKENS | {"sample_min_frames"}
QUALIFICATION_GRADES = {"encoded", "decoded", "displayed"}


def read_media_receipt(path, runtime_sha256):
    try:
        mode = path.lstat().st_mode
    except FileNotFoundError:
        return None
    if not stat.S_ISREG(mode):
        raise ValueError("claim input must be a regular file")
    limit = 16 * 1024
    with path.open("rb") as source:
        data = source.read(limit + 1)
    if len(data) > limit:
        raise ValueError("claim input exceeds its byte budget")
    try:
        claims = json.loads(data)
    except (ValueError, RecursionError):
        raise ValueError("claim input is not valid JSON") from None
    if not isinstance(claims, list) or not 1 <= len(claims) <= 16:
        raise ValueError("expected 1 to 16 reached claims")
    for claim in claims:
        if type(claim) is not dict:
            raise ValueError("unexpected claim fields")
        if claim.keys() == QUALIFICATION_CLAIM:
            for field in QUALIFICATION_TOKENS:
                token = claim[field]
                if type(token) is not str or len(token) > 80 or not REACHED_ID.fullmatch(token):
                    raise ValueError(f"invalid qualification claim {field}")
            if claim["grade"] not in QUALIFICATION_GRADES:
                raise ValueError("invalid qualification output grade")
            count = claim["sample_min_frames"]
            if type(count) is not int or not 1 <= count < 2**64:
                raise ValueError("invalid qualification sample_min_frames")
            continue
        if claim.keys() != MEDIA_CLAIM_ENUMS.keys() | MEDIA_CLAIM_COUNTS:
            raise ValueError("unexpected claim fields")
        for field, allowed in MEDIA_CLAIM_ENUMS.items():
            if type(claim[field]) is not str or claim[field] not in allowed:
                raise ValueError(f"invalid claim {field}")
        if claim["grade"] != MEDIA_CLAIM_GRADES[claim["predicate"]]:
            raise ValueError("claim grade does not match its predicate")
        for field in MEDIA_CLAIM_COUNTS:
            if type(claim[field]) is not int or not 1 <= claim[field] < 2**64:
                raise ValueError(f"invalid claim {field}")
    return {"version": 1, "runtime_sha256": runtime_sha256, "claims": claims}


def run_process(command, trace, *, timeout, env=None):
    trace.write(f"command={shlex.join(command)}\n")
    trace.flush()
    try:
        process = subprocess.Popen(command, env=env, stdout=trace, stderr=subprocess.STDOUT,
                                   start_new_session=True)
    except OSError as error:
        trace.write(f"Unable to start child: {error}\n")
        return 127, "launch", None
    try:
        status = process.wait(timeout=timeout)
        return status, "exit" if status else None, process.pid
    except subprocess.TimeoutExpired:
        # Native helpers and descendants must not outlive discovery or a case.
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.wait()
        trace.write(f"TIMEOUT after {timeout:g} host seconds; process group terminated\n")
        return process.returncode, "timeout", process.pid


class Bundle:
    replay_version = 7
    replay_target = "//:replay"

    def __init__(self, args):
        self.replay_target = getattr(args, "replay_target", self.replay_target)
        # Even an explicit destination is a parent, never a shared mutable run.
        base = os.environ.get("TEST_UNDECLARED_OUTPUTS_DIR")
        base = Path(base) / "simulations" if base else Path(args.artifacts_dir or tempfile.gettempdir())
        base.mkdir(parents=True, exist_ok=True)
        self.root = Path(tempfile.mkdtemp(prefix="run-", dir=base)).resolve()
        self.manifest = {"version": self.replay_version, "status": "running", "proof": None,
                         "replay_limits": REPLAY_LIMITS, "replay_target": self.replay_target,
                         "cases": [], "discovery": []}
        self.save()
        print(f"[simulation-artifacts] {self.root}", flush=True)

    def save(self):
        write_json(self.root / "manifest.json", self.manifest)

    def prepare(self, args, *, proof=None):
        incident_cli = args.incident_cli
        self.manifest["proof"] = proof if proof is not None else runtime_proof(self.replay_target, args.binary, incident_cli)
        settings = {key: os.environ[key] for key in SETTINGS if key in os.environ}
        scenario = None
        history = None
        self.manifest.update(selection={key: getattr(args, key) for key in SELECTION}, settings=settings, input=None)
        self.save()
        if args.replay_bundle:
            source = Path(args.replay_bundle).resolve()
            replay = json.loads((source / "replay.json").read_text())
            if type(replay["version"]) is not int or replay["version"] != self.replay_version:
                raise ValueError("unsupported replay bundle version; use its original source candidate and owner (ordinary replay or calibration_replay)")
            if replay["replay_target"] != self.replay_target:
                raise ValueError("replay requires the recorded simulator owner target")
            if set(replay["selection"]) != set(SELECTION):
                raise ValueError("unsupported replay selection fields; workload modes are retired")
            if replay.get("proof") != self.manifest["proof"]:
                raise ValueError("replay requires the recorded runtime proof (simulator, runner, interpreter and declared helpers)")
            for key in SELECTION:
                setattr(args, key, replay["selection"][key])
            settings = replay["settings"]
            if type(settings) is not dict or any(key not in SETTINGS or type(value) is not str
                                                 for key, value in settings.items()):
                raise ValueError("unsupported replay settings")
            if replay["history"] is not None:
                history = replay_bytes(source, replay["history"], "history")
            if replay["input"] is not None:
                scenario = replay_bytes(source, replay["input"], "property incident")
        else:
            if any(key in os.environ for key in (PROPERTY_INPUT, "PULSEBEAM_SIM_REGRESSIONS")):
                raise ValueError("property incidents require --replay-bundle with the recorded runtime proof")
            if path := os.environ.get("PULSEBEAM_SIM_HISTORY"):
                history = Path(path).read_bytes()
        if history is not None and scenario is not None:
            raise ValueError("a replay cannot consume both a history and a property incident")
        if history is not None or scenario is not None:
            if args.exact is not True or not isinstance(args.filter, str) or not args.filter or args.seeds != 1:
                raise ValueError("concrete replay requires one exact case and one seed selection")
        if scenario is not None:
            property_owner(scenario, args.filter, args.from_seed)

        def capture(data, name):
            if data is None:
                return None
            relative = Path("inputs") / name
            (self.root / relative.parent).mkdir(exist_ok=True)
            (self.root / relative).write_bytes(data)
            return {"path": str(relative), "sha256": hashlib.sha256(data).hexdigest()}

        captured = capture(scenario, PROPERTY_FILE)
        captured_history = capture(history, "supplied.history")
        self.manifest.update(selection={key: getattr(args, key) for key in SELECTION},
                             settings=settings, input=captured, history=captured_history)
        self.save()
        self.replay(self.root, self.manifest["selection"])
        self.env = os.environ.copy()
        for key in (*SETTINGS, "PULSEBEAM_SIM_SEED", PROPERTY_INPUT, "PULSEBEAM_SIM_REGRESSIONS", "PULSEBEAM_SIM_HISTORY",
                    "PULSEBEAM_HISTORY_SEARCH", "PULSEBEAM_INCIDENT_CLI", "PULSEBEAM_SIM_MEDIA_CLAIMS"):
            self.env.pop(key, None)
        self.env.update(settings)
        if incident_cli is not None:
            self.env["PULSEBEAM_INCIDENT_CLI"] = str(Path(incident_cli).resolve())
        if args.history_search != "off":
            self.env["PULSEBEAM_HISTORY_SEARCH"] = args.history_search
        if captured:
            self.env[PROPERTY_INPUT] = str(self.root / captured["path"])
        if captured_history:
            self.env["PULSEBEAM_SIM_HISTORY"] = str(self.root / captured_history["path"])
        if args.from_seed is not None:
            self.env["PULSEBEAM_SIM_SEED"] = str(args.from_seed)

    def replay(self, directory, selection, history=None, property_input=None):
        if history is None and property_input is None:
            history = self.manifest["history"]
            property_input = self.manifest["input"]
        captured = property_input
        if captured:
            captured = captured | {"path": os.path.relpath(self.root / captured["path"], directory)}
        if history:
            history = history | {"path": os.path.relpath(self.root / history["path"], directory)}
        write_json(directory / "replay.json", {"version": self.replay_version, "proof": self.manifest["proof"],
                   "replay_target": self.replay_target, "selection": selection,
                   "settings": self.manifest["settings"], "input": captured, "history": history})
        return self.replay_command(directory, portable=True)

    def replay_command(self, directory, *, portable=False):
        command = shlex.join(["./bazel", "run", self.replay_target, "--", "--replay-bundle"])
        path = shlex.quote(str(directory))
        if portable:
            path = '"${SIMULATION_BUNDLE_ROOT:?set to the extracted run directory}"'
            if directory != self.root:
                path += "/" + shlex.quote(str(directory.relative_to(self.root)))
        return f"{command} {path}"

    def infrastructure_error(self, error):
        self.manifest.update(status="infrastructure", error=str(error))
        try:
            self.save()
            (self.root / "infrastructure.log").write_text(str(error) + "\n")
        except OSError as write_error:
            print(f"Unable to retain infrastructure diagnostics: {write_error}", file=sys.stderr)
        print(f"[simulation-infrastructure] FAIL: {error}; evidence: {self.root}", file=sys.stderr, flush=True)


def names(binary, bundle, seed_label, timeout, *flags):
    command = [binary, "--list", "--format=terse", *flags]
    log = bundle.root / ("discovery-ignored.log" if "--ignored" in flags else "discovery.log")
    outputs = bundle.root / (log.stem + "-outputs")
    outputs.mkdir()
    started = time.perf_counter()
    with log.open("w") as trace:
        trace.write(f"case=discovery seed={seed_label}\n")
        status, category, _ = run_process(command, trace, timeout=timeout,
                                          env=bundle.env | {"TEST_UNDECLARED_OUTPUTS_DIR": str(outputs)})
    bundle.manifest["discovery"].append({"command": command, "status": status,
                                        "failure": category or None, "trace": log.name if category else None,
                                        "wall_seconds": time.perf_counter() - started})
    bundle.save()
    if category:
        bundle.manifest["status"] = "failed"
        bundle.manifest["failure"] = "discovery-" + category
        bundle.save()
        print(f"[simulation-discovery] FAIL seed={seed_label} category={category}; "
              f"command={shlex.join(command)}\nFailure trace: {log}", file=sys.stderr, flush=True)
        print(f"Replay: {bundle.replay_command(bundle.root)}", flush=True)
        print(f"After extraction: {bundle.replay_command(bundle.root, portable=True)}", flush=True)
        return None
    selected = [line.removesuffix(": test") for line in log.read_text().splitlines()
                if line.endswith(": test")]
    log.unlink()
    shutil.rmtree(outputs)
    return selected


def execute(args, bundle, assess=None):
    binary = str(Path(args.binary).resolve())
    seed_label = "committed" if args.from_seed is None else str(args.from_seed)
    ignored = names(binary, bundle, seed_label, args.discovery_timeout, "--ignored")
    if ignored is None:
        return 1
    listed = names(binary, bundle, seed_label, args.discovery_timeout)
    if listed is None:
        return 1
    batch = isinstance(args.filter, list)
    if batch and (args.exact is not True or len(args.filter) < 2
                  or not all(isinstance(name, str) and name for name in args.filter)
                  or len(set(args.filter)) != len(args.filter)):
        raise ValueError("repeated --filter requires --exact and distinct, non-empty case names")
    requested = set(args.filter) if batch else {args.filter}
    selected = [name for name in listed if name not in ignored
                and (name in requested if args.exact else args.filter in name)]
    for prefix in args.exclude_prefix:
        partition = [name for name in listed if name not in ignored and name.startswith(prefix)]
        if not partition:
            raise ValueError(f"no non-ignored cases belong to partition {prefix!r}")
        selected = [name for name in selected if name not in partition]
    if not args.run_skipped:
        for name in args.skip:
            if name in selected:
                selected.remove(name)
                print(f"[simulation-result] SKIP {name}; explicit --skip selection", flush=True)
    missing = requested.difference(selected) if batch else set()
    if missing or not selected:
        bundle.manifest.update(status="failed", failure="selection")
        bundle.save()
        reason = (f"requested cases not runnable: {sorted(missing)}" if missing else
                  "no non-ignored simulations match the requested selection")
        print(reason, file=sys.stderr)
        return 2

    print(f"[simulation-run] cases={len(selected)} seeds={args.seeds} jobs={args.jobs}", flush=True)
    cases = [(name, None if args.from_seed is None else args.from_seed + offset)
             for offset in range(args.seeds) for name in selected]
    for index, (name, seed) in enumerate(cases):
        directory = bundle.root / f"case-{index:04d}"
        directory.mkdir()
        replay_selection = bundle.manifest["selection"] | {"filter": name, "exact": True,
                           "from_seed": seed, "seeds": 1, "jobs": 1}
        replay = bundle.replay(directory, replay_selection)
        bundle.manifest["cases"].append({"case": name, "seed": seed, "seed_selection": "authored-default" if seed is None else "explicit",
                                         "directory": directory.name, "status": "pending", "replay": replay})
    bundle.save()

    def run(index):
        record = bundle.manifest["cases"][index].copy()
        directory = bundle.root / record["directory"]
        outputs = directory / "outputs"
        outputs.mkdir()
        scratch = outputs / "scratch"
        scratch.mkdir()
        env = bundle.env | {
            "TEST_UNDECLARED_OUTPUTS_DIR": str(outputs),
            "TEST_TMPDIR": str(scratch),
            "TMPDIR": str(scratch),
        }
        if bundle.replay_target == ITERATION_OWNER:
            # Unoptimized libtest retains large nested Native futures on its
            # test thread. Reserve 8 MiB only for this advisory binary.
            env["RUST_MIN_STACK"] = str(8 * 1024 * 1024)
        claims_file = outputs / MEDIA_CLAIMS_FILE
        if assess is None:
            env["PULSEBEAM_SIM_MEDIA_CLAIMS"] = str(claims_file)
        if record["seed"] is not None:
            env["PULSEBEAM_SIM_SEED"] = str(record["seed"])
        seed_label = "committed" if record["seed"] is None else str(record["seed"])
        log = directory / "trace.log"
        record["status"] = "running"
        write_json(directory / "result.json", record)
        started = time.perf_counter()
        with log.open("w") as trace:
            trace.write(f"case={record['case']} seed={seed_label}\n")
            status, category, pid = run_process(
                [binary, "--exact", record["case"], "--nocapture", "--test-threads=1"],
                trace, env=env, timeout=args.case_timeout,
            )
        record.update(status="failed" if category else "passed", exit_status=status, failure=category,
                      wall_seconds=time.perf_counter() - started)
        evidence_started = time.perf_counter()
        record["artifacts"] = []
        if category is None and assess is None:
            try:
                receipt = read_media_receipt(claims_file, bundle.manifest["proof"]["sha256"])
                if receipt is not None:
                    record["media_receipt"] = receipt
            except (OSError, ValueError) as error:
                record["evidence_error"] = f"invalid media receipt: {error}"
                # Malformed receipt payloads are not safe to archive as evidence.
                if claims_file.is_dir() and not claims_file.is_symlink():
                    shutil.rmtree(claims_file)
                else:
                    claims_file.unlink(missing_ok=True)
        if category or assess is not None:
            # Keep the original semantic input, reductions and supplied nearby
            # variations, not just RNG states or a chosen reduced replay input.
            try:
                files = [path for path in sorted(outputs.rglob("*")) if path.is_file()]
                if any(path.is_symlink() or not path.resolve().is_relative_to(outputs.resolve()) for path in files):
                    raise ValueError("case artifacts must stay inside owned outputs")
                record["artifacts"] = [str(path.relative_to(directory)) for path in files]
                record["artifact_checksums"] = {}
                for path in files:
                    with path.open("rb") as artifact:
                        record["artifact_checksums"][str(path.relative_to(directory))] = hashlib.file_digest(artifact, "sha256").hexdigest()
                if category:
                    replay_inputs = [(path, "history") for path in outputs.glob("*.reduced.history")]
                    replay_inputs += [(path, "property_input") for path in outputs.glob(PROPERTY_FILE)]
                    if len(replay_inputs) > 1:
                        raise ValueError("ambiguous concrete scenario replay inputs")
                    if replay_inputs:
                        path, lane = replay_inputs[0]
                        if lane == "property_input":
                            property_owner(path.read_bytes(), record["case"], record["seed"])
                        captured = {"path": str(path.relative_to(bundle.root)),
                                    "sha256": record["artifact_checksums"][str(path.relative_to(directory))]}
                        selection = json.loads((directory / "replay.json").read_text())["selection"]
                        record["replay"] = bundle.replay(directory, selection, **{lane: captured})
                        record[lane] = captured
            except (OSError, ValueError) as error:
                record["evidence_error"] = str(error)
        if assess is not None:
            record["child_failure"] = category
            record.update(assess(record, outputs))
        receipt = outputs / REPLAY_RECEIPT
        if bundle.manifest["input"] or bundle.manifest["history"]:
            # Nested libtest fixtures can replay their own inputs in the same output tree.
            kind = "property" if bundle.manifest["input"] else "history"
            captured = bundle.manifest["input"] or bundle.manifest["history"]
            expected = f"{kind} {pid} {captured['sha256']}\n".encode()
            try:
                if receipt.is_symlink() or not receipt.is_file() or receipt.read_bytes() != expected:
                    raise ValueError("selected case did not confirm concrete replay")
                if bundle.manifest["input"] and category != "exit":
                    raise ValueError("property replay did not exit with the reproduced failure")
            except (OSError, ValueError) as error:
                record.setdefault("evidence_error", str(error))
        if record.get("evidence_error"):
            record["status"] = "failed"
            record.pop("replay", None)
            (directory / "replay.json").unlink(missing_ok=True)
        record["evidence_wall_seconds"] = time.perf_counter() - evidence_started
        write_json(directory / "result.json", record)
        return index, record, log

    failed = False
    campaign_started = time.perf_counter()
    reporting_seconds = 0.0
    with ThreadPoolExecutor(max_workers=args.jobs) as executor:
        futures = [executor.submit(run, index) for index in range(len(cases))]
        for future in as_completed(futures):
            index, record, log = future.result()
            report_started = time.perf_counter()
            bundle.manifest["cases"][index] = record
            # Only this thread emits traces, so metrics stay adjacent to results.
            reached = set()
            invalid_reached = False
            with log.open(errors="replace") as trace:
                for line in trace:
                    if args.show_output or line.startswith(("[simulation-generated]", "[simulation-premise]")):
                        sys.stdout.write(line)
                    if record["status"] == "passed" and line.startswith(REGIONAL_PREMISE):
                        claim = line.removeprefix(REGIONAL_PREMISE).removesuffix("\n")
                        if len(reached) >= 16 or len(claim) > 80 or not REACHED_ID.fullmatch(claim) or claim in reached:
                            invalid_reached = True
                        else:
                            reached.add(claim)
            if invalid_reached:
                record["status"] = "failed"
                record["evidence_error"] = "invalid or repeated regional history premise"
                record.pop("replay", None)
                (log.parent / "replay.json").unlink(missing_ok=True)
            elif reached:
                record["reached"] = sorted(reached)
            if reached or invalid_reached:
                write_json(log.parent / "result.json", record)
            seed_label = "committed" if record["seed"] is None else str(record["seed"])
            outcome = "FAIL" if record["failure"] or record.get("evidence_error") else "PASS"
            print(f"[simulation-result] {outcome} {record['case']} seed={seed_label} wall_seconds={record['wall_seconds']:.3f}", flush=True)
            if "replay" in record:
                print(f"Replay: {bundle.replay_command(log.parent)}", flush=True)
            if record["failure"] or record.get("evidence_error"):
                failed = True
                if "replay" in record:
                    print(f"After extraction: {record['replay']}", flush=True)
                if record["failure"] == "timeout":
                    print(f"Host timeout: {args.case_timeout:g}s; child process group terminated", flush=True)
                if record.get("evidence_error"):
                    print(f"[simulation-infrastructure] {record['case']}: {record['evidence_error']}", flush=True)
                print(f"Failure trace: {log}", flush=True)
            elif assess is None:
                log.unlink()
                shutil.rmtree(log.parent / "outputs")
            reporting_seconds += time.perf_counter() - report_started
    bundle.manifest["timings"] = {
        "campaign_wall_seconds": time.perf_counter() - campaign_started,
        "child_wall_seconds": sum(item["wall_seconds"] for item in bundle.manifest["cases"]),
        "reporting_wall_seconds": reporting_seconds,
    }
    bundle.manifest["status"] = ("infrastructure" if any(item.get("evidence_error") for item in bundle.manifest["cases"])
                                 else "failed" if failed else "passed")
    bundle.save()
    return int(failed)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("binary")
    parser.add_argument("--replay-target", choices=["//:replay", ITERATION_OWNER,
                                                    "//crates/pulsebeam-simulator:membership_replay",
                                                    "//crates/pulsebeam-simulator:tcp_replay"],
                        default="//:replay", help="Bazel owner for retained replay commands")
    parser.add_argument("--incident-cli", help="declared incident-report helper for media simulation")
    parser.add_argument("--artifacts-dir", help="persistent parent for a unique owned run; Bazel test outputs take precedence")
    parser.add_argument("--replay-bundle", help="retained run or case directory containing replay.json")
    parser.add_argument("--filter", action="append", help="case substring; repeat with --exact to require all named cases")
    parser.add_argument("--exact", action="store_true", help="match the complete filtered case name")
    parser.add_argument("--history-search", choices=["off", "guided", "unguided", "compare"], default="off",
                        help="opt-in bounded advisory history search; compare uses equal per-arm budgets")
    parser.add_argument("--exclude-prefix", action="append", default=[], help="case partition covered by another action")
    parser.add_argument("--skip", action="append", default=[], help="exact documented gate exception")
    parser.add_argument("--run-skipped", action="store_true", help="explicitly execute documented gate exceptions")
    parser.add_argument("--seeds", type=int, default=1)
    parser.add_argument("--from-seed", "--seed", dest="from_seed", type=int, default=os.environ.get("PULSEBEAM_SIM_SEED"))
    parser.add_argument("--jobs", type=int, default=1 if "TEST_TMPDIR" in os.environ else min(16, os.cpu_count() or 1))
    parser.add_argument("--show-output", action="store_true", help="emit complete grouped traces, including successes")
    parser.add_argument("--discovery-timeout", type=float, default=30, help="host-second deadline per discovery process")
    parser.add_argument("--case-timeout", type=float, default=600, help="host-second deadline per isolated case")
    args = parser.parse_args()
    # Preserve scalar selection for individual cases and existing gate owners.
    if not args.filter:
        args.filter = ""
    elif len(args.filter) == 1:
        args.filter = args.filter[0]
    elif args.replay_bundle:
        parser.error("--replay-bundle restores its own selection")
    # Validate ordinary invocations before creating evidence, as before.
    def validate():
        if any(not math.isfinite(value) or value <= 0 for value in [args.discovery_timeout, args.case_timeout]):
            parser.error("host deadlines must be finite and positive")
        if args.history_search != "off" and args.seeds != 1:
            parser.error("advisory history search requires exactly one seed per invocation")
        if args.seeds < 1 or args.jobs < 1:
            parser.error("--seeds and --jobs must be positive")
        if args.from_seed is not None and not (0 <= args.from_seed <= args.from_seed + args.seeds - 1 < 2**64):
            parser.error("seed window must fit an unsigned 64-bit integer")
    validate()
    bundle = None
    started = time.perf_counter()
    try:
        bundle = Bundle(args)
        bundle.prepare(args)
        validate()
        result = execute(args, bundle)
        timings = bundle.manifest.setdefault("timings", {})
        timings["discovery_wall_seconds"] = sum(item["wall_seconds"] for item in bundle.manifest["discovery"])
        timings["runner_wall_seconds"] = time.perf_counter() - started
        bundle.save()
        print("[simulation-timing] " + " ".join(f"{key}={value:.3f}" for key, value in timings.items()), flush=True)
        return result
    except (OSError, ValueError, KeyError, TypeError) as error:
        if bundle:
            bundle.infrastructure_error(error)
        else:
            print(f"[simulation-infrastructure] FAIL: unable to create required evidence root: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
