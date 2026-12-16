#!/usr/bin/env python3
"""Real mTLS REAPI smoke for Siso deduplication and Bazel test parity/cache reuse.

Pass --server, --binary, --host-bin-file, --runtime-root-file, --source-manifest
and --bazel (or set the corresponding REAPI_TEST_* environment variables).
Include server.py, config.py, resources.py, tls.py and analyze.py together in
runfiles. Pass --openssl to select the OpenSSL binary for the fixture; the
Bazel target supplies a pinned binary.

Requires Linux x86_64, unprivileged bubblewrap and /proc. Uses a temporary
service and caches. The nested Bazel resolves its built-in module dependencies
into a private repository cache. On failure, selected diagnostics are retained
under TEST_UNDECLARED_OUTPUTS_DIR or the system temporary directory.
"""

import argparse
from datetime import datetime, timedelta
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import ssl
import subprocess
import sys
import tempfile
import time
import traceback

import tls


STARTUP_TIMEOUT = 30
CLIENT_TIMEOUT = 75
STOP_TIMEOUT = 5
BAZEL_TIMEOUT = 90
ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
PEM = re.compile(r"-----BEGIN [^-]+-----.*?(?:-----END [^-]+-----|\Z)", re.S)
BAZEL_RULE = '''\
def _smoke(ctx):
    script = ctx.actions.declare_file("smoke.sh")
    ctx.actions.write(script, ctx.attr.program, is_executable = True)
    return DefaultInfo(executable = script)

smoke_test = rule(implementation = _smoke, test = True, attrs = {"program": attr.string()})
'''
ARTIFACT = b"authenticated REAPI smoke\n"
XML = b'<testsuite name="smoke" tests="1" failures="0"><testcase name="parity"/></testsuite>\n'


def arguments():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("server", "binary", "host-bin-file", "runtime-root-file", "source-manifest", "bazel"):
        env = "REAPI_TEST_" + name.upper().replace("-", "_")
        parser.add_argument("--" + name, default=os.environ.get(env),
                            required=not os.environ.get(env), type=Path)
    parser.add_argument("--openssl", type=Path)
    args = parser.parse_args()
    if args.openssl is not None:
        args.openssl = args.openssl.resolve(strict=True)
        os.environ["PATH"] = str(args.openssl.parent) + os.pathsep + os.defpath
    for name in ("server", "binary", "host_bin_file", "runtime_root_file", "source_manifest", "bazel"):
        path = getattr(args, name).resolve(strict=True)
        if not path.is_file():
            parser.error(f"{name} is not a file: {path}")
        setattr(args, name, path)
    # This local-only integration uses the same immutable checkout identity as
    # native_build, without restoring a recursive source-file dependency graph.
    args.siso = (args.source_manifest.parent / "checkout/src/third_party/siso/cipd/siso").resolve(strict=True)
    if not args.siso.is_file():
        parser.error(f"Siso is not a file: {args.siso}")
    return args


def ports():
    # Hold both reservations simultaneously, then release just before launch.
    # The server cannot inherit listeners, so ownership is checked before use.
    reservations = []
    try:
        while len(reservations) < 2:
            sock = socket.socket()
            sock.bind(("127.0.0.1", 0))
            if sock.getsockname()[1] in (50051, 50061):
                sock.close()
                continue
            reservations.append(sock)
        return [sock.getsockname()[1] for sock in reservations]
    finally:
        for sock in reservations:
            sock.close()


def owned_listeners(pid):
    """Only accept listeners owned by the exec'd server, never another service."""
    inodes = set()
    for fd in Path(f"/proc/{pid}/fd").iterdir():
        try:
            target = os.readlink(fd)
        except FileNotFoundError:
            continue
        if target.startswith("socket:[") and target.endswith("]"):
            inodes.add(target[8:-1])
    result = set()
    for line in Path(f"/proc/{pid}/net/tcp").read_text().splitlines()[1:]:
        fields = line.split()
        if fields[3] == "0A" and fields[9] in inodes:
            address, port = fields[1].split(":")
            if address == "0100007F":
                result.add(int(port, 16))
    return result


