"""Release-binary scoped admission and active regional media recovery on loopback."""

import argparse
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import platform
import socket
import subprocess
import tempfile
import time

from release.archive_contract import archive_binary, archive_path, native_target, sha256, verify_checksum
from release.listener_contract import loopback_env, request, reserve_ports, stop, wait_for


def metric_values(report, metric):
    return [float(line.rsplit(" ", 1)[1]) for line in report.decode().splitlines()
            if line.startswith((metric + "{", metric + " "))]


def process_usage(node):
    proc = Path(f"/proc/{node.pid}")
    stat = (proc / "stat").read_text().rpartition(") ")[2].split()
    memory = {key: int(value.split()[0])
              for line in (proc / "status").read_text().splitlines()
              for key, _, value in [line.partition(":")]
              if key in {"VmRSS", "VmHWM"}}
    return {"cpu_seconds": (int(stat[11]) + int(stat[12])) / os.sysconf("SC_CLK_TCK"),
            "resident_kib": memory["VmRSS"], "lifetime_peak_resident_kib": memory["VmHWM"]}


def loopback_received_bytes():
    for line in Path("/proc/net/dev").read_text().splitlines():
        interface, _, counters = line.partition(":")
        if interface.strip() == "lo":
            return int(counters.split()[0])
    raise RuntimeError("the profile requires a loopback traffic counter")


def wait_for_cleanup(nodes, specs):
    for node, ports in zip(nodes, specs, strict=True):
        def participants_gone():
            status, report = request(ports["internal"], "/metrics")
            counts = metric_values(report, "pulsebeam_worker_participants_live")
            return status == 200 and counts and all(count == 0 for count in counts)

        wait_for(node, participants_gone, "publisher or viewer state did not return to baseline")


