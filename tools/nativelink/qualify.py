#!/usr/bin/env python3
"""Measure the shared-host candidate outside CI and validate the rollout decision."""

import argparse
from collections import Counter
import concurrent.futures
from contextlib import contextmanager, nullcontext
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
import xml.etree.ElementTree as ET

import tls
from analyze import _ANSI, analyze
from qualification_metrics import CLOCK, SMALL, WEBRTC, benchmark_gate, capture, overlapping_operations, schedule
from resources import cache_budget, client_jobs, machine_budget
from siso_summary import summarize
from test_reapi_integration import ports, wait_ready


ROLLOUT = re.compile(rb"(?m)^native_default=([01])$")
LLVM_OVERRIDE = b'''single_version_override(
    module_name = "toolchains_llvm",
    version = "1.10.0",
    patches = ["//tools:patches/toolchains-llvm-action-inputs.patch"],
    patch_strip = 1,
)
'''
LLVM_PATCH = "tools/patches/toolchains-llvm-action-inputs.patch"
EDIT_PATHS = {"clock": "crates/pulsebeam-clock/src/lib.rs", "webrtc": "crates/pulsebeam-libwebrtc-sys/gn/runtime.cc"}


def git(root, *args):
    return subprocess.check_output(["git", "-C", root, *args])


def tracked(root):
    return sorted({os.fsdecode(name) for name in git(root, "ls-files", "-z").split(b"\0") if name})


def documentation(name):
    return (name.startswith("docs/") and name.endswith(".md")) or Path(name).name == "README.md"


def rollout(contents):
    matches = list(ROLLOUT.finditer(contents))
    if len(matches) != 1:
        raise ValueError("expected exactly one native_default switch in bazel")
    return int(matches[0][1])


def content_identity(root, *, edits=None, llvm="candidate"):
    changes = edits or {}
    digest = hashlib.sha256(b"pulsebeam-native-qualification-v1\0")
    names = tracked(root)
    for name in names:
        if documentation(name) or (llvm != "candidate" and name == LLVM_PATCH):
            continue
        desc = (root / name).lstat()
        if stat.S_ISREG(desc.st_mode):
            tag = b"x" if desc.st_mode & 0o100 else b"f"
            data = (root / name).read_bytes()
        elif stat.S_ISLNK(desc.st_mode):
            tag = b"l"
            data = os.fsencode(os.readlink(root / name))
        else:
            raise ValueError(f"unsupported tracked path: {root / name}")
        if name == "bazel":
            rollout(data)
            data = ROLLOUT.sub(b"native_default=0", data)
        if name in changes:
            suffix = changes[name].encode("ascii")
            if not data.endswith(suffix):
                raise ValueError(f"unrecorded edit in {root / name}")
            data = data[:-len(suffix)]
        if name == "MODULE.bazel" and llvm == "projected":
            if data.count(LLVM_OVERRIDE) != 1 or not (root / LLVM_PATCH).is_file():
                raise ValueError("candidate does not contain the exact approved LLVM override")
            data = data.replace(LLVM_OVERRIDE, b"")
        if name == "MODULE.bazel" and llvm == "stock" and (LLVM_OVERRIDE in data or (root / LLVM_PATCH).exists()):
            raise ValueError("stock checkout still has the LLVM override or patch")
        digest.update(os.fsencode(name) + b"\0" + tag + len(data).to_bytes(8, "big") + data)
    if not changes.keys() <= set(names):
        raise ValueError(f"untracked edited paths in {root}")
    if git(root, "ls-files", "--others", "--exclude-standard", "-z"):
        raise ValueError(f"untracked content in {root}")
    return digest.hexdigest()


def workspace_head(root, *, detached=False):
    if Path(os.fsdecode(git(root, "rev-parse", "--show-toplevel").rstrip(b"\n"))).resolve() != root:
        raise ValueError(f"not a checkout root: {root}")
    if detached and git(root, "rev-parse", "--abbrev-ref", "HEAD").strip() != b"HEAD":
        raise ValueError(f"qualification requires a detached worktree: {root}")
    return git(root, "rev-parse", "HEAD").decode("ascii").strip()


def pressure():
    totals = {}
    for resource in ("cpu", "memory", "io"):
        for line in Path(f"/proc/pressure/{resource}").read_text().splitlines():
            state, *fields = line.split()
            totals[f"{resource}_{state}"] = int(dict(x.split("=") for x in fields)["total"])
    return totals


def delta(before, after):
    if before.keys() != after.keys() or any(after[key] < value for key, value in before.items()):
        raise ValueError("incomparable PSI samples")
    return {key: after[key] - value for key, value in before.items()}


