"""Loopback fixtures for the release server's real listener contracts."""

from contextlib import ExitStack
from http.client import HTTPConnection
import json
import os
import socket
import subprocess
import time


def loopback_env(root):
    home = root / "home"
    home.mkdir()
    proxy = "http://127.0.0.1:1"
    return {key: value for key, value in os.environ.items() if key not in {"GH_TOKEN", "GITHUB_TOKEN"}} | {
        "HOME": str(home), "CARGO_HOME": str(root / "cargo"), "XDG_CONFIG_HOME": str(root / "config"),
        "HTTP_PROXY": proxy, "HTTPS_PROXY": proxy, "ALL_PROXY": proxy, "NO_PROXY": "127.0.0.1,localhost",
        "http_proxy": proxy, "https_proxy": proxy, "all_proxy": proxy, "no_proxy": "127.0.0.1,localhost",
    }


def reserve_ports(count, *, regional=False):
    with ExitStack() as sockets:
        def reserve(family, kind, address, port=0):
            listener = sockets.enter_context(socket.socket(family, kind))
            listener.bind((address, port))
            return listener.getsockname()[1]

        nodes = []
        for _ in range(count):
            rtc = reserve(socket.AF_INET6, socket.SOCK_STREAM, "::")
            reserve(socket.AF_INET6, socket.SOCK_DGRAM, "::", rtc)
            ports = {
                "rtc": rtc,
                "http": reserve(socket.AF_INET, socket.SOCK_STREAM, "127.0.0.1"),
                "internal": reserve(socket.AF_INET, socket.SOCK_STREAM, "127.0.0.1"),
                "gossip": reserve(socket.AF_INET6, socket.SOCK_DGRAM, "::1"),
            }
            if regional:
                ports.update(wan=reserve(socket.AF_INET6, socket.SOCK_DGRAM, "::1"),
                             control=reserve(socket.AF_INET6, socket.SOCK_STREAM, "::1"))
            nodes.append(ports)
        return nodes


def request(port, path, *, method="GET", body=None, token=None, idempotency_key=None, deadline=None):
    timeout = 2 if deadline is None else min(2, deadline - time.monotonic())
    if timeout <= 0:
        raise TimeoutError("readiness deadline expired")
    conn = HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        headers = {} if token is None else {"Authorization": "Bearer " + token}
        if idempotency_key is not None:
            headers["Idempotency-Key"] = str(idempotency_key)
        if body is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(body)
        conn.request(method, path, body=body, headers=headers)
        with conn.getresponse() as response:
            return response.status, response.read(), response.getheader("Location")
    finally:
        conn.close()


def wait_for(node, check, message, *, startup=False):
    deadline = time.monotonic() + 12
    while node.poll() is None and time.monotonic() < deadline:
        try:
            ready = check(deadline) if startup else check()
            if ready and time.monotonic() < deadline and node.poll() is None:
                return
        except ConnectionError:
            pass
        except TimeoutError:
            if not startup:
                raise
        time.sleep(0.025)
    raise AssertionError(message)


def stop(node):
    if node.poll() is not None:
        return
    node.terminate()
    try:
        node.wait(timeout=5)
    except subprocess.TimeoutExpired:
        node.kill()
        node.wait()
