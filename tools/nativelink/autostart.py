#!/usr/bin/env python3
"""Start or reuse the per-user NativeLink service, without invoking the launcher."""

import argparse
from contextlib import contextmanager
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import socket
import stat
import subprocess
from subprocess import Popen
import sys
import time
import threading

import tls
from tls import open_private
from resources import client_jobs

PORTS = (50051, 50061)
TIMEOUT = 30.0
INPUTS = (
    "tools/nativelink/server.py",
    "tools/nativelink/config.py",
    "tools/nativelink/resources.py",
    "tools/nativelink/tls.py",
    "crates/pulsebeam-libwebrtc-sys/gn/host.nix",
    "tools/host/flake.lock",
    "tools/host/runtime.nix",
    "tools/os.bzl",
)


class StartupError(Exception):
    pass


def identity(workspace):
    digest = hashlib.sha256(b"pulsebeam-nativelink-autostart-v2\0")
    for name in INPUTS:
        data = (workspace / name).read_bytes()
        digest.update(name.encode() + b"\0" + len(data).to_bytes(8, "big") + data)
    # Other MODULE changes must not prevent worktrees sharing the service.
    module = (workspace / "MODULE.bazel").read_text()
    pin = re.search(r'(?ms)^http_archive\(\s*name\s*=\s*"nativelink",.*?^\)', module)
    if pin is None:
        raise StartupError("Cannot locate the NativeLink pin in MODULE.bazel")
    digest.update(pin.group().encode())
    # The scheduler's host capacity is selected once at startup.
    return digest.hexdigest()


def state_directory():
    home = Path.home()
    path = home
    for component in (".cache", "pulsebeam", "nativelink"):
        path = path / component
        path.mkdir(mode=0o700, exist_ok=True)
        info = path.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o022:
            raise StartupError(f"Unsafe state directory {path}: must be owned, not a symlink or writable by others")
    state = path / "v2"
    state.mkdir(mode=0o700, exist_ok=True)
    tls.private_directory(state)
    return state


def read_marker(state):
    try:
        fd = open_private(state / "autostart.json", os.O_RDONLY)
    except FileNotFoundError:
        return None
    try:
        with os.fdopen(fd) as stream:
            marker = json.load(stream)
        if (not isinstance(marker, dict) or type(marker.get("pid")) is not int
                or marker["pid"] <= 0 or not isinstance(marker.get("start"), str)
                or not isinstance(marker.get("boot"), str) or not isinstance(marker.get("identity"), str)
                or not isinstance(marker.get("tls_generation"), str)):
            return None
        return marker
    except (ValueError, UnicodeError):
        return None


def write_marker(state, marker):
    tls.atomic_write_private(state / "autostart.json", json.dumps(marker) + "\n")


def process_start(pid):
    try:
        # comm may contain spaces and parentheses; fields after the last ')' start at 3.
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        return None if fields[0] == "Z" else fields[19]
    except (FileNotFoundError, ProcessLookupError, IndexError):
        return None


def boot_id():
    return Path("/proc/sys/kernel/random/boot_id").read_text().strip()


def alive(marker):
    return marker["boot"] == boot_id() and process_start(marker["pid"]) == marker["start"]


def server_locked(state):
    fd = open_private(state / "server.lock", os.O_RDWR | os.O_CREAT)
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        fcntl.flock(fd, fcntl.LOCK_UN)
        return False
    finally:
        os.close(fd)


def owns_lock(pid, state):
    try:
        target = (state / "server.lock").stat()
        for fd in Path(f"/proc/{pid}/fd").iterdir():
            try:
                info = fd.stat()
                if (info.st_dev, info.st_ino) == (target.st_dev, target.st_ino):
                    return True
            except FileNotFoundError:
                continue
    except FileNotFoundError:
        pass
    return False


def listening_ports(pid):
    """Find loopback listeners owned by this process, not just connectable ports."""
    inodes = set()
    try:
        for fd in Path(f"/proc/{pid}/fd").iterdir():
            try:
                link = os.readlink(fd)
                if link.startswith("socket:[") and link.endswith("]"):
                    inodes.add(link[8:-1])
            except FileNotFoundError:
                continue
    except FileNotFoundError:
        return set()
    ports = set()
    for line in Path("/proc/net/tcp").read_text().splitlines()[1:]:
        fields = line.split()
        address, port = fields[1].split(":")
        if address == "0100007F" and fields[3] == "0A" and fields[9] in inodes:
            ports.add(int(port, 16))
    return ports