def wait_ready(server, selected):
    deadline = time.monotonic() + STARTUP_TIMEOUT
    while time.monotonic() < deadline:
        if server.poll() is not None:
            raise RuntimeError(f"NativeLink exited during startup: {server.returncode}")
        try:
            if set(selected) <= owned_listeners(server.pid):
                return
        except FileNotFoundError:
            pass
        time.sleep(0.1)
    raise TimeoutError("NativeLink did not acquire both loopback listeners")


def stop_group(process):
    if process is None:
        return
    # Each launched process has its own session. Also kill descendants when the
    # session leader has already exited, as clients may have spawned helpers.
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        process.wait(timeout=STOP_TIMEOUT)
    except subprocess.TimeoutExpired:
        pass
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    process.wait(timeout=STOP_TIMEOUT)


def check_tls(selected, tls_dir, other_tls):
    certificate = tls.server_certificate(tls_dir)
    authenticated = tls.client_context(tls_dir)
    unauthenticated = (
        tls.client_context(tls_dir, cert=False),
        tls.client_context(tls_dir, ca=other_tls / tls.CA),
        tls.client_context(other_tls, ca=tls_dir / tls.CA),
    )
    for port in selected:
        tls.verify_http2(port, authenticated, certificate)
        for context in unauthenticated:
            try:
                tls.verify_http2(port, context)
            except (ssl.SSLError, tls.TLSError, ConnectionResetError):
                continue
            raise AssertionError(f"NativeLink port {port} accepted an unauthenticated HTTP/2 client")


def prepare_client(root, name, host, runtime, siso, reapi_port, tls_dir):
    workspace = root / name
    out = workspace / "out" / "Default"
    config = out / "build/config/siso/main.star"
    config.parent.mkdir(parents=True)
    config.write_text(
        'load("@builtin//struct.star", "module")\n'
        'load("@builtin//encoding.star", "json")\n\n'
        'def init(ctx):\n'
        '    step_config = {"platforms": {"default": {"OSFamily": "Linux", '
        '"pulsebeam-host-tools": ' + json.dumps(str(host)) + ', '
        '"pulsebeam-runtime": ' + json.dumps(str(runtime)) + '}}, '
        '"rules": [{"name": "shared", "action": "cc", "remote": True, '
        '"use_system_input": True}]}\n'
        '    return module("config", step_config = json.encode(step_config), '
        'handlers = {}, filegroups = {})\n'
    )
    (out / "runtime_check.py").write_text(
        "import errno, json, os, shutil, socket, ssl, subprocess\n"
        "from pathlib import Path\n"
        "assert ssl.create_default_context().cert_store_stats()['x509_ca'] > 0, 'no CA roots'\n"
        "assert not any(name.startswith('RBE_tls_') for name in os.environ), 'credentials in remote environment'\n"
        f"assert os.readlink('/proc/self/ns/net') != {os.readlink('/proc/self/ns/net')!r}, 'host network namespace exposed'\n"
        "assert set(name for _, name in socket.if_nameindex()) == {'lo', 'pb0'}\n"
        "status = dict(line.split(':', 1) for line in Path('/proc/self/status').read_text().splitlines() if ':' in line)\n"
        "assert all(int(status[name].strip(), 16) == 0 for name in ('CapInh', 'CapPrm', 'CapEff', 'CapBnd', 'CapAmb'))\n"
        "assert status['NoNewPrivs'].strip() == '1'\n"
        "ip = '/usr/bin/ip'\n"
        "link = json.loads(subprocess.check_output([ip, '-j', 'address', 'show', 'pb0']))[0]\n"
        "assert 'UP' in link['flags'] and 'LOOPBACK' not in link['flags']\n"
        "assert {'192.0.2.1', 'fd00:7062::1'} <= {address['local'] for address in link['addr_info']}\n"
        "mutation = subprocess.run([ip, 'link', 'add', 'forbidden', 'type', 'dummy'], capture_output=True)\n"
        "assert mutation.returncode != 0 and b'permitted' in mutation.stderr, mutation\n"
        "for version in ('-4', '-6'):\n"
        "    assert json.loads(subprocess.check_output([ip, version, '-j', 'route', 'show', 'default'])) == []\n"
        "for family, address in ((socket.AF_INET, '203.0.113.1'), (socket.AF_INET6, '2001:db8::1')):\n"
        "    with socket.socket(family, socket.SOCK_DGRAM) as sock:\n"
        "        try:\n"
        "            sock.connect((address, 9))\n"
        "        except OSError as error:\n"
        "            assert error.errno in (errno.ENETUNREACH, errno.EHOSTUNREACH), error\n"
        "        else:\n"
        "            raise AssertionError('external route available')\n"
        "for family, address in ((socket.AF_INET, '127.0.0.1'), (socket.AF_INET6, '::1'), (socket.AF_INET, '192.0.2.1'), (socket.AF_INET6, 'fd00:7062::1')):\n"
        "    assert socket.getaddrinfo('localhost', 80, family, socket.SOCK_STREAM)\n"
        "    with socket.socket(family, socket.SOCK_DGRAM) as sock:\n"
        "        sock.settimeout(1)\n"
        "        sock.bind((address, 0))\n"
        "        sock.sendto(b'loopback', sock.getsockname())\n"
        "        assert sock.recv(8) == b'loopback'\n"
        "for name in ('curl', 'file', 'tar', 'xz'):\n"
        "    tool = shutil.which(name, path='/usr/bin:/bin')\n"
        "    assert tool, name + ' is missing'\n"
        "    subprocess.run([tool, '--version'], check=True, stdout=subprocess.DEVNULL)\n"
    )
    (out / "build.ninja").write_text(
        f"host = {host}\nrule cc\n"
        '  command = /bin/sh -c "${host}/python3 runtime_check.py && ${host}/sleep 8 && printf shared > result.txt"\n'
        "  description = CXX result.txt\n"
        "build result.txt: cc runtime_check.py\ndefault result.txt\n"
    )
    (out / "gn_logs.txt").write_text("use_remoteexec=true\nuse_reclient=false\n")
    (out / "build.ninja.d").write_text("build.ninja:\n")
    env = {"PATH": str(host), "HOME": str(workspace), "TMPDIR": str(root),
           "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8", "SISO_TELEMETRY": "0",
           "RBE_tls_ca_cert": str(tls_dir / tls.CA),
           "RBE_tls_client_auth_cert": str(tls_dir / tls.CLIENT_CERT),
           "RBE_tls_client_auth_key": str(tls_dir / tls.CLIENT_KEY)}
    command = [str(siso), "ninja", "-C", str(out),
               f"-reapi_address=127.0.0.1:{reapi_port}", "-reapi_instance=",
               "-strict_remote", "-local_jobs=1",
               "-remote_jobs=2", "result.txt"]
    return workspace, out, env, command