def run_profile(command, clients, nodes, specs, fanout, seconds, env):
    before = [process_usage(node) for node in nodes]
    wire_before = loopback_received_bytes()
    start = time.monotonic()
    result = subprocess.run(command, input=json.dumps(clients), text=True, stdout=subprocess.PIPE,
                            env=env, timeout=45 + seconds)
    elapsed = time.monotonic() - start
    wire_bytes = loopback_received_bytes() - wire_before
    after = [process_usage(node) for node in nodes]
    sample = {"fanout": fanout, "wall_seconds": elapsed, "loopback_received_bytes": wire_bytes,
              "processes": [{"baseline_resident_kib": initial["resident_kib"],
                             **{**final, "cpu_seconds": final["cpu_seconds"] - initial["cpu_seconds"]}}
                            for initial, final in zip(before, after)], "exit": result.returncode}
    if result.stdout.strip():
        sample.update(json.loads(result.stdout))
        sample["viewers"].sort(key=lambda viewer: viewer["viewer"])
        first_decodes = sorted(viewer["first_decode_ms"] for viewer in sample["viewers"]
                               if "first_decode_ms" in viewer)
        sample["viewers_with_first_decode"] = len(first_decodes)
        sample["p95_first_decode_ms"] = (
            first_decodes[(95 * len(first_decodes) + 99) // 100 - 1] if first_decodes else None
        )
        sample["decode_gaps_over_350_ms"] = sum(viewer.get("gaps_over_350_ms", 0)
                                                for viewer in sample["viewers"])
        wait_for_cleanup(nodes, specs)
        sample["cleanup_seconds"] = time.monotonic() - start - elapsed
    print("release profile sample:", json.dumps(sample), flush=True)
    return sample


def smoke_enrolled_restart(binary, fixture_tool, media_tool, directory, env,
                           fanouts, profile_seconds, connection_limit):
    directory.mkdir()
    recovery = not profile_seconds
    fixture = json.loads(subprocess.check_output(
        [fixture_tool, directory, *map(str, [2] if recovery else fanouts)], env=env, timeout=10,
    ))
    roles = ["edge", "router"]
    cert_indices = [0, 1]
    paths = [directory / f"node-{i}" for i in cert_indices]
    peers = [(1,), (0,)]
    policy = directory / "leap-seconds.list"
    clock_flags = []
    if recovery:
        extra = directory / "relay-fixture"
        extra.mkdir()
        subprocess.run([fixture_tool, extra], env=env, timeout=10, check=True,
                       stdout=subprocess.DEVNULL)
        fixture["receipts"].extend(json.loads(subprocess.check_output(
            [media_tool, "--relay-fixture-keys", extra], env=env, timeout=10,
        )))
        roles += ["router", "edge"]
        cert_indices += [0, 1]
        paths += [extra / f"node-{i}" for i in (0, 1)]
        # Publisher 1 -> relay 2 -> affected 0; publisher 1 -> direct control 3.
        peers = [(2,), (2, 3), (0, 1), (1,)]
        connection_limit = 1
        # Routed boot discovery requires a qualified local kernel clock. Do not
        # change the runner's clock or provide a fallback that bypasses admission.
        policy = Path("/usr/share/zoneinfo/leap-seconds.list")
        assert policy.is_file(), f"routed boot discovery requires {policy}"
        clock_flags = ["--unsmeared-utc"]
    else:
        # Pinned-peer admission does not require a synchronized discovery clock.
        policy.write_text("#@ 4500000000\n2272060800 10 # 1972 origin\n2287785600 11 # July 1972\n")
    ports = reserve_ports(sum(map(len, peers)), regional=True)
    specs, spare = ports[:len(peers)], iter(ports[len(peers):])
    links = {(index, peer): spec
             for index, (adjacent, spec) in enumerate(zip(peers, specs, strict=True))
             for peer, spec in zip(adjacent, [spec, *(next(spare) for _ in adjacent[1:])], strict=True)}

    def state(index, name):
        return json.loads((paths[index] / "state" / name).read_text())

    @contextmanager
    def serve(index):
        path, ports = paths[index], specs[index]
        log = path / "server.log"
        server_env = dict(env, RUST_LOG="pulsebeam=info" if profile_seconds else (
            "pulsebeam=info,pulsebeam::control::controller::regional_routing=debug,"
            "pulsebeam::link::wan_host=debug,pulsebeam::clock=debug"
        ))
        cap = (["--max-connections", str(connection_limit)]
               if index == 0 and connection_limit is not None else [])
        with log.open("ab") as output, subprocess.Popen([
            str(binary), "--config", str(path / "server.toml"), "--data-dir", str(path / "state"),
            "--iface", "lo", "--data-threads", "1", "--rtc-port", str(ports["rtc"]), "--utc-policy", str(policy),
            "--http-listen", f"127.0.0.1:{ports['http']}",
            "--internal-listen", f"127.0.0.1:{ports['internal']}",
            *clock_flags, *cap,
        ], cwd=path, env=server_env, stdout=output, stderr=subprocess.STDOUT) as node:
            try:
                wait_for(node, lambda deadline: (
                    request(ports["internal"], "/healthz", deadline=deadline)[0] == 200
                    and request(ports["http"], "/api/v1/native/admissions", deadline=deadline)[0] == 405
                ), "internal and signaling listeners did not become live", startup=True)
                yield node
            except Exception:
                print(log.read_text(errors="replace"))
                if node.poll() is None:
                    try:
                        _, metrics = request(ports["internal"], "/metrics")
                        print("\n".join(line for line in metrics.decode().splitlines()
                                        if line.startswith(("fabric_wan", "regional_", "fabric_rtp"))))
                    except OSError:
                        pass
                raise
            finally:
                stop(node)

    for index, (path, ports) in enumerate(zip(paths, specs)):
        (path / "key-registry.json").write_text(json.dumps(fixture["registry"]))
        (path / "server.toml").write_text(f'''[cluster]
        id = "release-contract"
        topology = "single_node"
        advertise_host = "::1"
        [cluster.gossip]
        listen = "[::1]:{ports['gossip']}"
        ''')
        with serve(index):
            pass
    ids = [state(index, "membership-state.json")["node_id"] for index in range(len(paths))]
    members = "\n".join(
        f'''[[cluster.region_tree.regions.members]]
        node = "{ids[i]}"
        generation = 1
        role = "{roles[i]}"
        catalog = true
        boot_key = "{fixture['receipts'][i]}"
        ''' + (f'media_key = "{fixture["receipts"][i]}"\n' if i == 1 else "")
        for i in range(len(paths))
    )
    configs = []
    for index, (path, ports) in enumerate(zip(paths, specs, strict=True)):
        config = path / "server.toml"
        contents = f'''[cluster]
        id = "release-contract"
        topology = "multi_node"
        boot_admission = true
        protected_base_stream_bps = 2000000
        advertise_host = "::1"
        [cluster.gossip]
        listen = "[::1]:{ports['gossip']}"
        [cluster.region_tree]
        borders = []
        [[cluster.region_tree.regions]]
        name = "loopback"
        {members}
        '''
        for peer in peers[index]:
            local, remote = links[index, peer], links[peer, index]
            contents += f'''
            [[cluster.adjacency]]
            listen = "[::1]:{local['wan']}"
            local_node = "{ids[index]}"
            local_generation = 1
            peer_node = "{ids[peer]}"
            peer_generation = 1
            peer_endpoint = "[::1]:{remote['wan']}"
            authority_epoch = "01010101010101010101010101010101"
            receipt_key_file = {json.dumps(str(path / 'receipt.pkcs8'))}
            peer_receipt_key = "{fixture['receipts'][peer]}"
            protected_egress_bps = 8000000
            [cluster.adjacency.regional_control]
            region = "loopback"
            role = "{roles[index]}"
            peer_role = "{roles[peer]}"
            listen = "[::1]:{local['control']}"
            endpoint = "[::1]:{remote['control']}"
            peer_name = "node-{cert_indices[peer]}.smoke.test"
            certificate_pem = {json.dumps(str(path / 'tls.pem'))}
            private_key_pem = {json.dumps(str(path / 'tls-key.pem'))}
            peer_ca_pem = {json.dumps(str(paths[peer].parent / 'ca.pem'))}
            peer_certificate_der = {json.dumps(str(paths[peer] / 'tls.der'))}
            '''
        config.write_text(contents)
        configs.append(contents)
        subprocess.run([
            str(binary), "--config", str(config), "--data-dir", str(path / "state"),
            "--enroll-regional-boots",
        ], cwd=path, env=env, timeout=10, check=True)

    token = fixture["token"]
    def admission(room="release-roster", bearer=token):
        return request(specs[0]["http"], "/api/v1/native/admissions", body={"room": room}, token=bearer)

    def authorized():
        status, body = admission()
        assert status in {200, 503}, status
        if status == 200:
            assert isinstance(json.loads(body)["owner"], str)
        return status == 200

    def peer_ready():
        status, metrics = request(specs[0]["internal"], "/metrics")
        return status == 200 and b'regional_control_boot_slots{kind="direct",state="available"} 1' in metrics

    def peer_floor(index=0, peer=1):
        floors = dict(state(index, "regional-generations.json")["floors"])
        floor = floors[ids[peer]]
        return (floor["generation"], floor["source"]["direct"]["media_leaf"])

    if recovery:
        return active_relay_recovery(serve, specs, ids, peer_floor, media_tool, directory, env, fixture)

    with serve(0) as first:
        assert admission(bearer=None)[0] == 401
        assert admission()[0] == 503
        with serve(1):
            wait_for(first, authorized, "scoped admission did not become available")
            wait_for(first, peer_ready, "authenticated direct control not reported available")
            status, issued = admission()
            assert status == 200
            owner = json.loads(issued)["owner"]
            assert request(
                specs[0]["http"], "/api/v1/native", token=token, owner=owner,
                body={"profile": "pulsebeam.media.v1", "room": "out-of-scope", "offer": ""},
            )[0] == 403
            prior_generation, prior_pin = peer_floor()
            assert len(prior_pin) == 32
        # Use the exact same files and stable TLS credentials. Only the committed boot changes.
        with serve(1) as restarted:
            wait_for(first, lambda: peer_floor()[0] > prior_generation, "survivor did not admit the restarted boot")
            wait_for(first, authorized, "scoped admission did not recover")
            wait_for(first, peer_ready, "restarted direct control not reported available")
            generation, pin = peer_floor()
            assert generation == prior_generation + 1
            assert pin != prior_pin
            assert (paths[1] / "server.toml").read_text() == configs[1]
            command = [
                media_tool,
                f"http://127.0.0.1:{specs[1]['http']}",
                f"http://127.0.0.1:{specs[0]['http']}",
                f"http://127.0.0.1:{specs[0]['internal']}/metrics",
                str(profile_seconds),
            ]
            report = {
                "binary_sha256": sha256(binary),
                "host": {"kernel": platform.release(), "architecture": platform.machine(),
                         "available_logical_cpus": len(os.sched_getaffinity(0))},
                "topology": "two processes, one routed loopback path, clients on the same host",
                "workload": "one low-motion 160x96 I420 source at 10 FPS, native SDK encoding",
                "sample_seconds": profile_seconds,
                "destination_connection_limit": connection_limit,
                "samples": [],
            }
            output = Path(env["TEST_UNDECLARED_OUTPUTS_DIR"]) / "release-profile.json"
            print("release profile:", json.dumps(report), flush=True)
            for fanout, wave in zip(fanouts, fixture["waves"], strict=True):
                clients = {"tokens": wave["tokens"]}
                if fanout == connection_limit:
                    clients["capacity_probe_token"] = token
                sample = run_profile([*command, wave["publisher"]], clients,
                                     [first, restarted], specs, fanout, profile_seconds, env)
                report["samples"].append(sample)
                output.write_text(json.dumps(report, indent=2) + "\n")
                assert sample["exit"] == 0, f"clients failed at fanout {fanout}"


def active_relay_recovery(serve, specs, ids, peer_floor, media_tool, directory, env, fixture):
    def url(index):
        return f"http://127.0.0.1:{specs[index]['http']}"

    def metric_at(index, expected):
        status, metrics = request(specs[index]["internal"], "/metrics")
        return status == 200 and expected.encode() in metrics.splitlines()

    def boot_ready():
        return all(metric_at(index, f'regional_control_boot_slots{{kind="direct",state="available"}} {count}')
                   for index, count in enumerate((1, 2, 2, 1))) and metric_at(
            0, 'regional_control_boot_slots{kind="routed",state="available"} 2',
        )

    def wait_marker(witness, name, timeout):
        deadline = time.monotonic() + timeout
        while not (coordination / name).is_file():
            assert witness.poll() is None, f"media witness exited before {name}: {witness.returncode}"
            assert time.monotonic() < deadline, f"media witness did not reach {name}"
            time.sleep(0.025)

    token = fixture["token"]
    admission = {"room": "release-roster"}
    [wave] = fixture["waves"]
    coordination = directory / "witness"
    coordination.mkdir()
    command = [media_tool, url(1), url(0), f"http://127.0.0.1:{specs[0]['internal']}/metrics",
               "0", wave["publisher"]]
    clients = {"tokens": wave["tokens"], "capacity_probe_token": token,
               "recovery": {"direct": url(3), "coordination": str(coordination)}}
    with ExitStack() as stack:
        affected, origin, direct = (stack.enter_context(serve(index)) for index in (0, 1, 3))
        assert request(specs[0]["http"], "/api/v1/native/admissions", body=admission)[0] == 401
        assert request(specs[0]["http"], "/api/v1/native/admissions", body=admission, token=token)[0] == 503
        relay = stack.enter_context(serve(2))
        wait_for(affected, lambda: metric_at(0, "regional_boot_discovery_clock_qualified 1"),
                 "routed boot discovery requires a synchronized kernel UTC/TAI clock on the local runner")
        wait_for(affected, boot_ready, "the only relay path and the direct control were not boot-admitted")
        status, issued = request(specs[0]["http"], "/api/v1/native/admissions", body=admission, token=token)
        assert status == 200, (status, issued)
        assert request(
            specs[0]["http"], "/api/v1/native", token=token, owner=json.loads(issued)["owner"],
            body={"profile": "pulsebeam.media.v1", "room": "out-of-scope", "offer": ""},
        )[0] == 403
        prior = [peer_floor(index, 2) for index in (0, 1)]
        with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=env) as witness:
            try:
                witness.stdin.write(json.dumps(clients))
                witness.stdin.close()
                witness.stdin = None
                wait_marker(witness, "armed", 47)
                started = time.monotonic()
                stop(relay)
                stopped_ms = round((time.monotonic() - started) * 1000)
                assert relay.poll() is not None
                (coordination / "cut").touch()
                wait_marker(witness, "interrupted", 9)
                restart_ms = round((time.monotonic() - started) * 1000)
                restarted = stack.enter_context(serve(2))

                def restored():
                    return boot_ready() and all(
                        generation == old_generation + 1 and len(pin) == len(old_pin) == 32 and pin != old_pin
                        for (generation, pin), (old_generation, old_pin) in
                        zip((peer_floor(index, 2) for index in (0, 1)), prior, strict=True)
                    )

                wait_for(restarted, restored, "route did not admit the next relay boot on both sides")
                eligible_ms = round((time.monotonic() - started) * 1000)
                (coordination / "restored").touch()
                stdout, _ = witness.communicate(timeout=40)
                assert witness.returncode == 0, stdout
            finally:
                stop(witness)
        cleanup = time.monotonic()
        wait_for_cleanup([affected, origin, restarted, direct], specs)
        return {
            "scope": "installed local Linux x86_64 loopback only", "outcome": "interrupted_then_reacquired",
            "topology": {"origin": ids[1], "relay": ids[2], "affected": ids[0], "direct": ids[3],
                         "routed_path": [ids[1], ids[2], ids[0]], "direct_path": [ids[1], ids[3]],
                         "alternate_routed_path": False},
            "relay_restart": {"clock": "host monotonic milliseconds since relay stop requested",
                              "stopped_ms": stopped_ms, "restart_requested_ms": restart_ms,
                              "qualified_ms": eligible_ms, "prior_generation": prior[0][0],
                              "recovered_generation": peer_floor(0, 2)[0]},
            "media": json.loads(stdout),
            "cleanup_seconds": time.monotonic() - cleanup,
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--local", required=True, type=Path)
    parser.add_argument("--auth-fixture", required=True, type=Path)
    parser.add_argument("--media-witness", required=True, type=Path)
    parser.add_argument("--profile-viewers", type=int, nargs="+", default=[1])
    parser.add_argument("--profile-seconds", type=int, default=0)
    parser.add_argument("--profile-connection-limit", type=int)
    args = parser.parse_args()
    if args.profile_connection_limit is not None and not (
        args.profile_seconds and args.profile_connection_limit == max(args.profile_viewers)
    ):
        parser.error("a connection-limit rehearsal needs a sample at the configured limit")
    if not (0 <= args.profile_seconds <= 60 and all(1 <= n <= 128 for n in args.profile_viewers)):
        parser.error("profile supports 1..128 viewers per point and up to 60 seconds per sample")
    if not args.profile_seconds and args.profile_viewers != [1]:
        parser.error("a viewer sweep needs a nonzero profiling interval")

    # The installed CLI binds the RTC listener to a wildcard. Run it in the
    # test sandbox's private network so that wildcard can only reach loopback.
    interfaces = {name for _, name in socket.if_nameindex()}
    assert interfaces == {"lo"}, f"regional media requires an isolated loopback network: {interfaces}"

    archive = archive_path(args.local)
    receipt = {"target": native_target(), "archive_sha256": verify_checksum(archive)}
    with tempfile.TemporaryDirectory(prefix="pulsebeam-regional-release-") as temp:
        root = Path(temp)
        binary = root / "pulsebeam"
        receipt["binary_sha256"] = archive_binary(archive, out=binary)
        recovery = smoke_enrolled_restart(
            binary, args.auth_fixture.resolve(), args.media_witness.resolve(), root / "runtime", loopback_env(root),
            args.profile_viewers, args.profile_seconds, args.profile_connection_limit,
        )
    if recovery is not None:
        receipt["installed_recovery"] = recovery
    receipt["regional_media"] = "passed"
    (Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]) / "regional-media-receipt.json").write_text(
        json.dumps(receipt, indent=2, sort_keys=True) + "\n",
    )


if __name__ == "__main__":
    main()
