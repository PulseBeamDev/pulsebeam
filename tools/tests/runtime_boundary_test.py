"""Enforce Cargo dependency direction across runtime, fabric and edge."""

from pathlib import Path
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[2]
CRATES = ROOT / "crates"
DEPENDENCIES = {"dependencies", "dev-dependencies", "build-dependencies"}
BACKENDS = {"tokio", "tokio-util"}


def dependencies(table):
    for name, value in table.items():
        if name in DEPENDENCIES:
            for alias, dependency in value.items():
                yield dependency.get("package", alias) if isinstance(dependency, dict) else alias
        elif isinstance(value, dict):
            yield from dependencies(value)


def manifest(owner):
    return tomllib.loads((CRATES / owner / "Cargo.toml").read_text())


class RuntimeBoundaryTests(unittest.TestCase):
    def assert_no_dependency(self, owner, forbidden):
        invalid = set(dependencies(manifest(owner))) & forbidden
        self.assertFalse(invalid, f"{owner} has forbidden dependencies: {sorted(invalid)}")

    def test_sfu_has_no_direct_backend_dependencies(self):
        self.assert_no_dependency("pulsebeam", BACKENDS)

    def test_runtime_has_no_fabric_or_edge_dependency(self):
        self.assert_no_dependency("pulsebeam-runtime", {"pulsebeam-fabric", "pulsebeam"})

    def test_fabric_uses_runtime_not_backend_or_edge(self):
        self.assert_no_dependency("pulsebeam-fabric", BACKENDS | {"pulsebeam"})
        self.assertIn("pulsebeam-runtime", set(dependencies({
            "dependencies": manifest("pulsebeam-fabric")["dependencies"],
        })))

    def test_live_and_standalone_delivery_use_fabric_retention(self):
        owner = CRATES / "pulsebeam-fabric" / "src"
        local = (owner / "lib.rs").read_text()
        remote = (owner / "remote.rs").read_text()
        app = CRATES / "pulsebeam" / "src"
        worker = (app / "fabric_node/fabric_owner/worker_media.rs").read_text()
        route = (app / "route.rs").read_text()
        self.assertIn("fanout as local", worker)
        self.assertNotIn("mod fabric;", route)
        self.assertNotIn("mod local;", worker)
        self.assertIn("Retained<Image<P>>", local)
        self.assertNotIn("LocalBuffer", local + remote)
        self.assertNotIn("PreparedTx", local + remote)

    def test_quic_reconciles_bindings_on_lifecycle_not_output(self):
        path = CRATES / "pulsebeam" / "src/native_quic/projection/receivers.rs"
        source = path.read_text()
        owner, output = source.split("fn stage_receiver_output(", 1)
        output = output.split("#[cfg(test)]", 1)[0]
        self.assertIn("fn apply_fabric_receiver_changes(", owner)
        self.assertIn("subscriber.reconcile_branch(", owner)
        self.assertIn("core.pop_quic_fabric_reader(", output)
        self.assertIn("subscribers.by_branch.get(&branch)", output)
        self.assertNotIn("in &mut subscribers.owned", output)
        self.assertNotIn(".install_quic_data_branch(", output)
        self.assertNotIn(".install_quic_rtp_branch(", output)

    def test_rtc_dispatch_consumes_live_readiness(self):
        shard = CRATES / "pulsebeam" / "src/fabric_node"
        source = (shard / "core.rs").read_text()
        router = (shard / "router.rs").read_text()
        for plane in ("data", "rtp"):
            with self.subTest(plane=plane):
                dispatch = source.split(f"fn dispatch_fabric_{plane}_ready(", 1)[1]
                dispatch = dispatch.split("\n    fn ", 1)[0]
                self.assertIn("pop_fabric_live_readiness(source)", dispatch)
                self.assertNotIn(f"fn drain_fabric_{plane}(", source)
        self.assertNotIn("fn fabric_destinations(", router)
        resident = source.split("mod fabric_tests;", 1)[0]
        self.assertNotIn("RunnableJoins", resident)
        self.assertNotIn("JoinSet<StartedRtc>", resident)
        self.assertNotIn("WriterRetirementWake", resident)
        self.assertNotIn("poll_disposition", resident)
        self.assertNotIn("RtcLink::register", resident)
        self.assertNotIn("rtc_install::Resident", (shard / "routing_port.rs").read_text())

    def test_socket_classification_uses_exact_runtime_recipients(self):
        source = CRATES / "pulsebeam" / "src"
        classifier = (source / "socket_ingress.rs").read_text()
        worker = (source / "fabric_node/routing_port.rs").read_text()
        native = (source / "native_quic/projection.rs").read_text()
        bootstrap = (source / "native_quic/bootstrap/service.rs").read_text()
        native_owner = (source / "native_quic/owner.rs").read_text()
        rtc_owner = (source / "participant/owner.rs").read_text()
        tcp = (source / "ice_tcp.rs").read_text()
        self.assertIn("impl UdpIngress for Classifier", classifier)
        self.assertIn("target.port.offer(SocketInput::Rtc", classifier)
        self.assertIn("target.port.offer(SocketInput::Native", classifier)
        self.assertIn("port.install_inbox()", rtc_owner)
        self.assertIn("IngressInbox<SocketInput>", rtc_owner)
        self.assertNotIn("SocketInput", worker)
        self.assertIn("aliases.binding().ingress().install_inbox()", bootstrap)
        self.assertIn("IngressInbox<SocketInput>", native_owner)
        self.assertNotIn("scope.install(aliases", native + bootstrap)
        self.assertNotIn("submit_bootstrap(", worker + native)
        self.assertNotIn("Owner::pair(", worker + native)
        self.assertNotIn("link.receive(packet)", native)
        self.assertNotIn("RunnableJoins", native)
        self.assertNotIn("poll_disposition", native)
        self.assertNotIn("VecDeque<RoutingFact>", native + worker)
        self.assertIn("self.lifetimes.track(handle, join, output)", bootstrap)
        self.assertIn("resolve_addressed(self.cluster_id, self.node_id, packet)", tcp)
        self.assertNotIn("SocketInbox", classifier + worker)
        self.assertNotIn("LinkTransport", worker)
        self.assertNotIn("ShardFrame", worker)
        self.assertNotIn("send_link_frame(", worker)
        self.assertNotIn("bind_received_frame(", worker)
        self.assertNotIn("InboxSender", tcp)

    def test_shard_command_lane_is_retired(self):
        app = CRATES / "pulsebeam" / "src"
        worker = (app / "fabric_node/routing_port.rs").read_text()
        controller = (app / "control/controller.rs").read_text()
        core = (app / "fabric_node/core.rs").read_text()
        node = (app / "node.rs").read_text()
        for retired in ("ShardCommand", "command_backlog", "shard_command_rx", "shard_command_tx"):
            self.assertNotIn(retired, worker + controller + core + node)
        for retired in ("MaterializeQuic", "AuthorizationResult", "PublicationCutoffResult"):
            self.assertNotIn(retired, worker + controller)
        self.assertNotIn("NativeReady", worker)

    def test_worker_fabric_ingress_drives_routing_without_a_second_service(self):
        app = CRATES / "pulsebeam" / "src"
        node = (app / "node.rs").read_text()
        routing = (app / "fabric_node/routing_port.rs").read_text()
        ingress = (CRATES / "pulsebeam-fabric" / "src/media/worker/ingress.rs").read_text()
        self.assertNotIn("ShardWorker", node + routing)
        library = (app / "lib.rs").read_text()
        self.assertNotIn("mod shard;", library)
        self.assertNotIn("mod shard_update;", library)
        self.assertNotIn("ShardId", (app / "route.rs").read_text())
        self.assertNotIn("RoutingFixture", routing)
        self.assertIn("ingress.with_routing(routes)", node)
        self.assertIn("impl RoutingProjection for RoutingPorts", routing)
        self.assertIn("topology: RevisionApplication", routing)
        self.assertIn("self.topology.apply_with_retirement(", routing)
        self.assertNotIn("impl Service", routing)
        self.assertIn("routing.drive(io, cx)", ingress)

    def test_owner_delivery_does_not_use_retired_view_updates(self):
        app = CRATES / "pulsebeam" / "src"
        delta = (app / "fabric_node/fabric_owner/revision.rs").read_text()
        for retired in (
            "stage_transport_alias_retirement",
            "transport_alias_retirements",
            "RtcInstallReceipt",
            "stage_network_data_expectation",
            "stage_unavailable_network_repair",
            "stage_publisher_interest",
            "stage_publisher_data_observation",
        ):
            self.assertNotIn(retired, delta)

    def test_wan_route_targets_are_publications_without_role_discriminators(self):
        app = CRATES / "pulsebeam" / "src"
        for path, retired in (
            ("link/mod.rs", "enum ReceiveKind"),
            ("control/link.rs", "enum EndpointRole"),
            ("route.rs", "enum RouteAction"),
        ):
            self.assertNotIn(retired, (app / path).read_text())

    def test_fabric_owner_work_uses_the_resident_not_topology_revisions(self):
        app = CRATES / "pulsebeam" / "src"
        worker = (app / "fabric_node/routing_port.rs").read_text()
        node = (app / "node.rs").read_text()
        owner = (app / "fabric_node/fabric_owner.rs").read_text()
        updates = (app / "fabric_node/fabric_owner/revision.rs").read_text() + (
            (app / "fabric_node/updates.rs").read_text().split("\n#[cfg(test)]\nmod tests", 1)[0]
        )
        self.assertNotIn("feedback_rx", worker)
        self.assertNotIn("FeedbackRequest", worker)
        self.assertNotIn("feedback::channel()", node)
        self.assertNotIn("revision_channel(", node)
        self.assertIn("fabric_owner::attach(shard_id)", node)
        self.assertNotIn("rtc_install", owner)
        for owner_work in (
            "LocalFeedback", "local_feedback", "WorkerMediaInstall", "worker_media_install",
            "install_worker_media", "RetireWorkerMedia", "WorkerMediaWithdrawal",
            "worker_media_retirements", "stage_worker_media_retirement",
        ):
            self.assertNotIn(owner_work, updates)
        self.assertIn("core.receive_local_feedback(feedback, request.after)", owner)
        self.assertIn("Operation::WorkerMedia(install) => core.install_worker_media(&install)", owner)
        self.assertIn("self.withdrawals.try_send(batch)", owner)
        self.assertIn("execution.retire_worker_media(request)", owner)
        self.assertIn("execution.confirm_worker_media_drain(request.retirement, request.owner)", owner)
        self.assertIn("Some(&mut self.fabric_owner)", worker)
        self.assertEqual(updates.count("quic_update(QuicUpdate::FenceOutput, execution)"), 1)
        self.assertNotIn("fence_udp_writes", owner)
        self.assertNotIn("fence_tcp_writes", owner)

    def test_registered_udp_uses_the_runtime_writer_at_the_runnable(self):
        source = CRATES / "pulsebeam" / "src" / "fabric_node"
        core = (source / "core.rs").read_text().split("\nmod fabric_tests;", 1)[0]
        rtc = (source.parent / "participant/owner.rs").read_text()
        native = (source.parent / "native_quic/projection.rs").read_text()
        native_owner = (source.parent / "native_quic/owner.rs").read_text()
        native_output = (source.parent / "native_quic/output.rs").read_text()
        worker = (source / "routing_port.rs").read_text()
        self.assertIn("turn.poll_submit(io, cx)", rtc)
        registration = (source.parent / "participant/lifetimes.rs").read_text()
        self.assertIn(".attach(who, transport, port, config, installed)", core)
        self.assertIn("RtcLink::register(", registration)
        self.assertIn("try_register_reserved(reserved", rtc)
        self.assertIn("self.output.poll_settle(&mut self.port, io, cx)", native_owner)
        self.assertNotIn("ServerAssociation", native)
        self.assertNotIn("offer_datagram_authorized", native)
        for message in ("FabricWork", "FabricCompletion"):
            fields = native_owner.split(f"struct {message} {{", 1)[1].split("}", 1)[0]
            for owner in ("Association", "Session", "Installed"):
                self.assertNotIn(owner, fields)
        self.assertIn("turn.poll_submit(io, cx)", native_output)
        self.assertNotIn("submit_datagram(", native + native_owner + native_output)
        self.assertNotIn("UdpTxSlot", native + native_owner + native_output)
        self.assertNotIn("with_writer(", worker)
        self.assertNotIn("SocketOutput", worker)
        self.assertNotIn("max_gso_segments", worker)
        self.assertNotIn("max_gso_segments", (source.parent / "node.rs").read_text())
        self.assertIn("UdpWritePort::max_gso_segments", rtc)
        self.assertNotIn("crate::participant::Connection::new", core)
        self.assertNotIn("try_queue_registered_udp", core)
        self.assertNotIn("fence_remote_registered_udp", core)
        self.assertNotIn("write_completion:", rtc)
        self.assertIn("PendingUdpDrain<Handoff>", rtc)
        self.assertNotIn("PendingUdpDrain<Handoff>", core)
        self.assertNotIn("PreparedUdpWrite<Handoff>", core)
        self.assertNotIn("OutputCredit", rtc)
        self.assertNotIn("REGISTERED_RTC_LIMIT", core)
        self.assertNotIn("poll_inline_rtc", worker)
        self.assertNotIn("bind_inline_udp", worker)

    def test_nodes_use_only_admitted_fabric_wan_hosts(self):
        app = CRATES / "pulsebeam" / "src"
        node = (app / "node.rs").read_text()
        link = (app / "link/mod.rs").read_text()
        adapter = (app / "link/wan_host.rs").read_text()
        for retired in ("mod host;", "mod codec;", "ReverseCodec"):
            self.assertNotIn(retired, link)
        for retired in ("SocketHost", "link_listen", "with_link_listener", "with_link_control"):
            self.assertNotIn(retired, node)
        self.assertIn("wan_host::bind(", node)
        self.assertIn("fabric::Service::bind(", adapter)
        self.assertNotIn("struct Service", adapter)
        self.assertIn("add_enrolled_border", node)
        self.assertIn("add_enrolled_ownership_peer", node)

    def test_workspace_does_not_resolve_retired_noq_backend(self):
        lock = tomllib.loads((ROOT / "Cargo.lock").read_text())
        noq = [pkg["name"] for pkg in lock["package"]
               if pkg["name"] == "noq" or pkg["name"].startswith("noq-")]
        self.assertFalse(noq, f"workspace resolves retired Noq packages: {noq}")


if __name__ == "__main__":
    unittest.main()