def client_evidence(info):
    digests = re.findall(r"\] ([0-9a-f-]{36}) digest: ([0-9a-f]{64}/\d+), skipCacheLookup:(\w+) opName: (\S+)", info)
    if len(digests) != 1 or digests[0][2] != "false":
        raise AssertionError(f"expected one cacheable remote action: {digests}")
    request, digest, _, operation = digests[0]
    # Siso logs this stage only after receiving a non-completed operation from
    # the server. A late completed-cache hit cannot satisfy this assertion.
    if not re.search(r"exec\.go:\d+\] " + re.escape(request) + r" operation stage: \w+ -> EXECUTING\b", info):
        raise AssertionError(f"request {request} never observed an executing operation")
    events = {}
    for kind in ("starts", "done"):
        matches = re.findall(
            r"^\s*I(\d{4}) (\d\d:\d\d:\d\d\.\d+)\s+\d+ "
            r"exec\.go:\d+\].*?operation " + kind + r": (\S+)", info, re.M)
        if len(matches) != 1 or matches[0][2] != operation:
            raise AssertionError(f"expected one matching operation {kind}: {matches}")
        events[kind] = datetime.strptime("2000" + matches[0][0] + " " + matches[0][1],
                                          "%Y%m%d %H:%M:%S.%f")
    return digest, events


def check_evidence(infos, server_log, analyze):
    clients = [client_evidence(info) for info in infos]
    if clients[0][0] != clients[1][0]:
        raise AssertionError(f"different action digests: {clients}")
    times = [events[kind] for _, events in clients for kind in ("starts", "done")]
    # Siso's glog timestamps omit the year. Handle the New Year boundary.
    if max(times) - min(times) > timedelta(days=180):
        times = [t + timedelta(days=366) if t.month == 1 else t for t in times]
    a_start, a_done, b_start, b_done = times
    if not (a_start < a_done and b_start < b_done and max(a_start, b_start) < min(a_done, b_done)):
        raise AssertionError(f"client operations did not overlap: {times}")
    check_executions(analyze, server_log, 1)
    return clients[0][0]