def artifact_manifest(bep, output, target, artifact_root):
    status = []
    expected_runs = 0
    for line in bep.read_text().splitlines():
        event = json.loads(line)
        if "testSummary" in event:
            status.append(event["testSummary"].get("overallStatus"))
        if "testResult" in event and event["id"]["testResult"]["label"] == target:
            expected_runs += 1
    if status != ["PASSED"] or not expected_runs:
        raise ValueError(f"expected passing BEP results for {target}, got {status}")
    # A remote BEP URI can be bytestream:// even when Bazel materialized it.
    package, name = target.removeprefix("//").split(":", 1)
    bazel_out = output / "execroot/_main/bazel-out"
    artifacts = {}
    for kind in ("test.xml", "test.log"):
        candidates = sorted(bazel_out.glob(f"*/testlogs/{package}/{name}/**/{kind}"))
        if len(candidates) != expected_runs or not all(p.is_file() for p in candidates):
            raise ValueError(f"expected {expected_runs} materialized {kind} files, got {len(candidates)}")
        paths = []
        for source in candidates:
            destination = artifact_root / source.relative_to(bazel_out)
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, destination)
            paths.append(str(destination))
        artifacts[kind] = paths
    return artifacts


def testcases(paths):
    return sorted([suite.attrib.get("classname", ""), suite.attrib["name"],
                   next((sub.tag for sub in suite if sub.tag in {"error", "failure", "skipped"}), "passed")]
                  for path in paths for suite in ET.parse(path).iter("testcase"))


def profile_phases(profile):
    with gzip.open(profile, "rt") as stream:
        data = json.load(stream)
    # Build phases are single wall-clock marks, not summed per-thread slices.
    return {event["name"]: event["ts"] for event in data["traceEvents"] if event.get("cat") == "build phase marker"}


def follow_siso(output, retained, done):
    root = "execroot/_main"
    logs = "bazel-out/*/bin/crates/pulsebeam-libwebrtc-sys/gn_native/*/webrtc-gn-*/out/Default/siso.INFO"
    positions = {}
    while True:
        for execroot in [output / root, *output.glob("sandbox/linux-sandbox/*/" + root)]:
            for candidate in execroot.glob(logs):
                try:
                    with candidate.open("rb") as source:
                        inode = os.fstat(source.fileno()).st_ino
                        key = (candidate, inode)
                        dest, offset = positions.get(key, (retained / f"siso-{len(positions)}.INFO", 0))
                        source.seek(offset)
                        data = source.read()
                        if data:
                            with dest.open("ab") as out:
                                out.write(data)
                        positions[key] = (dest, source.tell())
                except (FileNotFoundError, NotADirectoryError):
                    continue
        if done.wait(0.25):
            break


def client(worktree, scratch, retained, target, common, flags, timeout, barrier=None, analysis=False):
    output = scratch / "output"
    if output.exists():
        raise ValueError(f"output base is not fresh: {output}")
    retained.mkdir(parents=True, mode=0o700)
    scratch.mkdir(parents=True, mode=0o700)
    profile = retained / "profile.json.gz"
    bep = retained / "bep.jsonl"
    streams = ["./bazel", "--batch", "--nosystem_rc", "--nohome_rc", f"--output_base={output}"]
    streams += ["build", "--nobuild"] if analysis else ["test", "--test_output=errors"]
    if not analysis:
        streams.append(f"--execution_log_json_file={retained / 'spawns.json'}")
    streams += ["--color=no", "--curses=no", "--noshow_progress", "--symlink_prefix=/", "--remote_download_outputs=toplevel",
                f"--profile={profile}", f"--build_event_json_file={bep}", *common, *flags, target]
    env = os.environ | {"PULSEBEAM_NATIVELINK_AUTOSTART": "0"}
    begun = pressure()
    loads = os.getloadavg()
    done = threading.Event()
    with concurrent.futures.ThreadPoolExecutor(max_workers=1) as capture_pool:
        monitor = capture_pool.submit(follow_siso, output, retained, done) if target == WEBRTC and not analysis else None
        try:
            if barrier is not None:
                barrier.wait(timeout=15)
            with (retained / "client.log").open("w") as log:
                start = time.monotonic()
                try:
                    process = subprocess.run(streams, cwd=worktree, env=env, stdout=log, stderr=subprocess.STDOUT, timeout=timeout)
                    exit_code = process.returncode
                except subprocess.TimeoutExpired:
                    exit_code = None
                end = time.monotonic()
        finally:
            done.set()
            if monitor is not None:
                monitor.result()
    result = {"argv": streams, "worktree": str(worktree), "output_base": str(output), "target": target,
              "wall_seconds": end - start, "start": start, "end": end, "returncode": exit_code,
              "load_at_start": loads, "pressure_total_us": delta(begun, pressure()), "timed_out": exit_code is None,
              "logs": str(retained)}
    try:
        result["phases_us"] = profile_phases(profile)
    except (OSError, EOFError, ValueError) as error:
        result["profile_error"] = str(error)
    if exit_code == 0 and not analysis:
        try:
            artifacts = artifact_manifest(bep, output, target, retained / "test-artifacts")
            result.update({"artifacts": artifacts, "xml_materialized": bool(artifacts.get("test.xml")),
                           "log_materialized": bool(artifacts.get("test.log")),
                           "artifact_sha256": {path: hashlib.sha256(Path(path).read_bytes()).hexdigest()
                                               for paths in artifacts.values() for path in paths},
                           "testcases": testcases(artifacts.get("test.xml", []))})
        except (OSError, ValueError, ET.ParseError) as error:
            result["artifact_error"] = str(error)
    return result