def ports_free():
    sockets = []
    try:
        for port in PORTS:
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sockets.append(sock)
            try:
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                sock.bind(("127.0.0.1", port))
            except OSError as error:
                raise StartupError(f"Port 127.0.0.1:{port} is occupied ({error}); stop the other listener and retry") from error
    finally:
        for sock in sockets:
            sock.close()


def wait_ready(state, marker, tls_dir, child=None):
    context = tls.client_context(tls_dir)
    certificate = tls.server_certificate(tls_dir)
    deadline = time.monotonic() + TIMEOUT
    while time.monotonic() < deadline:
        if not alive(marker):
            if child is not None:
                child.poll()
            raise StartupError(f"NativeLink exited during startup; inspect {state / 'autostart.log'}")
        if (server_locked(state) and owns_lock(marker["pid"], state)
                and set(PORTS) <= listening_ports(marker["pid"])):
            for port in PORTS:
                try:
                    tls.verify_http2(port, context, certificate)
                except (OSError, ValueError) as error:
                    raise StartupError(f"NativeLink mTLS readiness failed at 127.0.0.1:{port}: {error}") from error
            if alive(marker) and set(PORTS) <= listening_ports(marker["pid"]):
                return
        time.sleep(0.1)
    raise StartupError(f"NativeLink did not become ready within {TIMEOUT:g}s; inspect {state / 'autostart.log'} and stop the service before retrying")


def session_info(state, tls_dir):
    try:
        with os.fdopen(open_private(state / "config.json", os.O_RDONLY)) as stream:
            properties = json.load(stream)["workers"][0]["local"]["platform_properties"]
        host, runtime, cpu = (properties[key]["values"][0] for key in ("pulsebeam-host-tools", "pulsebeam-runtime", "cpu_count"))
        if not re.fullmatch(r"/nix/store/[^/\r\n]+/bin", host) or not re.fullmatch(r"/nix/store/[^/\r\n]+-pulsebeam-worker-runtime", runtime):
            raise ValueError("unexpected worker platform identity")
        jobs = client_jobs(int(cpu))
    except (IndexError, KeyError, TypeError, ValueError) as error:
        raise StartupError(f"Invalid worker session in {state / 'config.json'}; stop the service and retry") from error
    return host, runtime, jobs, tls_dir


LOG_LIMIT = 8 * 1024**2