def check_executions(analyze, server_log, count):
    summary = analyze(server_log)
    if (summary["starts"] != count or summary["completions"] != count
            or summary["nonzero_exits"] or summary["incomplete_operation_ids"]
            or summary["unmatched_completion_operation_ids"] or any(summary["diagnostics"].values())):
        raise AssertionError(f"expected {count} successful worker executions: {summary}")


def bazel_spawns(path, tls_dir):
    # The JSON stream is not necessarily one physical line per spawn.
    remaining = path.read_text().strip()
    decoder = json.JSONDecoder()
    credential_names = (tls.CA, tls.CLIENT_CERT, tls.CLIENT_KEY, tls.SERVER_CERT, tls.SERVER_KEY)
    credential_hashes = [hashlib.sha256((tls_dir / name).read_bytes()).hexdigest() for name in credential_names]
    markers = (str(tls_dir), "RBE_tls_", "--tls_client_", "--tls_certificate", "-----BEGIN ",
               *credential_names, *credential_hashes)
    tests = []
    while remaining:
        spawn, end = decoder.raw_decode(remaining)
        remaining = remaining[end:].lstrip()
        action = json.dumps({key: spawn.get(key) for key in ("commandArgs", "environmentVariables", "inputs")})
        if any(marker in action for marker in markers):
            raise AssertionError("TLS credentials found in Bazel spawn metadata")
        if spawn.get("mnemonic") == "TestRunner":
            tests.append(spawn)
    if len(tests) != 1:
        raise AssertionError(f"expected one Bazel test spawn, got {len(tests)}")
    return tests[0]


