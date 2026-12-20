"""Run the pinned local REAPI cache, scheduler and sandboxed worker in foreground."""

import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shlex

import tls
from config import make_config, port, positive
from resources import cache_budget, machine_budget


def sandbox_script(host, work, runtime):
    command = [
        str(host / "bwrap"), "--share-net", "--unshare-pid", "--die-with-parent",
        "--cap-drop", "ALL",
        "--ro-bind", "/nix/store", "/nix/store",
        "--ro-bind", "/usr/lib", "/usr/lib",
        "--ro-bind", "/lib", "/lib", "--ro-bind", "/lib64", "/lib64",
        "--ro-bind", str(host), "/bin",
        "--ro-bind", str(runtime / "bin"), "/usr/bin",
        "--ro-bind", str(runtime / "etc"), "/etc",
        "--tmpfs", "/tmp",
        "--bind", str(work), str(work), "--proc", "/proc", "--dev", "/dev",
    ]
    command = [str(host / "setpriv"), "--bounding-set=-all", "--inh-caps=-all",
               "--ambient-caps=-all", "--no-new-privs", "--"] + command
    ip = str(runtime / "bin/ip")
    # Initialize the private link in the user namespace that owns the network.
    # Clear bootstrap capabilities before bwrap joins that network, not the host's.
    # Resolve PWD before bwrap remounts /proc in its PID namespace.
    bootstrap = "\n".join([
        "set -euo pipefail",
        shlex.join([ip, "link", "set", "lo", "up"]),
        shlex.join([ip, "link", "add", "pb0", "type", "dummy"]),
        shlex.join([ip, "address", "add", "192.0.2.1/32", "dev", "pb0"]),
        shlex.join([ip, "-6", "address", "add", "fd00:7062::1/128", "dev", "pb0", "nodad"]),
        shlex.join([ip, "link", "set", "pb0", "up"]),
        f'exec {shlex.join(command)} --chdir "$(pwd -P)" -- "$@"',
    ])
    setup = [str(host / "unshare"), "--user", "--map-current-user", "--keep-caps", "--net",
             "--", str(host / "bash"), "-c", bootstrap, "worker-network"]
    return (f'#!{host / "bash"}\n'
            'export SSL_CERT_FILE="${SSL_CERT_FILE-/etc/ssl/certs/ca-certificates.crt}"\n'
            f'exec {shlex.join(setup)} "$@"\n')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--host-bin-file", required=True)
    parser.add_argument("--runtime-root-file", required=True)
    parser.add_argument("--state", type=Path, default=Path.home() / ".cache/pulsebeam/nativelink/manual")
    parser.add_argument("--cpu", type=positive)
    parser.add_argument("--memory-kb", type=positive)
    parser.add_argument("--cache-bytes", type=positive, help="eviction target per CAS tier; default: 5%% of capacity or half available, whichever is smaller")
    parser.add_argument("--reapi-port", type=port, default=50051)
    parser.add_argument("--worker-port", type=port, default=50061)
    transport = parser.add_mutually_exclusive_group(required=True)
    transport.add_argument("--tls-dir", type=Path, help="private directory containing CA, server and client credentials")
    transport.add_argument("--manual-plaintext", action="store_true", help="allow unauthenticated loopback for an explicit foreground service")
    args = parser.parse_args()
    state = args.state.absolute()
    try:
        state.mkdir(mode=0o700, parents=True, exist_ok=True)
        tls.private_directory(state)
        tls_dir = tls.validate_paths(args.tls_dir) if args.tls_dir is not None else None
        if args.cpu is None or args.memory_kb is None:
            cpu, memory_kb = machine_budget()
            args.cpu = cpu if args.cpu is None else args.cpu
            args.memory_kb = memory_kb if args.memory_kb is None else args.memory_kb
        def tier(name):
            directory = state / name
            return args.cache_bytes or cache_budget(directory if directory.exists() else state)

        main_bytes = tier("cas")
        worker_bytes = tier("worker-cas")
        action_bytes = max(1, tier("ac") // 100)
    except (OSError, ValueError) as error:
        parser.error(str(error))
    try:
        lock = tls.open_private(state / "server.lock", os.O_CREAT | os.O_RDWR)
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        parser.error("NativeLink is already using this state directory")
    except (OSError, ValueError) as error:
        parser.error(str(error))
    host = Path(Path(args.host_bin_file).read_text().strip())
    runtime = Path(Path(args.runtime_root_file).read_text().strip())
    policy = runtime / "sandbox-policy.sha256"
    if not policy.is_file() or policy.read_text().strip() != hashlib.sha256(Path(__file__).read_bytes()).hexdigest():
        parser.error("worker runtime does not match its sandbox policy; rebuild the pinned runtime")
    work = state / "work"
    work.mkdir(exist_ok=True)
    entrypoint = state / "sandbox.sh"
    entrypoint.write_text(sandbox_script(host, work, runtime))
    entrypoint.chmod(0o700)
    config = make_config(str(state), args.cpu, args.memory_kb, 1, 1_048_576,
                         args.reapi_port, args.worker_port, cache_bytes=main_bytes, tls_dir=tls_dir,
                         worker_bytes=worker_bytes, action_bytes=action_bytes)
    worker = config["workers"][0]["local"]
    worker["entrypoint"] = str(entrypoint)
    worker["platform_properties"]["OSFamily"] = {"values": ["Linux"]}
    worker["platform_properties"]["pulsebeam-host-tools"] = {"values": [str(host)]}
    worker["platform_properties"]["pulsebeam-runtime"] = {"values": [str(runtime)]}
    properties = config["schedulers"][0]["property_modifier"]["scheduler"]["cache_lookup"]["scheduler"]["simple"]["supported_platform_properties"]
    properties.update({"OSFamily": "exact", "pulsebeam-host-tools": "exact", "pulsebeam-runtime": "exact"})
    config_path = state / "config.json"
    tls.atomic_write_private(config_path, json.dumps(config, indent=2))
    os.set_inheritable(lock, True)
    scheme = "grpcs" if tls_dir is not None else "grpc"
    print(f"NativeLink REAPI {scheme}://127.0.0.1:{args.reapi_port}, scheduler capacity {args.cpu} CPU / {args.memory_kb} KiB", flush=True)
    print(f"Cache eviction targets: {main_bytes} bytes CAS, {worker_bytes} bytes worker CAS, {action_bytes} bytes for action results", flush=True)
    print(f"State: {state}. Stop with Ctrl-C.", flush=True)
    os.execve(os.path.abspath(args.binary), [args.binary, str(config_path)],
              {**os.environ, "PATH": str(host)})


if __name__ == "__main__":
    main()