def drain_log(source, log, limit=LOG_LIMIT):
    # Compact the same private file, so no writer can pin an unlinked log.
    fcntl.flock(log, fcntl.LOCK_EX)
    size = log.seek(0, os.SEEK_END)
    while True:
        data = source.read(min(65536, limit // 2))
        if size + len(data) > limit:
            log.seek(-(limit // 2), os.SEEK_END)
            recent = log.read(limit // 2)
            log.seek(0)
            log.write(recent)
            size = log.truncate()
        if not data:
            break
        log.write(data)
        size += len(data)


@contextmanager
def bounded_log(path, *, detached=False):
    # The pipe reader follows the writer's lifetime, not that of the launcher.
    # Never inherit the launcher's stdout pipe or its autostart lock.
    with os.fdopen(open_private(path, os.O_RDWR | os.O_CREAT), "r+b") as output:
        reader = subprocess.Popen([sys.executable, "-B", os.path.abspath(__file__), "--drain-log"], cwd=path.parent,
                                  stdin=subprocess.PIPE, stdout=output,
                                  stderr=subprocess.DEVNULL, start_new_session=True)
    try:
        with reader.stdin:
            yield reader.stdin
    finally:
        if detached:
            threading.Thread(target=reader.wait, daemon=True).start()
        elif reader.wait() != 0:
            raise StartupError(f"Cannot capture output in {path}")


def start(workspace, bazelisk, output_base, state):
    fd = open_private(state / "autostart.lock", os.O_RDWR | os.O_CREAT)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        expected = identity(workspace)
        marker = read_marker(state)
        if marker and alive(marker):
            if marker["identity"] != expected:
                raise StartupError(f"Incompatible NativeLink service (pid {marker['pid']}); stop it and retry. State: {state}")
            try:
                tls_dir = tls.read_current(state / "tls")
                if tls_dir is None or tls_dir.name != marker["tls_generation"]:
                    raise StartupError("TLS generation does not match the live service")
                wait_ready(state, marker, tls_dir)
                return session_info(state, tls_dir)
            except (StartupError, OSError, ValueError) as error:
                raise StartupError(f"NativeLink service (pid {marker['pid']}) is unavailable: {error}; stop it and retry. State: {state}") from error
        if server_locked(state):
            raise StartupError(f"An unrecognized service holds {state / 'server.lock'}; identify it with fuser {state / 'server.lock'}, stop it and retry (it will not be killed)")
        ports_free()
        tls_dir = tls.prepare(state / "tls")
        log_path = state / "autostart.log"
        with bounded_log(log_path) as log:
            try:
                limit = os.environ.get("PULSEBEAM_BOOTSTRAP_LIMIT", "")
                flags = [limit] if re.fullmatch(r"--experimental_disk_cache_gc_max_size=[1-9][0-9]*", limit) else []
                subprocess.run([str(bazelisk), f"--output_base={output_base}", "build", "--config=local", *flags, "//tools/nativelink:server"],
                               cwd=workspace, check=True, stdout=log, stderr=subprocess.STDOUT)
            except subprocess.CalledProcessError as error:
                raise StartupError(f"Bazel bootstrap exited {error.returncode}; inspect {log_path}") from error
        if identity(workspace) != expected:
            raise StartupError("NativeLink inputs changed during bootstrap; retry")
        binary = output_base / "external/+http_archive+nativelink/nativelink"
        host_file = output_base / "external/+webrtc+webrtc_host/host-bin"
        runtime_file = output_base / "external/+os_inputs+host_runtime/runtime-root"
        if not binary.is_file() or not host_file.is_file() or not runtime_file.is_file():
            raise StartupError(f"Bazel did not produce NativeLink, host-bin or runtime-root in {output_base}")
        ports_free()
        with bounded_log(log_path, detached=True) as log:
            child = Popen([sys.executable, str(workspace / "tools/nativelink/server.py"),
                           "--binary", str(binary), "--host-bin-file", str(host_file),
                           "--runtime-root-file", str(runtime_file), "--state", str(state),
                           "--tls-dir", str(tls_dir)], cwd=state, stdin=subprocess.DEVNULL,
                          stdout=log, stderr=subprocess.STDOUT, start_new_session=True, close_fds=True)
        try:
            start_time = process_start(child.pid)
            if start_time is None:
                child.poll()
                raise StartupError(f"NativeLink exited during startup; inspect {state / 'autostart.log'}")
            marker = {"pid": child.pid, "start": start_time, "boot": boot_id(), "identity": expected, "tls_generation": tls_dir.name}
            wait_ready(state, marker, tls_dir, child)
            session = session_info(state, tls_dir)
            write_marker(state, marker)
            return session
        except BaseException:
            # This process started the service, so clean up a failed startup.
            child.terminate()
            try:
                child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait(timeout=5)
            (state / "autostart.json").unlink(missing_ok=True)
            raise
    finally:
        os.close(fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--workspace", type=Path, required=True)
    parser.add_argument("--bazelisk", type=Path, required=True)
    parser.add_argument("--output-base", type=Path, required=True)
    parser.add_argument("--print-session", action="store_true")
    args = parser.parse_args()
    if not all(path.is_absolute() for path in (args.workspace, args.bazelisk, args.output_base)):
        parser.error("all paths must be absolute")
    try:
        state = state_directory()
        session = start(args.workspace, args.bazelisk, args.output_base, state)
        if args.print_session:
            print(*session, sep="\n")
    except (StartupError, OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"NativeLink autostart failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    if sys.argv[1:] == ["--drain-log"]:
        with os.fdopen(1, "r+b", buffering=0) as log:
            drain_log(sys.stdin.buffer.raw, log)
    else:
        sys.exit(main())