def check_bazel(args, root, host, runtime, reapi_port, tls_dir, analyze):
    workspace = root / "bazel-workspace"
    workspace.mkdir()
    (workspace / "MODULE.bazel").write_text('module(name = "reapi_smoke")\n')
    (workspace / "smoke.bzl").write_text(BAZEL_RULE)
    program = (f"#!{host / 'bash'}\nset -eu\n"
               f"printf '%s' '{ARTIFACT.decode()}' > \"$TEST_UNDECLARED_OUTPUTS_DIR/artifact.txt\"\n"
               f"printf '%s' '{XML.decode()}' > \"$XML_OUTPUT_FILE\"\n")
    (workspace / "BUILD.bazel").write_text(
        'load(":smoke.bzl", "smoke_test")\n'
        f'smoke_test(name = "smoke", program = {json.dumps(program)})\n'
    )
    env = {"PATH": str(host), "HOME": str(root), "TMPDIR": str(root), "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8"}
    version = subprocess.check_output([str(args.bazel), "--version"], cwd=workspace, env=env,
                                      timeout=BAZEL_TIMEOUT, text=True).strip()
    pinned = (Path(__file__).absolute().parents[2] / ".bazelversion").read_text().strip()
    if version != f"bazel {pinned}":
        raise AssertionError(f"expected pinned Bazel {pinned}, got {version!r}")
    endpoint = f"grpcs://127.0.0.1:{reapi_port}"
    remote = [f"--remote_executor={endpoint}", f"--remote_cache={endpoint}", "--noremote_local_fallback",
              "--remote_download_outputs=toplevel", "--remote_download_regex=bazel-out/.*/testlogs/.*",
              f"--tls_certificate={tls_dir / tls.CA}",
              f"--tls_client_certificate={tls_dir / tls.CLIENT_CERT}", f"--tls_client_key={tls_dir / tls.CLIENT_KEY}",
              "--remote_default_exec_properties=OSFamily=Linux",
              f"--remote_default_exec_properties=pulsebeam-host-tools={host}",
              f"--remote_default_exec_properties=pulsebeam-runtime={runtime}"]
    local_outputs = None
    remote_digest = None
    # Fresh action/output bases rule out Bazel's local incremental cache. The
    # three batch clients can safely share the fixture's installation and repo cache.
    for mode, runner, starts in (("local", "local", 1), ("remote", "remote", 2), ("cached", "remote cache hit", 2)):
        strategy = "local" if mode == "local" else "remote"
        base = root / f"bazel-{mode}"
        exec_log = root / f"bazel-{mode}.json"
        command = [str(args.bazel), "--batch", "--ignore_all_rc_files", f"--output_user_root={root / 'bazel-user'}",
                   f"--output_base={base}", "test", f"--repository_cache={root / 'bazel-repo'}", "--repo_contents_cache=",
                   "--incompatible_autoload_externally=", f"--spawn_strategy={strategy}", "--test_strategy=standalone",
                   f"--execution_log_json_file={exec_log}", "--color=no", "--curses=no", "--symlink_prefix=/",
                   "--nozip_undeclared_test_outputs", "--test_output=errors", "--jobs=2"]
        if strategy == "remote":
            command.extend(remote)
        with (root / f"bazel-{mode}.log").open("w") as log:
            process = subprocess.Popen(command + ["//:smoke"], cwd=workspace, env=env,
                                       stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
            try:
                status = process.wait(timeout=BAZEL_TIMEOUT)
            finally:
                stop_group(process)
        if status:
            raise RuntimeError(f"Bazel {mode} exited: {status}")
        spawn = bazel_spawns(exec_log, tls_dir)
        observed = (spawn.get("runner"), spawn.get("cacheHit", False))
        if observed != (runner, mode == "cached"):
            raise AssertionError(f"Bazel {mode} unexpected test runner/cache hit: {observed}")
        if strategy == "remote":
            digest = spawn["digest"]
            if mode == "cached" and digest != remote_digest:
                raise AssertionError("Bazel cache lookup must match the executed test action digest")
            remote_digest = digest
        outputs = base / "execroot/_main/bazel-out"  # No convenience symlinks into the fixture workspace.
        xml, = outputs.glob("*/testlogs/smoke/test.xml")
        actual = (xml.parent / "test.outputs/artifact.txt").read_bytes(), xml.read_bytes()
        if mode == "local":
            local_outputs = actual
            if actual != (ARTIFACT, XML):
                raise AssertionError("local Bazel test did not produce the expected artifact and XML")
        elif actual != local_outputs:
            raise AssertionError(f"Bazel {mode} artifact/XML differ from local results")
        check_executions(analyze, (root / "server.log").read_text(), starts)
    digest_ref = f"{remote_digest['hash']}/{remote_digest['sizeBytes']}"
    print(f"PASS: Bazel {pinned} mTLS test executed once at {digest_ref}, then hit the backend cache; artifact/XML match local")


def run(args, root, credentials):
    host = Path(args.host_bin_file.read_text().strip())
    runtime = Path(args.runtime_root_file.read_text().strip())
    if not host.is_absolute() or not host.is_dir() or not re.fullmatch(r"[a-zA-Z0-9_./+\-]+", str(host)):
        raise ValueError(f"host-bin must name an absolute, shell-safe directory: {host}")
    # analyze.py is the maintained parser for the pinned NativeLink log format.
    sys.path.insert(0, str(args.server.parent))
    from analyze import analyze

    state = root / "state"
    state.mkdir(mode=0o700)
    tls_dir = tls.prepare(credentials / "tls")
    other_tls = tls.prepare(credentials / "other-tls")
    reapi_port, worker_port = ports()
    env = {"PATH": str(host), "HOME": str(root), "TMPDIR": str(root),
           "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8", "RUST_LOG": "info"}
    server_command = [sys.executable, str(args.server), "--binary", str(args.binary),
                      "--host-bin-file", str(args.host_bin_file),
                      "--runtime-root-file", str(args.runtime_root_file), "--state", str(state),
                      "--cpu", "2", "--memory-kb", str(2 * 1024**2),
                      "--reapi-port", str(reapi_port), "--worker-port", str(worker_port), "--tls-dir", str(tls_dir)]
    clients = [prepare_client(root, name, host, runtime, args.siso, reapi_port, tls_dir) for name in ("a", "b")]
    processes = []
    server = None
    try:
        with (root / "server.log").open("w") as log:
            server = subprocess.Popen(server_command, cwd=root, env=env, stdout=log,
                                      stderr=subprocess.STDOUT, start_new_session=True)
            wait_ready(server, (reapi_port, worker_port))
            check_tls((reapi_port, worker_port), tls_dir, other_tls)
            for name, (workspace, _, client_env, command) in zip(("a", "b"), clients):
                with (root / f"{name}.log").open("w") as client_log:
                    processes.append(subprocess.Popen(command, cwd=workspace, env=client_env,
                                                      stdout=client_log, stderr=subprocess.STDOUT,
                                                      start_new_session=True))
            deadline = time.monotonic() + CLIENT_TIMEOUT
            for process in processes:
                process.wait(timeout=max(0, deadline - time.monotonic()))
            if any(process.returncode != 0 for process in processes):
                raise RuntimeError(f"Siso exit codes: {[p.returncode for p in processes]}")
            if server.poll() is not None:
                raise RuntimeError(f"NativeLink exited: {server.returncode}")
            outputs = [(out / "result.txt").read_bytes() for _, out, _, _ in clients]
            if outputs != [b"shared", b"shared"]:
                raise AssertionError(f"unexpected output: {outputs}")
            infos = [(out / "siso.INFO").read_text() for _, out, _, _ in clients]
            server_log = ANSI.sub("", (root / "server.log").read_text())
            if "capabilities_server::get_capabilities" not in server_log or "exec_enabled: true" not in server_log:
                raise AssertionError("Siso did not get execution capabilities from the authenticated REAPI listener")
            digest = check_evidence(infos, server_log, analyze)

            workspace, out, client_env, command = prepare_client(root, "cached", host, runtime, args.siso, reapi_port, tls_dir)
            with (root / "cached.log").open("w") as client_log:
                cached = subprocess.Popen(command, cwd=workspace, env=client_env,
                                          stdout=client_log, stderr=subprocess.STDOUT,
                                          start_new_session=True)
                processes.append(cached)
                cached.wait(timeout=CLIENT_TIMEOUT)
            if cached.returncode or (out / "result.txt").read_bytes() != b"shared":
                raise AssertionError(f"cached client failed: exit={cached.returncode}")
            info = (out / "siso.INFO").read_text()
            cached_digests = re.findall(r"cmd\.go:\d+\] [0-9a-f-]{36} action: ([0-9a-f]{64}/\d+)", info)
            if cached_digests != [digest] or not re.search(r"exec-remote-cache: n=1\b", info):
                raise AssertionError(f"expected a completed cache hit for {digest}: {cached_digests}")
            check_executions(analyze, (root / "server.log").read_text(), 1)
            print(f"PASS: two executing Siso requests share digest {digest}; one execution and a subsequent cache hit")
            check_bazel(args, root, host, runtime, reapi_port, tls_dir, analyze)
    finally:
        for process in processes:
            stop_group(process)
        stop_group(server)


def interrupted(signum, _frame):
    raise RuntimeError(f"interrupted by signal {signum}")


def main():
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupted)
    args = arguments()
    with (tempfile.TemporaryDirectory(prefix="reapi-integration-") as work,
          tempfile.TemporaryDirectory(prefix="pulsebeam-test-credentials-") as credentials):
        root, credentials = Path(work).resolve(), Path(credentials).resolve()
        try:
            run(args, root, credentials)
        except BaseException:
            # Never retain server state, Bazel command metadata, CAS, or runfiles.
            # Copy only diagnostic logs, stripping credential locations and PEMs.
            def scrub(text):
                return PEM.sub("[redacted PEM]", text.replace(str(credentials), "[credentials]"))

            retained = Path(tempfile.mkdtemp(prefix="reapi-integration-failure-",
                                             dir=os.environ.get("TEST_UNDECLARED_OUTPUTS_DIR") or None))
            for log in [*root.glob("*.log"), *root.glob("*/out/Default/siso.INFO")]:
                target = retained / (f"{log.parents[2].name}-siso.INFO" if log.name == "siso.INFO" else log.name)
                target.write_text(scrub(log.read_text(errors="replace")))
            print(scrub(traceback.format_exc()), file=sys.stderr)
            print(f"REAPI integration diagnostics retained at {retained}", file=sys.stderr, flush=True)
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
