"""Record Linux resource usage for the proof commands that actually ran."""

from contextlib import contextmanager
from dataclasses import dataclass
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile
import time


@dataclass(frozen=True)
class Start:
    monotonic_ns: int
    epoch_ms: int

    @classmethod
    def now(cls):
        return cls(time.monotonic_ns(), time.time_ns() // 1_000_000)

    def record(self, role, peak_rss, status):
        output = os.environ.get("TEST_UNDECLARED_OUTPUTS_DIR")
        if output is None:
            return
        if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}", role):
            raise ValueError(f"invalid proof process role: {role!r}")
        elapsed = (time.monotonic_ns() - self.monotonic_ns) // 1000
        folder = Path(output) / "proof-resources"
        folder.mkdir(parents=True, exist_ok=True)
        with (folder / f"{role}.json").open("x") as stream:
            json.dump({"start_ms": self.epoch_ms, "finish_ms": time.time_ns() // 1_000_000,
                       "elapsed_us": elapsed, "peak_rss_kib": peak_rss, "exit_status": status}, stream)
            stream.write("\n")


def wait_for_usage(proc, start, timeout):
    # Reaping through Popen.wait() would discard this child's resource usage.
    end = None if timeout is None else start.monotonic_ns / 1e9 + timeout
    try:
        while True:
            pid, status, usage = os.wait4(proc.pid, os.WNOHANG)
            if pid:
                proc.returncode = os.waitstatus_to_exitcode(status)
                return usage
            remaining = 0.01 if end is None else end - time.monotonic()
            if remaining <= 0:
                raise subprocess.TimeoutExpired(proc.args, timeout)
            time.sleep(min(remaining, 0.01))
    except BaseException:
        try:
            os.kill(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        _, status, _ = os.wait4(proc.pid, 0)
        proc.returncode = os.waitstatus_to_exitcode(status)
        raise


def measure(command, role, *, cwd=None, env=None, input=None, timeout=60, merge_stderr=False):
    """Run a proof command once, with text I/O and Linux wait4 peak RSS in KiB."""
    if sys.platform != "linux":
        return subprocess.run(command, cwd=cwd, env=env, input=input, timeout=timeout, text=True,
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT if merge_stderr else subprocess.PIPE)
    with (tempfile.TemporaryFile(mode="w+t") as stdin,
          tempfile.TemporaryFile(mode="w+t") as stdout,
          tempfile.TemporaryFile(mode="w+t") as stderr):
        if input is not None:
            stdin.write(input)
            stdin.seek(0)
        start = Start.now()
        with subprocess.Popen(command, cwd=cwd, env=env, stdin=stdin if input is not None else None,
                              stdout=stdout, stderr=subprocess.STDOUT if merge_stderr else stderr) as proc:
            try:
                usage = wait_for_usage(proc, start, timeout)
            except subprocess.TimeoutExpired as error:
                stdout.seek(0)
                stderr.seek(0)
                error.output = stdout.buffer.read()
                error.stderr = None if merge_stderr else stderr.buffer.read()
                raise
        start.record(role, usage.ru_maxrss, proc.returncode)
        stdout.seek(0)
        stderr.seek(0)
        return subprocess.CompletedProcess(command, proc.returncode, stdout.read(),
                                           None if merge_stderr else stderr.read())


@contextmanager
def measure_self(role):
    """Record a proof executed directly in the test interpreter."""
    start = Start.now()
    yield
    if sys.platform == "linux":
        from resource import RUSAGE_SELF, getrusage

        start.record(role, getrusage(RUSAGE_SELF).ru_maxrss, 0)