def wave(worktrees, scratch, retained, targets, common, flags, timeout, analysis=False):
    barrier = threading.Barrier(len(targets))
    start = pressure()
    with concurrent.futures.ThreadPoolExecutor(max_workers=len(targets)) as pool:
        jobs = [pool.submit(client, tree, scratch / str(i), retained / str(i), target, common, options, timeout, barrier, analysis)
                for i, (tree, target, options) in enumerate(zip(worktrees, targets, flags, strict=True))]
        clients = [job.result() for job in jobs]
    return {"clients": clients, "wall_seconds": max(row["end"] for row in clients) - min(row["start"] for row in clients),
            "pressure_total_us": delta(start, pressure())}


def sample_id(family, index, mode):
    return f"{family}-{index:02d}-{mode}"


def edit_map(family, index, target):
    names = ["webrtc"] if target == WEBRTC else ["clock"]
    return {EDIT_PATHS[name]: f"\n// pulsebeam qualification {family} {index:02d}\n" for name in names}


def verify_checkouts(workspace, scope, anchor, base_head=None):
    base_head = base_head or workspace_head(workspace)
    stock_identity = content_identity(workspace, llvm="projected")
    identities = {}
    used = set()

    def acquire(value, mode, edits=None):
        tree = Path(value).expanduser().resolve(strict=True)
        if tree == workspace or tree in used or workspace_head(tree, detached=True) != base_head:
            raise ValueError(f"benchmark checkout must be a distinct detached worktree from {base_head}: {tree}")
        used.add(tree)
        kind = "stock" if mode == "stock" else "candidate"
        fingerprint = content_identity(tree, edits=edits, llvm=kind)
        if fingerprint != (stock_identity if kind == "stock" else anchor):
            raise ValueError(f"content drift in {tree}")
        identities[str(tree)] = {"head": base_head, "content": fingerprint, "llvm": kind, "edits": edits or {}}
        return tree

    base = {mode: tuple(acquire(tree, mode) for tree in scope["worktrees"][mode]) for mode in ("local", "native", "stock")}
    if tuple(map(len, base.values())) != (2, 2, 1):
        raise ValueError("scope requires two local, two NativeLink, and one stock detached worktree")
    edits = {}
    for family, i, modes, targets in schedule():
        if not family.startswith("edit-") or family in scope.get("not_run", {}):
            continue
        for mode in modes:
            key = sample_id(family, i, mode)
            edits[key] = tuple(acquire(tree, mode, edit_map(family, i, target))
                               for tree, target in zip(scope["edit_worktrees"][key], targets, strict=True))
    return base, edits, identities


def logical_tiers(state):
    def tier(path):
        entries = [p.stat(follow_symlinks=False) for p in path.glob("d2/*")]
        return {"objects": len(entries), "logical_bytes": sum(x.st_size for x in entries)}

    names = ("cas/content", "worker-cas/content", "worker-cas/content.exec", "ac/content")
    return {name: tier(state / name) for name in names}


