"""Release-binary scoped admission and active regional media recovery on loopback."""

import argparse
import base64
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import platform
import socket
import subprocess
import tempfile
import time
import uuid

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
            status, report, _ = request(ports["internal"], "/metrics")
            counts = metric_values(report, "pulsebeam_endpoints_live")
            return status == 200 and counts and all(count == 0 for count in counts)

        wait_for(node, participants_gone, "publisher or viewer state did not return to baseline")


def path_totals(specs):
    # The process and interface counters include client traffic as well.
    tcp_refusals = 0
    totals = dict.fromkeys(("udp_bytes_total", "primary_packets_total", "sessions_closed_total",
                           "feedback_age_seconds_count", "feedback_age_seconds_sum",
                           "pacing_delay_seconds_count", "pacing_delay_seconds_sum"), 0)
    for ports in specs:
        status, metrics, _ = request(ports["internal"], "/metrics")
        assert status == 200
        for key in totals:
            totals[key] += sum(metric_values(metrics, "pulsebeam_fabric_" + key))
        tcp_refusals += sum(metric_values(metrics, 'ice_tcp_rejected{reason="admission"}'))
    return totals, tcp_refusals


def run_profile(command, clients, nodes, specs, fanout, seconds, env):
    initial_fabric, initial_refusals = path_totals(specs)
    before = [process_usage(node) for node in nodes]
    wire_before = loopback_received_bytes()
    start = time.monotonic()
    result = subprocess.run(command, input=json.dumps(clients), text=True, stdout=subprocess.PIPE,
                            env=env, timeout=45 + seconds)
    elapsed = time.monotonic() - start
    wire_bytes = loopback_received_bytes() - wire_before
    after = [process_usage(node) for node in nodes]
    totals, refusals = path_totals(specs)
    fabric = {key: value - initial_fabric[key] for key, value in totals.items()}
    sample = {"fabric": fabric, "fanout": fanout, "wall_seconds": elapsed, "loopback_received_bytes": wire_bytes,
              "ice_tcp_admission_refusals": refusals - initial_refusals,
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
        if sample["viewers_with_first_decode"]:
            assert fabric["primary_packets_total"] > 0 and fabric["udp_bytes_total"] > 0, fabric
        wait_for_cleanup(nodes, specs)
        sample["cleanup_seconds"] = time.monotonic() - start - elapsed
    print("release profile sample:", json.dumps(sample), flush=True)
    return sample


def smoke_enrolled_restart(binary, fixture_tool, media_tool, directory, env,
                           fanouts, profile_seconds, profile_codec, profile_transport, compilation_mode):
    directory.mkdir()
    recovery = not profile_seconds
    fixture = json.loads(subprocess.check_output(
        [fixture_tool, directory, *map(str, [2] if recovery else fanouts)], env=env, timeout=10,
    ))
    # Ownership is a full mesh of application edges. The relay forwards
    # Fabric traffic only, so losing it must not revoke client admission.
    peers = [(2,), (2, 3), (0, 1), (1,)] if recovery else [(1,), (0,)]
    edges = [i for i in range(len(peers)) if i != 2]
    paths = [directory / f"node-{i}" for i in range(len(peers))]
    policy = directory / "leap-seconds.list"
    policy.write_text("#@ 4500000000\n2272060800 10 # 1972 origin\n2287785600 11 # July 1972\n")
    directions = [(i, j) for i, neighbors in enumerate(peers) for j in neighbors]
    issuers = [(i, j) for i in edges for j in edges if i != j]
    ports = reserve_ports(len(directions) + len(issuers), regional=True)
    specs = ports[:len(peers)]
    links = dict(zip(directions, ports[:len(directions)], strict=True))
    ownership = dict(zip(issuers, ports[len(directions):], strict=True))

    def state(index, name):
        return json.loads((paths[index] / "state" / name).read_text())

    @contextmanager
    def serve(index):
        path, ports = paths[index], specs[index]
        log = path / "server.log"
        server_env = dict(env, RUST_LOG="pulsebeam=info" if profile_seconds else (
            "pulsebeam=info,pulsebeam::cluster=debug"
        ))
        with log.open("ab") as output, subprocess.Popen([
            str(binary), "--config", str(path / "server.toml"), "--data-dir", str(path / "state"),
            "--iface", "lo", "--rtc-port", str(ports["rtc"]), "--utc-policy", str(policy),
            "--http-listen", f"127.0.0.1:{ports['http']}",
            "--internal-listen", f"127.0.0.1:{ports['internal']}",
        ], cwd=path, env=server_env, stdout=output, stderr=subprocess.STDOUT) as node:
            try:
                wait_for(node, lambda deadline: (
                    request(ports["internal"], "/healthz", deadline=deadline)[0] == 200
                    and (index not in edges or request(ports["http"], "/api/v1/native/webrtc", deadline=deadline)[0] == 405)
                ), "internal and signaling listeners did not become live", startup=True)
                yield node
            except Exception:
                print(log.read_text(errors="replace"))
                if node.poll() is None:
                    try:
                        _, metrics, _ = request(ports["internal"], "/metrics")
                        print("\n".join(line for line in metrics.decode().splitlines()
                                        if line.startswith(("pulsebeam_fabric", "regional_", "fabric_rtp"))))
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
    # Interest capacity counts selectors per handle, not distinct publications.
    # Budget concurrent discovery, lookup and receiver preparation for the
    # largest wave, including overlap while handles are being replaced.
    interests = 64 if recovery else max(64, 8 * max(fanouts))
    roster = f'''[cluster.deployment.fabric.roster]
    ceiling = 1232
    namespaces = ["{fixture['registry']['projectId']}/release-roster"]
    normal_bps = 100000000
    failover_bps = 100000000
    interests = {interests}
    declarations = 16
    repair = true
    gateways = []
    '''
    for i, path in enumerate(paths):
        leaf = base64.urlsafe_b64encode((path / "tls.der").read_bytes()).decode().rstrip("=")
        roster += f'''
        [[cluster.deployment.fabric.roster.routers]]
        id = "{i + 1}"
        member = "{ids[i]}"
        edge = {json.dumps(i in edges)}
        region = 1
        name = "node-{i}.smoke.test"
        certificate_der = "{leaf}"
        '''
    for i, j in directions:
        if i > j:
            continue
        roster += '''
        [[cluster.deployment.fabric.roster.links]]
        session_bps = 100000000
        feedback_ms = 40
        feedback_age_ms = 1000
        setup_ms = 3000
        active_ssrcs = 4
        epoch_ssrcs = 8
        '''
        for local, remote in ((i, j), (j, i)):
            end = links[local, remote]
            roster += f'''
            [[cluster.deployment.fabric.roster.links.ends]]
            router = "{local + 1}"
            tcp = "[::1]:{end['control']}"
            udp_port = {end['wan']}
            qualified_payload = 1232
            egress = 1
            qualified_bps = 200000000
            '''
    configs = []
    for index, (path, ports) in enumerate(zip(paths, specs, strict=True)):
        config = path / "server.toml"
        contents = f'''[cluster]
        id = "release-contract"
        topology = "multi_node"
        advertise_host = "::1"
        [cluster.gossip]
        listen = "[::1]:{ports['gossip']}"
        [cluster.deployment]
        '''
        if index in edges:
            contents += f'''
            boot_admission = true
            [cluster.deployment.ownership]
            local_node = "{ids[index]}"
            local_generation = 1
            authority_epoch = "01010101010101010101010101010101"
            receipt_key_file = {json.dumps(str(path / 'receipt.pkcs8'))}
            '''
            for peer in edges:
                if peer == index:
                    continue
                contents += f'''
                [[cluster.deployment.ownership.peers]]
                node = "{ids[peer]}"
                generation = 1
                receipt_key = "{fixture['receipts'][peer]}"
                [cluster.deployment.ownership.peers.tls]
                listen = "[::1]:{ownership[index, peer]['control']}"
                endpoint = "[::1]:{ownership[peer, index]['control']}"
                peer_name = "node-{peer}.smoke.test"
                certificate_pem = {json.dumps(str(path / 'tls.pem'))}
                private_key_pem = {json.dumps(str(path / 'tls-key.pem'))}
                peer_ca_pem = {json.dumps(str(directory / 'ca.pem'))}
                peer_certificate_der = {json.dumps(str(paths[peer] / 'tls.der'))}
                '''
        else:
            contents += f'transit_member = "{ids[index]}"\n'
        contents += f'''
        [[cluster.deployment.fabric.credentials]]
        router = "{index + 1}"
        certificate_pem = {json.dumps(str(path / 'tls.pem'))}
        private_key_pem = {json.dumps(str(path / 'tls-key.pem'))}
        peer_ca_pem = {json.dumps(str(directory / 'ca.pem'))}
        {roster}
        '''
        config.write_text(contents)
        configs.append(contents)
        if index in edges:
            subprocess.run([
                str(binary), "--config", str(config), "--data-dir", str(path / "state"),
                "--enroll-regional-boots",
            ], cwd=path, env=env, timeout=10, check=True)

    def bootstrap(*, room="release-roster", authenticated=True):
        port = specs[0]["http"]
        token = fixture["token"] if authenticated else None
        with socket.socket(socket.AF_INET6, socket.SOCK_DGRAM) as udp:
            udp.bind(("::1", 0))
            candidate = f"[::1]:{udp.getsockname()[1]}"
            offer = json.loads(subprocess.check_output(
                [fixture_tool, "--native-offer", candidate, room], env=env, timeout=5,
            ))
            status, body, location = request(port, "/api/v1/native/rtp", method="POST",
                                             body=offer, token=token, idempotency_key=uuid.uuid4())
            if status == 201:
                answer = json.loads(body)
                assert answer["room_id"] == room and answer["participant_id"] == "fixture"
                assert location == "/api/v1/native/" + answer["connection_id"]
                peer = answer["association"]
                assert peer["role"] == "edge" and len(peer["fingerprint_sha256"]) == 32
                assert f"[::1]:{specs[0]['rtc']}" in peer["candidates"]
                assert request(port, location, method="DELETE", token=token)[0] == 204
            return status

    def authorized():
        status = bootstrap()
        assert status in {201, 503}, status
        return status == 201

    def peer_ready():
        status, metrics, _ = request(specs[0]["internal"], "/metrics")
        return status == 200 and b"pulsebeam_fabric_sessions_live 1" in metrics.splitlines()

    def peer_floor(index=0, peer=1):
        floors = dict(state(index, "regional-generations.json")["floors"])
        floor = floors[ids[peer]]
        return (floor["generation"], floor["source"]["direct"]["media_leaf"])

    if recovery:
        return active_relay_recovery(serve, specs, ids, lambda: state(2, "membership-state.json")["generation"],
                                     media_tool, directory, env, fixture, bootstrap)

    with serve(0) as first:
        assert bootstrap(authenticated=False) == 401
        assert bootstrap() == 503
        with serve(1):
            wait_for(first, authorized, "scoped admission did not become available")
            wait_for(first, peer_ready, "authenticated direct control not reported available")
            assert bootstrap(room="out-of-scope") == 403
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
                "compilation_mode": compilation_mode,
                "binary_sha256": sha256(binary),
                "media_witness_sha256": sha256(media_tool),
                "host": {"kernel": platform.release(), "architecture": platform.machine(),
                         "available_logical_cpus": len(os.sched_getaffinity(0))},
                "topology": "two processes, one routed loopback path, clients on the same host",
                "workload": "one numbered 160x96 I420 source at 10 FPS, libwebrtc peer encoding",
                "requested_codec": profile_codec,
                "requested_transport": profile_transport,
                "interest_capacity": interests,
                "sample_seconds": profile_seconds,
                "samples": [],
            }
            output = Path(env["TEST_UNDECLARED_OUTPUTS_DIR"]) / "release-profile.json"
            print("release profile:", json.dumps(report), flush=True)
            for fanout, wave in zip(fanouts, fixture["waves"], strict=True):
                clients = {"tokens": wave["tokens"], "codec": profile_codec, "transport": profile_transport}
                sample = run_profile([*command, wave["publisher"]], clients,
                                     [first, restarted], specs, fanout, profile_seconds, env)
                report["samples"].append(sample)
                output.write_text(json.dumps(report, indent=2) + "\n")
                assert sample["exit"] == 0, f"clients failed at fanout {fanout}"