@contextmanager
def foreground(workspace, tools, state, credentials, log_path, cpu, memory, cache):
    state.mkdir(mode=0o700, exist_ok=True)
    reapi, worker = ports()
    server = workspace / "tools/nativelink/server.py"
    command = [sys.executable, str(server), "--binary", str(tools["binary"]),
               "--host-bin-file", str(tools["host_file"]), "--runtime-root-file", str(tools["runtime_file"]),
               "--state", str(state), "--reapi-port", str(reapi), "--worker-port", str(worker),
               "--cpu", str(cpu), "--memory-kb", str(memory), "--cache-bytes", str(cache), "--tls-dir", str(credentials)]
    start = time.monotonic()
    with log_path.open("w+") as log:
        process = subprocess.Popen(command, cwd=state, env=os.environ | {"RUST_LOG": "info"}, stdout=log, stderr=subprocess.STDOUT)
        try:
            wait_ready(process, (reapi, worker))
            context = tls.client_context(credentials)
            cert = tls.server_certificate(credentials)
            for listen in (reapi, worker):
                tls.verify_http2(listen, context, cert)
            ready_seconds = time.monotonic() - start
            endpoint = f"grpcs://127.0.0.1:{reapi}"
            native = ["--config=nativelink", f"--remote_executor={endpoint}", f"--remote_cache={endpoint}",
                      f"--tls_certificate={credentials / tls.CA}", f"--tls_client_certificate={credentials / tls.CLIENT_CERT}",
                      f"--tls_client_key={credentials / tls.CLIENT_KEY}",
                      f"--remote_default_exec_properties=pulsebeam-host-tools={tools['host']}",
                      f"--remote_default_exec_properties=pulsebeam-runtime={tools['runtime']}"]
            prefix = "--//crates/pulsebeam-libwebrtc-sys:"
            native += [prefix + f"reapi={endpoint}", prefix + f"reapi_tls_dir={credentials}", prefix + f"reapi_runtime={tools['runtime']}"]
            yield {"flags": native, "state": state, "log": log_path, "ready_seconds": ready_seconds,
                   "pid": process.pid, "cpu": cpu, "memory_kb": memory, "cache_bytes_per_tier": cache}
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=8)


def prepare_tools(workspace, scratch, retained, common, timeout):
    base = scratch / "provision"
    command = ["./bazel", "--batch", "--nosystem_rc", "--nohome_rc", f"--output_base={base}", "build",
               "--config=local", "--disk_cache=", "--symlink_prefix=/", *common,
               "//tools/nativelink:server", "@contract_test_tools//:bin/openssl"]
    log_path = retained / "provision.log"
    start = time.monotonic()
    with log_path.open("w") as log:
        p = subprocess.run(command, cwd=workspace, check=True, stdout=log, stderr=subprocess.STDOUT, timeout=timeout,
                           env=os.environ | {"PULSEBEAM_NATIVELINK_AUTOSTART": "0"})
    base = base / "external"
    tools = {"binary": base / "+http_archive+nativelink/nativelink",
             "host_file": base / "+webrtc+webrtc_host/host-bin",
             "runtime_file": base / "+os_inputs+host_runtime/runtime-root",
             "openssl": base / "+test_tools+contract_test_tools/bin/openssl"}
    tools = {name: path.resolve(strict=True) for name, path in tools.items()}
    tools["host"] = tools["host_file"].read_text().strip()
    tools["runtime"] = tools["runtime_file"].read_text().strip()
    return tools, {"argv": command, "wall_seconds": time.monotonic() - start, "returncode": p.returncode, "log": str(log_path)}


def json_records(path):
    decoder = json.JSONDecoder()
    with path.open() as stream:
        contents = ""
        while chunk := stream.read(65536):
            contents += chunk
            offset = 0
            while offset < len(contents):
                while offset < len(contents) and contents[offset].isspace():
                    offset += 1
                if offset == len(contents):
                    break
                try:
                    value, offset = decoder.raw_decode(contents, offset)
                except json.JSONDecodeError:
                    break
                else:
                    yield value
            contents = contents[offset:]
        if contents.strip():
            raise ValueError(f"incomplete Bazel execution log: {path}")


def spawns(path):
    executions, runners = Counter(), Counter()
    properties = {}
    for row in json_records(path):
        runner = row.get("runner", "unknown")
        runners[runner] += 1
        if row.get("cacheHit", False) or not row.get("cacheable", False):
            continue
        if runner == "remote":
            digest = row.get("digest", {})
            if digest.get("hash"):
                ref = f"{digest['hash']}/{digest.get('sizeBytes', 0)}"
                platform = row.get("platform") or {}
                properties[ref] = {p["name"]: p["value"] for p in platform.get("properties", [])}
        elif runner not in ("unknown", "internal"):
            executions[runner] += 1
    return {"runners": dict(runners), "local_cacheable_starts": sum(executions.values()), "remote_properties": properties}


def collect_evidence(result, native, worker_log):
    executed = {}
    bytestream = Counter()
    duplicate = 0
    remote_actions = []
    local_starts = 0
    nested = []
    for row in result["clients"]:
        logs = Path(row["logs"])
        spawned = spawns(logs / "spawns.json")
        row["bazel"] = spawned
        local_starts += spawned["local_cacheable_starts"]
        executed.update(spawned["remote_properties"])
        siso_logs = sorted(logs.glob("siso-*.INFO"))
        if siso_logs:
            row["siso"] = [summarize(p.read_text(errors="replace").splitlines()) for p in siso_logs]
        if row["target"] == WEBRTC:
            nested.append(siso_logs)
        if not native:
            continue
        rpc = capture(logs / "reapi.grpc")
        row["reapi"] = {k: v for k, v in rpc.items() if k not in ("uploads", "execute")}
        row["reapi"].update({"upload_bytes": sum(rpc["uploads"].values()), "execute_digests": len(rpc["execute"])})
        remote_actions.append(rpc["execute"])
        duplicate += sum(min(n, bytestream[digest]) for digest, n in rpc["uploads"].items())
        bytestream.update(rpc["uploads"])

    telemetry = {"bytestream_upload_bytes": sum(bytestream.values()), "duplicate_upload_bytes_lower_bound": duplicate}
    if not native:
        if not nested:
            telemetry["cacheable_starts"] = local_starts
        return telemetry

    worker = analyze(worker_log)
    tiers = logical_tiers(native["state"])
    telemetry.update({"worker": worker, "worker_starts": worker["starts"], "store_tiers": tiers,
                      "logical_tier_bytes": sum(x["logical_bytes"] for name, x in tiers.items() if name != "ac/content"),
                      "reservations": {k: native[k] for k in ("cpu", "memory_kb", "cache_bytes_per_tier")}})
    joined = overlapping_operations(*remote_actions) if len(remote_actions) == 2 else set()
    telemetry["joined_execute_operations"] = sorted(joined)
    # Client operation names are not worker-internal IDs. Reconcile their
    # counts only for Bazel-only waves with complete, successful lifecycles.
    reservations = {}
    remote_starts = {}
    cacheable = set()
    for calls in remote_actions:
        for digest, requests in calls.items():
            for request in requests:
                if not request["completed"] or request["cached"]:
                    continue
                for op in request["executing"]:
                    if op in remote_starts and remote_starts[op] != digest:
                        raise ValueError("REAPI operation names more than one digest")
                    remote_starts[op] = digest
                    if not request["skip_cache"]:
                        cacheable.add(op)
                    props = executed.get(digest, {})
                    if props.get("cpu_count", "").isdigit() and props.get("memory_kb", "").isdigit():
                        reservations[op] = (int(props["cpu_count"]), int(props["memory_kb"]))
    telemetry["bazel_execute_operations"] = remote_starts
    if (not nested and len(remote_starts) == worker["starts"] == worker["completions"]
            and not any(worker["diagnostics"].values()) and not worker["nonzero_exits"]
            and not worker["incomplete_operation_ids"] and not worker["unmatched_completion_operation_ids"]):
        telemetry.update(cacheable_starts=local_starts + len(cacheable),
                         joined_worker_operations=len(joined & cacheable))
        if remote_starts.keys() == reservations.keys():
            peak = worker["peak_simultaneous_executing"]
            cpu, mem = map(max, zip(*reservations.values(), strict=True)) if reservations else (0, 0)
            telemetry.update(within_reservations=peak * cpu <= native["cpu"] and peak * mem <= native["memory_kb"],
                             reservation_upper_bound={"cpu": peak * cpu, "memory_kb": peak * mem})
    return telemetry