def active_relay_recovery(serve, specs, ids, relay_generation, media_tool, directory, env, fixture, bootstrap):
    def url(index):
        return f"http://127.0.0.1:{specs[index]['http']}"

    def metric_at(index, expected):
        status, metrics, _ = request(specs[index]["internal"], "/metrics")
        return status == 200 and expected.encode() in metrics.splitlines()

    def connected():
        return all(metric_at(index, f"pulsebeam_fabric_sessions_live {count}")
                   for index, count in enumerate((1, 2, 2, 1)))

    def wait_marker(witness, name, timeout):
        deadline = time.monotonic() + timeout
        while not (coordination / name).is_file():
            assert witness.poll() is None, f"media witness exited before {name}: {witness.returncode}"
            assert time.monotonic() < deadline, f"media witness did not reach {name}"
            time.sleep(0.025)

    [wave] = fixture["waves"]
    coordination = directory / "witness"
    coordination.mkdir()
    command = [media_tool, url(1), url(0), f"http://127.0.0.1:{specs[0]['internal']}/metrics",
               "0", wave["publisher"]]
    clients = {"tokens": wave["tokens"],
               "recovery": {"direct": url(3), "coordination": str(coordination)}}
    with ExitStack() as stack:
        affected = stack.enter_context(serve(0))
        assert bootstrap(authenticated=False) == 401
        assert bootstrap() == 503
        origin, direct = (stack.enter_context(serve(index)) for index in (1, 3))
        wait_for(affected, lambda: bootstrap() == 201, "ownership admission depended on a transit router")
        relay = stack.enter_context(serve(2))
        wait_for(affected, connected, "relay and direct Fabric sessions did not activate")
        status = bootstrap()
        assert status == 201, status
        assert bootstrap(room="out-of-scope") == 403
        prior = relay_generation()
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

                wait_for(restarted, lambda: connected() and relay_generation() == prior + 1,
                         "fresh relay boot did not restore both Fabric sessions")
                eligible_ms = round((time.monotonic() - started) * 1000)
                (coordination / "restored").touch()
                stdout, _ = witness.communicate(timeout=40)
                assert witness.returncode == 0, stdout
            finally:
                stop(witness)
        cleanup = time.monotonic()
        wait_for_cleanup([affected, origin, direct], [specs[i] for i in (0, 1, 3)])
        return {
            "scope": "installed local Linux x86_64 loopback only", "outcome": "interrupted_then_reacquired",
            "topology": {"origin": ids[1], "relay": ids[2], "affected": ids[0], "direct": ids[3],
                         "routed_path": [ids[1], ids[2], ids[0]], "direct_path": [ids[1], ids[3]],
                         "alternate_routed_path": False},
            "relay_restart": {"clock": "host monotonic milliseconds since relay stop requested",
                              "stopped_ms": stopped_ms, "restart_requested_ms": restart_ms,
                              "qualified_ms": eligible_ms, "prior_generation": prior,
                              "recovered_generation": relay_generation()},
            "media": json.loads(stdout),
            "cleanup_seconds": time.monotonic() - cleanup,
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--local", required=True, type=Path)
    parser.add_argument("--auth-fixture", required=True, type=Path)
    parser.add_argument("--media-witness", required=True, type=Path)
    parser.add_argument("--compilation-mode", required=True)
    parser.add_argument("--profile-viewers", type=int, nargs="+", default=[1])
    parser.add_argument("--profile-seconds", type=int, default=0)
    parser.add_argument("--profile-codec", choices=("h264", "av1"))
    parser.add_argument("--profile-transport", choices=("udp", "tcp"))
    args = parser.parse_args()
    if not (0 <= args.profile_seconds <= 60 and all(1 <= n <= 128 for n in args.profile_viewers)):
        parser.error("profile supports 1..128 viewers per point and up to 60 seconds per sample")
    if not args.profile_seconds and (args.profile_viewers != [1] or args.profile_codec or args.profile_transport):
        parser.error("a viewer sweep, codec or transport selection needs a nonzero profiling interval")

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
            args.profile_viewers, args.profile_seconds, args.profile_codec or "h264", args.profile_transport,
            args.compilation_mode,
        )
    if recovery is not None:
        receipt["installed_recovery"] = recovery
    receipt["regional_media"] = "passed"
    (Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]) / "regional-media-receipt.json").write_text(
        json.dumps(receipt, indent=2, sort_keys=True) + "\n",
    )


if __name__ == "__main__":
    main()