class Measurement:
    def __init__(self, workspace, scope, scratch, retained, report, path, worktrees, edits):
        self.workspace = workspace
        self.scope = scope
        self.scratch = scratch
        self.retained = retained
        self.report = report
        self.path = path
        self.worktrees = worktrees
        self.edits = edits
        self.cpu, self.memory = machine_budget()
        self.cache = cache_budget(scratch)
        self.deadline = time.monotonic() + scope.get("deadline_seconds", 3250)
        self.common = [f"--jobs={client_jobs(self.cpu)}"]
        self.common += [f"--override_repository={key}={Path(value).resolve(strict=True)}"
                        for key, value in scope.get("preseeded_repositories", {}).items()]
        self.report["host"] = {"uname": list(os.uname()), "affinity": sorted(os.sched_getaffinity(0)),
                               "load": os.getloadavg(), "cpu": self.cpu, "memory_kb": self.memory,
                               "cache_bytes_per_tier": self.cache, "jobs": client_jobs(self.cpu)}
        self.report["common_options"] = self.common

    def time_left(self, limit):
        return min(limit, max(0, self.deadline - time.monotonic()))

    def store(self):
        tls.atomic_write_private(self.path, json.dumps(self.report, indent=2, sort_keys=True, allow_nan=False) + "\n")

    def service(self, name, state):
        return foreground(self.workspace, self.tools, state, self.credentials, self.retained / f"{name}.native.log",
                          self.cpu, self.memory, self.cache)

    def case(self, name, mode, targets, disk, *, svc=None, analysis=False, preprovision=False, reason=None):
        result = {"id": name, "mode": mode, "targets": list(targets)}
        if reason:
            result["not_run"] = reason
            return result
        timeout = self.time_left(self.scope.get("webrtc_timeout_seconds", 800) if WEBRTC in targets else 240)
        if timeout < 10:
            result["not_run"] = "declared measurement time budget exhausted"
            return result
        log_root = self.retained / name
        if disk is not None:
            disk.mkdir(mode=0o700, exist_ok=True)
        result["disk_cache"] = str(disk) if disk is not None else None
        flags = [f"--disk_cache={disk or ''}"]
        # Pre-provision repository/toolchain analysis without starting a remote service or compiling actions.
        flags += ["--config=local"] if svc is None else svc["flags"]
        paths = self.edits.get(name, self.worktrees[mode])[:len(targets)]
        result["edits"] = {str(p): self.report["checkouts"][str(p)]["edits"] for p in paths}
        result["provenance"] = "repository-preseed" if preprovision else "separate-seed" if name.startswith("warm-") else "fresh-output-base"
        try:
            opts = [flags + ([f"--remote_grpc_log={log_root / str(i) / 'reapi.grpc'}"] if svc else []) for i in range(len(paths))]
            offset = svc["log"].stat().st_size if svc is not None else 0
            # Bazel leaves read-only directories in local runfiles trees.
            # TemporaryDirectory resets their permissions without following symlinks.
            with tempfile.TemporaryDirectory(prefix=f"{name}-", dir=self.scratch) as scratch:
                result.update(wave(paths, Path(scratch), log_root, targets, self.common, opts, timeout, analysis=analysis))
            if not analysis and all(c["returncode"] == 0 for c in result["clients"]):
                worker_log = ""
                if svc is not None:
                    with svc["log"].open("rb") as stream:
                        stream.seek(offset)
                        worker_log = stream.read().decode(errors="replace")
                    (log_root / "worker.log").write_text(worker_log)
                    clean = _ANSI.sub("", worker_log)
                    result["authenticated"] = "exec_enabled: true" in clean and "capabilities_server::get_capabilities" in clean
                result["telemetry"] = collect_evidence(result, svc, worker_log)
        except (OSError, ValueError, RuntimeError) as error:
            result["error"] = str(error)
        return result

    def cold(self, family, index, mode, targets):
        name = sample_id(family, index, mode)
        reason = self.scope.get("not_run", {}).get(family)
        if self.time_left(100) < 10:
            reason = reason or "declared measurement time budget exhausted"
        if reason is not None:
            self.report["samples"][name] = self.case(name, mode, targets, None, reason=reason)
            return
        try:
            with tempfile.TemporaryDirectory(prefix=f"{name}-stores-", dir=self.scratch) as stores:
                stores = Path(stores)
                # LLVM pairs differ only in the action inputs and start with empty NativeLink stores.
                disk = None if family == "llvm" else stores / "disk"
                service = self.service(name, stores / "native") if mode != "local" else nullcontext()
                with service as svc:
                    row = self.case(name, mode, targets, disk, svc=svc)
                    if svc is not None:
                        row["service_ready_seconds"] = svc["ready_seconds"]
        except (OSError, ValueError, RuntimeError) as error:
            row = {"id": name, "mode": mode, "targets": list(targets), "error": f"isolated stores or service: {error}"}
        self.report["samples"][name] = row
        print(f"{name}: {row.get('wall_seconds', row.get('not_run', row.get('error')))}", flush=True)
        self.store()

    def seed_and_warm(self, matrix):
        # The one cold WebRTC reference per profile is also its warm seed. Do not rebuild it cold again for warm waves.
        warm_disk = {mode: self.scratch / f"warm-{mode}.disk" for mode in ("local", "native")}
        state = self.scratch / "warm-native.state"
        with self.service("warm-native", state) as native:
            reference = self.report["samples"]
            service = {"local": None, "native": native}
            seeds = self.report["seeds"]
            seeded = set()
            for family, i, modes, targets in matrix:
                if not family.startswith(("warm-", "edit-")):
                    continue
                owner = "webrtc" if family.startswith("edit-") else family.removeprefix("warm-")
                if owner not in seeded:
                    # The cold WebRTC pair doubles as the seed for warm and edit waves.
                    for mode in ("local", "native"):
                        target = targets[0]
                        if owner == "webrtc":
                            name = sample_id("cold-webrtc", 0, mode)
                            reason = self.scope.get("not_run", {}).get("cold-webrtc")
                            reference[name] = self.case(name, mode, (WEBRTC,), warm_disk[mode], svc=service[mode], reason=reason)
                        else:
                            name = f"seed-{owner}-{mode}"
                            seeds[name] = self.case(name, mode, (target,), warm_disk[mode], svc=service[mode])
                        self.store()
                    seeded.add(owner)
                for mode in modes:
                    name = sample_id(family, i, mode)
                    reason = self.scope.get("not_run", {}).get(family)
                    if owner == "webrtc":
                        seed = reference[sample_id("cold-webrtc", 0, mode)]
                    else:
                        seed = seeds[f"seed-{owner}-{mode}"]
                    if seed.get("error") or not seed.get("clients") or any(c.get("returncode") != 0 for c in seed["clients"]):
                        reason = reason or f"no passing seed: {seed['id']}"
                    row = self.case(name, mode, targets, warm_disk[mode], svc=service[mode], reason=reason)
                    row["seed"] = seed["id"]
                    reference[name] = row
                    print(f"{name}: {row.get('wall_seconds', row.get('not_run', row.get('error')))}", flush=True)
                    self.store()

    def run(self):
        # Package/checkout provisioning is separate from any sampled cache miss.
        tools, provisioning = prepare_tools(self.worktrees["native"][0], self.scratch, self.retained, self.common, self.time_left(400))
        self.tools = tools
        self.report["provisioning"] = provisioning
        self.report["tools"] = {name: str(value) for name, value in tools.items()}
        previous_path = os.environ.get("PATH", os.defpath)
        os.environ["PATH"] = str(tools["openssl"].parent) + os.pathsep + previous_path
        try:
            started = time.monotonic()
            self.credentials = tls.prepare(self.scratch / "tls")
            self.report["credential_provision_seconds"] = time.monotonic() - started
        finally:
            os.environ["PATH"] = previous_path
        # Start with LLVM so a known-invalid WebRTC comparison cannot consume its evidence budget.
        for target, owner in ((SMALL, "small"), (CLOCK, "clock"), (WEBRTC, "webrtc")):
            kind = f"analysis-{owner}-local"
            self.report["analysis"][kind] = self.case(kind, "local", (target,), None, analysis=True, preprovision=True)
            self.store()
        self.report["analysis"]["analysis-clock-stock"] = self.case("analysis-clock-stock", "stock", (CLOCK,), None, analysis=True, preprovision=True)
        self.store()
        matrix = list(schedule())
        for family, i, modes, targets in sorted(matrix, key=lambda row: 0 if row[0] == "llvm" else 1):
            if family in ("llvm", "cold-clock", "cold-clock-wave"):
                for mode in modes:
                    self.cold(family, i, mode, targets)
        self.seed_and_warm(matrix)


def validate_scope(scope):
    families = {family for family, _, _, _ in schedule()}
    if scope.get("version") != 1 or set(scope) - {"version", "worktrees", "edit_worktrees", "not_run",
                                                 "preseeded_repositories", "deadline_seconds", "webrtc_timeout_seconds"}:
        raise ValueError("unrecognized qualification scope schema")
    for family, reason in scope.get("not_run", {}).items():
        if family not in families or not isinstance(reason, str) or not reason.strip():
            raise ValueError("not_run requires a scheduled family and an explicit reason")
    repos = set(scope.get("preseeded_repositories", {}))
    if repos - {"+webrtc+webrtc_upstream", "+native+llvm_toolchain_llvm"}:
        raise ValueError("only the identical pinned WebRTC checkout and LLVM distribution may be preseeded by override")
    for key, maximum in (("deadline_seconds", 3400), ("webrtc_timeout_seconds", 1800)):
        if key in scope and (type(scope[key]) is not int or not 30 <= scope[key] <= maximum):
            raise ValueError(f"{key} must be in 30..{maximum}")


def decision(report):
    result = benchmark_gate(report["samples"])
    missing = []
    for owner in ("small", "clock", "webrtc"):
        row = report["analysis"].get(f"analysis-{owner}-local", {})
        if not row.get("clients") or row["clients"][0]["returncode"] != 0:
            missing.append(f"missing successful analysis-only profile for {owner}")
    if not report.get("provisioning") or report.get("credential_provision_seconds") is None:
        missing.append("managed provisioning or TLS bootstrap evidence missing")
    result["rollout_reasons"].extend(missing)
    result["qualified"] &= not missing
    return result


def measure(workspace, scope_path, output):
    if rollout((workspace / "bazel").read_bytes()) != 0:
        raise ValueError("measure with native_default=0; the check command validates any later qualified switch")
    scope_data = scope_path.read_bytes()
    scope = json.loads(scope_data)
    validate_scope(scope)
    anchor = content_identity(workspace)
    worktrees, edits, identities = verify_checkouts(workspace, scope, anchor)
    retained = Path(tempfile.mkdtemp(prefix="run-", dir=output.parent)).resolve()
    report = {"version": 1, "workspace": str(workspace), "baseline": identities[str(worktrees["stock"][0])],
              "candidate": workspace_head(workspace), "fingerprint": anchor, "checkouts": identities,
              "scope": str(scope_path), "scope_sha256": hashlib.sha256(scope_data).hexdigest(),
              "retained": str(retained), "samples": {}, "analysis": {}, "seeds": {}, "schedule": list(schedule())}
    for family, i, modes, targets in schedule():
        for mode in modes:
            name = sample_id(family, i, mode)
            report["samples"][name] = {"id": name, "mode": mode, "targets": list(targets),
                                       "not_run": scope.get("not_run", {}).get(family, "measurement not reached")}
    with tempfile.TemporaryDirectory(prefix="qualification-scratch-", dir=output.parent) as temporary:
        runner = Measurement(workspace, scope, Path(temporary), retained, report, output, worktrees, edits)
        runner.store()
        try:
            runner.run()
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
            report["stopped"] = str(error)
            for row in report["samples"].values():
                if row.get("not_run") == "measurement not reached":
                    row["not_run"] = f"measurement stopped: {error}"
        finally:
            report["decision"] = decision(report)
            runner.store()
    print(f"Report: {output}")
    print("NativeLink qualified for the default." if report["decision"]["qualified"] else "Keep NativeLink opt-in.")


def check(workspace, report_path, require_llvm, check_rollout):
    report = json.loads(report_path.read_text())
    if report.get("version") != 1 or report["workspace"] != str(workspace) or report["fingerprint"] != content_identity(workspace):
        raise ValueError("qualification report belongs to a different checkout or functional candidate")
    scope_data = Path(report["scope"]).read_bytes()
    if hashlib.sha256(scope_data).hexdigest() != report["scope_sha256"]:
        raise ValueError("qualification scope changed after measurement")
    scope = json.loads(scope_data)
    validate_scope(scope)
    _, _, identities = verify_checkouts(workspace, scope, report["fingerprint"], base_head=report["candidate"])
    if report["checkouts"] != identities:
        raise ValueError("qualification worktree identities changed after measurement")
    expected = list(schedule())
    if report["schedule"] != json.loads(json.dumps(expected)):
        raise ValueError("the counterbalanced measurement schedule in the report is not current")
    samples = report["samples"]
    sample_ids = {sample_id(family, i, mode) for family, i, modes, _ in expected for mode in modes}
    if sample_ids != set(samples):
        raise ValueError("qualification report has omitted or extra samples")
    retained = Path(report["retained"])
    for family, i, modes, targets in expected:
        for mode in modes:
            name = sample_id(family, i, mode)
            row = samples[name]
            if (row["id"], row["mode"], row["targets"]) != (name, mode, list(targets)):
                raise ValueError(f"sample does not match the prescribed schedule: {name}")
            for c in row.get("clients", ()):
                if c["worktree"] not in report["checkouts"] or not Path(c["logs"]).is_relative_to(retained):
                    raise ValueError(f"unanchored checkout or evidence path in {name}")
                for path, digest in c.get("artifact_sha256", {}).items():
                    artifact = Path(path).resolve(strict=True)
                    if not artifact.is_relative_to(retained) or hashlib.sha256(artifact.read_bytes()).hexdigest() != digest:
                        raise ValueError(f"test artifact drift in {name}: {path}")
    evaluated = decision(report)
    if evaluated != report.get("decision"):
        raise ValueError("qualification report decision does not match its evidence")
    if require_llvm and not evaluated["llvm_improved"]:
        raise ValueError("LLVM improvement was not proved: " + "; ".join(evaluated["llvm_reasons"]))
    enabled = bool(rollout((workspace / "bazel").read_bytes()))
    if (enabled and not evaluated["qualified"]) or (check_rollout and enabled != evaluated["qualified"]):
        raise ValueError("launcher default does not match the qualification decision")
    print("Qualified" if evaluated["qualified"] else "Keep opt-in")
    if not evaluated["qualified"]:
        for reason in dict.fromkeys(evaluated["rollout_reasons"]):
            print(f"  {reason}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    p = sub.add_parser("measure")
    p.add_argument("--workspace", type=Path, required=True)
    p.add_argument("--scope", type=Path, required=True)
    p.add_argument("--output", type=Path, required=True)
    p = sub.add_parser("check")
    p.add_argument("--workspace", type=Path, required=True)
    p.add_argument("--report", type=Path, required=True)
    p.add_argument("--require-llvm-improvement", action="store_true")
    p.add_argument("--check-rollout", action="store_true")
    args = parser.parse_args()
    workspace = args.workspace.resolve(strict=True)
    try:
        if args.action == "measure":
            if (os.uname().sysname, os.uname().machine) != ("Linux", "x86_64"):
                raise ValueError("NativeLink qualification requires Linux x86_64")
            output = args.output.resolve()
            if output.is_relative_to(workspace) or args.scope.resolve(strict=True).is_relative_to(workspace):
                raise ValueError("qualification scope and report must be outside the checkout")
            tls.private_directory(output.parent)
            os.umask(0o077)
            measure(workspace, args.scope.resolve(strict=True), output)
        else:
            check(workspace, args.report.resolve(strict=True), args.require_llvm_improvement, args.check_rollout)
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        parser.exit(1, f"NativeLink qualification: {error}\n")


if __name__ == "__main__":
    main()
