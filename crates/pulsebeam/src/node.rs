use anyhow::{Context, Result};
use pulsebeam_core::auth::KeyRegistry;
use pulsebeam_queue as mailbox;
use pulsebeam_runtime::net::UdpMode;
use pulsebeam_runtime::net::tcp::TcpListener;
use pulsebeam_runtime::rand;
use pulsebeam_runtime::rand::SeedableRng;
#[cfg(feature = "sim")]
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::future::Future;
use std::net::{Ipv6Addr, SocketAddr};
use std::time::Duration;

use crate::clock::WallAnchor;
use pulsebeam_rtc::LocalCandidate;
use pulsebeam_runtime::sync::CancellationToken;
use pulsebeam_runtime::task::JoinSet;
use tower_http::compression::CompressionLayer;
use tower_http::decompression::RequestDecompressionLayer;

use crate::cluster::ProvisionedPeer;
use crate::control::api;
#[cfg(feature = "sim")]
pub use crate::control::controller::ownership::sim::SimOwnershipPeer;
use crate::control::controller::{ControllerActor, FabricRuntime, PeerNetwork};
use crate::control::steering::Steering;
use crate::id::ShardId;
use crate::shard::worker::ShardWorker;

/// Defines how a service listener is acquired.
enum ListenerSource {
    /// Bind to this address internally.
    Bind(SocketAddr),
    /// Use this pre-bound listener.
    PreBound(TcpListener),
}

pub(crate) use pulsebeam_runtime::net::tcp::bind as bind_tcp_listener;
use pulsebeam_runtime::rt::{DataExecutor, ExecutionConfig, WorkerOccupancies};
use std::num::NonZeroUsize;

const RESIDENT_CEILING: NonZeroUsize = NonZeroUsize::new(1 << 20).unwrap();
const CONTROL_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

type SteeringFactory =
    Box<dyn FnOnce(&[pulsebeam_udp::BoundUdpSocket]) -> Result<Box<dyn Steering>> + Send>;

pub use crate::ice_tcp::Limits as IceTcpLimits;
pub use pulsebeam_agent_quic::transport::server_tls::ServerTls as NativeQuicTls;

/// Media TCP is independent of HTTP signaling and metrics listeners.
#[derive(Clone, Debug)]
pub enum IceTcpConfig {
    Disabled,
    Passive {
        bind: SocketAddr,
        limits: IceTcpLimits,
    },
}

struct NativeQuic {
    host: String,
    tls: NativeQuicTls,
}

/// The generation and media pin of an enrolled node on a simulated authenticated lane.
#[cfg(feature = "sim")]
#[derive(Clone, Copy)]
pub struct SimRegionalBoot {
    pub generation: std::num::NonZeroU64,
    pub media_leaf: pulsebeam_link::PeerFingerprint,
}

#[cfg(feature = "sim")]
type SimEnrolledPort = (
    crate::cluster::SimLinkCost,
    pulsebeam_runtime::sync::mpsc::Receiver<(SimRegionalBoot, pulsebeam_link::PeerControl)>,
);

/// Local services to compose. Peer roles on individual regional adjacencies
/// remain part of the authenticated region tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeRole {
    Standalone,
    Edge,
    Combined,
    PeerOnly,
}

impl NodeRole {
    fn has_edge(self) -> bool {
        self != Self::PeerOnly
    }
}

#[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdmissionResidence {
    pub connection: crate::entity::ConnectionId,
    pub service: usize,
    pub worker: usize,
    pub socket_service: Option<usize>,
    pub rtc_resident: Option<usize>,
}

#[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
pub(crate) struct AdmissionPlacement {
    pub(crate) order: std::collections::VecDeque<usize>,
    pub(crate) active: pulsebeam_runtime::sync::mpsc::Sender<AdmissionResidence>,
    pub(crate) services: Vec<(usize, usize, Option<usize>)>,
}

pub struct NodeBuilder {
    role: Option<NodeRole>,
    #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
    runtime_control:
        Option<pulsebeam_runtime::sync::mpsc::Sender<pulsebeam_runtime::rt::MigrationHandle>>,
    #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
    admission_placement: Option<AdmissionPlacement>,
    #[cfg(feature = "sim")]
    sim_startup_notification: Option<pulsebeam_runtime::sync::mpsc::Sender<()>>,
    #[cfg(feature = "sim")]
    sim_ownership_peer: Option<SimOwnershipPeer>,
    #[cfg(feature = "sim")]
    sim_regional_ports: BTreeMap<pulsebeam_core::identity::NodeId, crate::cluster::mesh::Port>,
    #[cfg(feature = "sim")]
    sim_enrolled_ports: BTreeMap<pulsebeam_core::identity::NodeId, SimEnrolledPort>,
    #[cfg(feature = "sim")]
    sim_regional_boot: Option<pulsebeam_runtime::sync::oneshot::Sender<SimRegionalBoot>>,
    #[cfg(feature = "sim")]
    sim_standby_control: Option<
        pulsebeam_runtime::sync::mpsc::Sender<crate::control::controller::SimStandbyControl>,
    >,
    data_threads: usize,
    current_runtime: bool,

    // Configuration
    local_addr: Option<SocketAddr>,
    external_addrs: Vec<SocketAddr>,
    advertise_bound_udp: bool,
    native_quic: Option<NativeQuic>,

    // Dependencies (Transport / Logic)
    rng: Option<rand::Rng>,
    udp_mode: UdpMode,
    time_source: crate::clock::reference::Source,

    // Services
    cluster: Option<crate::cluster::Options>,
    region_tree: Option<crate::cluster::RegionTree>,
    protected_base_stream_bps: Option<std::num::NonZeroU64>,
    operator_socket: bool,
    operator_listener: Option<std::os::unix::net::UnixListener>,
    provisioned_peers: Vec<ProvisionedPeer>,
    enrolled_boot: Option<(
        crate::cluster::admission::LocalBoot,
        Vec<crate::cluster::EnrolledPeer>,
    )>,
    publisher_handoff_store: Option<crate::cluster::handoff::Store>,
    link_control: Option<pulsebeam_runtime::sync::oneshot::Sender<crate::link::Control>>,
    http_api: Option<ListenerSource>,
    key_registry: Option<KeyRegistry>,
    internal_metrics: Option<ListenerSource>,
    steering: Option<SteeringFactory>,

    /// When `true`, UDP candidates are suppressed so that clients are forced
    /// to use the TCP path. Used in simulation tests that exercise TCP-only
    /// connectivity.
    tcp_only: bool,

    /// When `true`, TCP candidates are suppressed. This lets tests that model
    /// UDP datagram loss select exactly the transport their shaper controls.
    udp_only: bool,
    ice_tcp: Option<IceTcpConfig>,

    max_connections: Option<std::num::NonZeroUsize>,
}

impl Default for NodeBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl NodeBuilder {
    pub fn new() -> Self {
        Self {
            role: None,
            #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
            runtime_control: None,
            #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
            admission_placement: None,
            #[cfg(feature = "sim")]
            sim_startup_notification: None,
            #[cfg(feature = "sim")]
            sim_ownership_peer: None,
            #[cfg(feature = "sim")]
            sim_regional_ports: BTreeMap::new(),
            #[cfg(feature = "sim")]
            sim_enrolled_ports: BTreeMap::new(),
            #[cfg(feature = "sim")]
            sim_regional_boot: None,
            #[cfg(feature = "sim")]
            sim_standby_control: None,
            data_threads: 1,
            current_runtime: false,
            local_addr: None,
            external_addrs: Vec::new(),
            advertise_bound_udp: false,
            native_quic: None,
            rng: None,
            udp_mode: UdpMode::Batch,
            #[cfg(not(test))]
            time_source: crate::clock::reference::Source::host(
                "/usr/share/zoneinfo/leap-seconds.list".into(),
                false,
            ),
            #[cfg(test)]
            time_source: crate::clock::reference::Source::Virtual {
                unix_nanos: || 1_700_000_000_000_000_000,
            },
            cluster: None,
            region_tree: None,
            protected_base_stream_bps: None,
            operator_socket: false,
            operator_listener: None,
            provisioned_peers: Vec::new(),
            enrolled_boot: None,
            publisher_handoff_store: None,
            link_control: None,
            http_api: None,
            key_registry: None,
            internal_metrics: None,
            steering: {
                #[cfg(feature = "sim")]
                {
                    Some(Box::new(crate::control::steering::sim::attach))
                }
                #[cfg(not(feature = "sim"))]
                {
                    None
                }
            },
            tcp_only: false,
            udp_only: false,
            ice_tcp: None,
            max_connections: None,
        }
    }

    /// Select local edge and peer services. If omitted, a multi-node cluster
    /// starts combined and a single-node or unclustered node starts standalone.
    pub fn with_role(mut self, role: NodeRole) -> Self {
        self.role = Some(role);
        self
    }

    /// Observe logical execution placement in conformance tests.
    #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
    pub fn with_runtime_control(
        mut self,
        control: pulsebeam_runtime::sync::mpsc::Sender<pulsebeam_runtime::rt::MigrationHandle>,
    ) -> Self {
        self.runtime_control = Some(control);
        self
    }

    /// Notify when the controller mailbox exists, before controller spawn and HTTP binding.
    #[cfg(feature = "sim")]
    pub fn with_sim_admission_placement(
        mut self,
        workers: impl IntoIterator<Item = usize>,
        active: pulsebeam_runtime::sync::mpsc::Sender<AdmissionResidence>,
    ) -> Self {
        self.admission_placement = Some(AdmissionPlacement {
            order: workers.into_iter().collect(),
            active,
            services: Vec::new(),
        });
        self
    }

    #[cfg(feature = "sim")]
    pub fn with_sim_startup_notification(
        mut self,
        notification: pulsebeam_runtime::sync::mpsc::Sender<()>,
    ) -> Self {
        self.sim_startup_notification = Some(notification);
        self
    }

    /// Attach a scripted peer identity and receipt-fact input in simulation.
    #[cfg(feature = "sim")]
    pub fn with_sim_ownership_peer(mut self, peer: SimOwnershipPeer) -> Self {
        self.sim_ownership_peer = Some(peer);
        self
    }

    /// Supply the authenticated regional control boundary in virtual time.
    #[cfg(feature = "sim")]
    pub fn with_sim_regional_port(
        mut self,
        peer: pulsebeam_core::identity::NodeId,
        roles: (
            crate::cluster::SimRegionalRole,
            crate::cluster::SimRegionalRole,
        ),
        cost: crate::cluster::SimLinkCost,
        sessions: pulsebeam_runtime::sync::mpsc::Receiver<pulsebeam_link::PeerControl>,
    ) -> Self {
        self.sim_regional_ports.insert(
            peer,
            crate::cluster::mesh::Port {
                sessions,
                roles,
                cost: crate::cluster::mesh::LinkCost::Sim(cost),
            },
        );
        self
    }

    /// Exercise the real owner and encoder request path during simulation.
    #[cfg(feature = "sim")]
    pub fn with_sim_standby_control(
        mut self,
        control: pulsebeam_runtime::sync::mpsc::Sender<
            crate::control::controller::SimStandbyControl,
        >,
    ) -> Self {
        self.sim_standby_control = Some(control);
        self
    }

    /// Cap installed, pending, and retiring connections. Bootstrap leases do not consume slots.
    pub fn max_connections(mut self, limit: Option<std::num::NonZeroUsize>) -> Self {
        self.max_connections = limit;
        self
    }

    /// Set the number of local data-plane workers.
    pub fn data_threads(mut self, data_threads: usize) -> Self {
        assert!(data_threads > 0, "a node needs at least one data thread");
        self.data_threads = data_threads;
        self
    }

    /// Keep each logical worker on the caller's local runtime in simulation.
    pub fn with_current_runtime(mut self) -> Self {
        self.current_runtime = true;
        self
    }

    fn execution_config(&self) -> Result<ExecutionConfig> {
        let workers = NonZeroUsize::new(self.data_threads).context("missing dataplane workers")?;
        let capacity = self
            .max_connections
            .map_or(RESIDENT_CEILING, |limit| limit.min(RESIDENT_CEILING));
        Ok(if self.current_runtime {
            ExecutionConfig::on_current_runtime(workers, capacity)
        } else {
            ExecutionConfig::new(workers, capacity)
        })
    }

    /// Serve authenticated native QUIC on the RTC UDP port using this DNS authority and TLS identity.
    pub fn with_native_quic(mut self, host: String, tls: NativeQuicTls) -> Self {
        self.native_quic = Some(NativeQuic { host, tls });
        self
    }

    /// Set the local bind address for UDP/TCP transports.
    /// Ignored if transports are injected manually.
    pub fn local_addr(mut self, addr: SocketAddr) -> Self {
        self.local_addr = Some(addr);
        self
    }

    /// Set multiple external addresses (e.g. dual-stack IPv4/IPv6) advertised to peers.
    pub fn external_addrs(mut self, addrs: Vec<SocketAddr>) -> Self {
        self.external_addrs = addrs;
        self
    }

    /// Advertise the UDP addresses assigned by the kernel after binding.
    ///
    /// This is for a loopback caller binding `:0`; production deployments
    /// should continue to provide stable external addresses explicitly.
    pub fn advertise_bound_udp(mut self) -> Self {
        self.advertise_bound_udp = true;
        self
    }

    /// Supply OS-seeded randomness in production, including for ownership capabilities.
    /// Deterministic seeds are only suitable for tests and simulation.
    pub fn rng(mut self, rng: rand::Rng) -> Self {
        self.rng = Some(rng);
        self
    }

    /// Set either scalar or batch mode. Default to batch.
    pub fn with_udp_mode(mut self, mode: UdpMode) -> Self {
        self.udp_mode = mode;
        self
    }

    /// Expose regional media controls to the trusted process owner.
    pub fn with_provisioned_link_control(
        mut self,
        ready: pulsebeam_runtime::sync::oneshot::Sender<crate::link::Control>,
    ) -> Self {
        self.link_control = Some(ready);
        self
    }

    /// Enable the private ownership socket in the provisioned node's data directory.
    pub fn with_operator_socket(mut self, enabled: bool) -> Self {
        self.operator_socket = enabled;
        self
    }

    /// Opt into trusted-network membership. This does not change room placement.
    pub fn with_cluster(mut self, options: crate::cluster::Options) -> Self {
        self.cluster = Some(options);
        self
    }

    /// Configure the HTTP Signaling API to bind to the specified address.
    pub fn with_http_api(mut self, addr: SocketAddr) -> Self {
        self.http_api = Some(ListenerSource::Bind(addr));
        self
    }

    pub fn with_key_registry(mut self, key_registry: KeyRegistry) -> Self {
        self.key_registry = Some(key_registry);
        self
    }

    /// Configure the HTTP Signaling API to use a pre-bound listener.
    /// Useful for testing with port 0 (ephemeral ports).
    pub fn with_http_api_listener(mut self, listener: impl Into<TcpListener>) -> Self {
        self.http_api = Some(ListenerSource::PreBound(listener.into()));
        self
    }

    /// Configure the Internal Metrics server to bind to the specified address.
    pub fn with_internal_metrics(mut self, addr: SocketAddr) -> Self {
        self.internal_metrics = Some(ListenerSource::Bind(addr));
        self
    }

    /// Configure the Internal Metrics server to use a pre-bound listener.
    pub fn with_internal_metrics_listener(mut self, listener: impl Into<TcpListener>) -> Self {
        self.internal_metrics = Some(ListenerSource::PreBound(listener.into()));
        self
    }

    /// Install an optional UDP steering extension after PulseBeam binds its sockets.
    ///
    /// The extension owns how steering is implemented; PulseBeam only supplies
    /// the bound reuseport sockets and consumes the generic `Steering` trait.
    pub fn with_steering<F>(mut self, attach: F) -> Self
    where
        F: FnOnce(&[pulsebeam_udp::BoundUdpSocket]) -> Result<Box<dyn Steering>> + Send + 'static,
    {
        self.steering = Some(Box::new(attach));
        self
    }

    /// Suppress UDP host candidates so that only the TCP passive candidate is
    /// advertised. Clients that support TCP active will be forced onto TCP.
    /// Useful for integration / simulation tests that exercise the TCP path.
    pub fn tcp_only(mut self) -> Self {
        self.tcp_only = true;
        self.udp_only = false;
        self.ice_tcp = None;
        self
    }

    /// Suppress TCP candidates so that clients use UDP. This is useful when a
    /// test intentionally applies datagram loss and must not silently select a
    /// reliable stream transport that the datagram shaper does not model.
    pub fn udp_only(mut self) -> Self {
        self.udp_only = true;
        self.tcp_only = false;
        self.ice_tcp = Some(IceTcpConfig::Disabled);
        self
    }

    /// Configure media ICE-TCP explicitly. A disabled fallback creates no media
    /// TCP listener, executor, tasks, shard inboxes or candidates.
    pub fn ice_tcp(mut self, config: IceTcpConfig) -> Self {
        self.udp_only = matches!(config, IceTcpConfig::Disabled);
        if self.udp_only {
            self.tcp_only = false;
        }
        self.ice_tcp = Some(config);
        self
    }

    /// Use an IANA leap-seconds.list as the UTC policy. Only attest unsmeared
    /// UTC if the host discipline is configured for it; a UTC/TAI pair cannot
    /// detect a smear applied to both clocks.
    pub fn host_utc_policy(mut self, path: impl Into<std::path::PathBuf>, unsmeared: bool) -> Self {
        self.time_source = crate::clock::reference::Source::host(path.into(), unsmeared);
        self
    }

    /// Inject the simulator's Unix clock, using the same authority and shard handoff.
    #[cfg(feature = "sim")]
    pub fn sim_utc_clock(mut self, unix_nanos: fn() -> i64) -> Self {
        self.time_source = crate::clock::reference::Source::Virtual { unix_nanos };
        self
    }

    /// Supply node-local UTC samples from virtual time. `None` models reference loss.
    #[cfg(feature = "sim")]
    pub fn sim_utc_reference(mut self, sample: fn() -> Option<i64>) -> Self {
        self.time_source = crate::clock::reference::Source::VirtualReference { sample };
        self
    }

    /// Attach the simulator's authenticated control carrier. Received boots are
    /// still admitted by the production generation-floor owner before use.
    #[cfg(feature = "sim")]
    pub fn with_sim_enrolled_regional_port(
        mut self,
        peer: pulsebeam_core::identity::NodeId,
        cost: crate::cluster::SimLinkCost,
        sessions: pulsebeam_runtime::sync::mpsc::Receiver<(
            SimRegionalBoot,
            pulsebeam_link::PeerControl,
        )>,
    ) -> Self {
        self.sim_enrolled_ports.insert(peer, (cost, sessions));
        self
    }

    #[cfg(feature = "sim")]
    pub fn with_sim_regional_boot_report(
        mut self,
        report: pulsebeam_runtime::sync::oneshot::Sender<SimRegionalBoot>,
    ) -> Self {
        self.sim_regional_boot = Some(report);
        self
    }

    /// Consumes the builder and runs the node until `shutdown` is cancelled.
    fn resolve_role(&self) -> Result<NodeRole> {
        use crate::cluster::{Role, Topology};
        let clustered = self
            .cluster
            .as_ref()
            .filter(|options| options.topology == Topology::MultiNode);
        let role = self.role.unwrap_or_else(|| {
            if clustered.is_some() {
                NodeRole::Combined
            } else {
                NodeRole::Standalone
            }
        });
        anyhow::ensure!(
            (role == NodeRole::Standalone) == clustered.is_none(),
            "standalone requires no multi-node cluster; edge, combined and peer-only require one"
        );
        let local_role = clustered.and_then(crate::cluster::Options::regional_role);
        match role {
            NodeRole::Edge => anyhow::ensure!(
                local_role.is_none_or(|role| role == Role::Edge)
                    && clustered.is_some_and(|options| {
                        options
                            .ownership_peers
                            .iter()
                            .all(|peer| peer.relay_from.is_none())
                    }),
                "an edge node cannot be configured for transit"
            ),
            NodeRole::PeerOnly => {
                anyhow::ensure!(
                    matches!(local_role, Some(Role::Router | Role::Gateway))
                        && clustered
                            .is_some_and(|options| !options.has_regional_origin_authority()),
                    "peer-only requires a provisioned router or gateway without catalog or media-origin authority"
                );
                anyhow::ensure!(
                    self.http_api.is_none()
                        && self.key_registry.is_none()
                        && self.native_quic.is_none()
                        && !self.operator_socket
                        && self.local_addr.is_none()
                        && self.external_addrs.is_empty()
                        && !self.advertise_bound_udp
                        && self.ice_tcp.is_none()
                        && !self.tcp_only
                        && !self.udp_only
                        && self.max_connections.is_none(),
                    "peer-only cannot configure client listeners or tenant authority"
                );
            }
            NodeRole::Standalone | NodeRole::Combined => {}
        }
        Ok(role)
    }

    pub async fn run(mut self, shutdown: CancellationToken) -> Result<()> {
        let role = self.resolve_role()?;
        let Some(options) = self.cluster.take() else {
            anyhow::ensure!(
                !self.operator_socket,
                "operator socket requires provisioned cluster configuration"
            );
            return self
                .run_services(
                    role,
                    shutdown,
                    crate::control::controller::OwnershipMode::Standalone,
                    None,
                )
                .await;
        };
        use crate::{cluster::Topology, control::controller::OwnershipMode};
        let ownership_mode = match options.topology {
            Topology::SingleNode => OwnershipMode::Standalone,
            Topology::MultiNode => OwnershipMode::Unavailable,
        };
        let has_configured_links =
            !options.ownership_peers.is_empty() || !options.enrolled_peers.is_empty();
        self.provisioned_peers = options.ownership_peers.clone();
        self.region_tree = options.region_tree.clone();
        self.protected_base_stream_bps = options.protected_base_stream_bps;
        if self.operator_socket {
            anyhow::ensure!(
                has_configured_links && self.key_registry.is_some(),
                "operator socket requires provisioned peers and a participant key registry"
            );
        }
        // Provisioned peers are durable handoff witnesses even without an edge.
        let handoff_directory = has_configured_links.then(|| options.data_dir.clone());
        let enrolled = options.enrolled_peers.clone();
        let mut membership = crate::cluster::Service::start(options).await?;
        let boot = membership.boot.take();
        let relay_node = crate::log::RelayNode {
            node: membership.incarnation().node_id,
            incarnation: membership.incarnation().generation_id,
        };
        let node_shutdown = shutdown.clone();
        membership
            .supervise(
                async move {
                    if let Some(boot) = boot {
                        self.region_tree
                            .as_mut()
                            .context("boot admission requires a region tree")?
                            .begin_boot_admission(boot.member)?;
                        self.enrolled_boot = Some((boot, enrolled));
                    }
                    if let Some(directory) = handoff_directory {
                        let operator_socket = self.operator_socket;
                        let (store, listener) =
                            pulsebeam_runtime::task::spawn_blocking(move || {
                                anyhow::Ok((
                                    crate::cluster::handoff::Store::open(&directory)?,
                                    operator_socket
                                        .then(|| {
                                            crate::control::controller::operator::bind(&directory)
                                        })
                                        .transpose()?,
                                ))
                            })
                            .await
                            .context("publisher ownership initialization worker failed")??;
                        self.publisher_handoff_store = Some(store);
                        self.operator_listener = listener;
                    }
                    self.run_services(role, node_shutdown, ownership_mode, Some(relay_node))
                        .await
                },
                shutdown,
            )
            .await
    }

    async fn run_services(
        self,
        role: NodeRole,
        shutdown: CancellationToken,
        ownership_mode: crate::control::controller::OwnershipMode,
        relay_node: Option<crate::log::RelayNode>,
    ) -> Result<()> {
        // Default to an IPv6-any listener and disable v6-only mode so one socket can serve
        // both IPv6 and IPv4 peers.
        let local_addr = self
            .local_addr
            .unwrap_or_else(|| SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0));
        let (udp_sockets, advertised_addrs) = if role.has_edge() {
            let advertised = self.advertised_udp_addrs()?;
            let sockets = bind_udp_sockets(
                local_addr,
                advertised.first().copied(),
                self.data_threads,
                self.udp_mode,
                self.native_quic.is_some(),
            )
            .await?;
            (sockets, advertised)
        } else {
            (Vec::new(), Vec::new())
        };
        self.run_bound(
            role,
            udp_sockets,
            advertised_addrs,
            shutdown,
            ownership_mode,
            relay_node,
        )
        .await
    }

    fn advertised_udp_addrs(&self) -> Result<Vec<SocketAddr>> {
        if self.external_addrs.is_empty() && !self.advertise_bound_udp {
            return Err(anyhow::anyhow!(
                "NodeBuilder requires external addresses; call `.external_addrs(...)` or `.advertise_bound_udp()` for loopback :0"
            ));
        }

        let advertised_addrs = self.external_addrs.iter().copied();

        let mut deduped = Vec::with_capacity(self.external_addrs.len());
        let mut seen = HashSet::with_capacity(self.external_addrs.len());
        for addr in advertised_addrs {
            if seen.insert(addr) {
                deduped.push(addr);
            }
        }
        let mut v4_addrs = Vec::new();
        let mut v6_addrs = Vec::new();
        for addr in deduped {
            if addr.is_ipv4() {
                v4_addrs.push(addr);
            } else {
                v6_addrs.push(addr);
            }
        }

        if v4_addrs.len() > 1 {
            return Err(anyhow::anyhow!(
                "NodeBuilder currently supports exactly one external IPv4 address"
            ));
        }
        if v6_addrs.len() > 1 {
            return Err(anyhow::anyhow!(
                "NodeBuilder currently supports at most one external IPv6 address"
            ));
        }

        let mut advertised_addrs = Vec::with_capacity(2);
        advertised_addrs.extend(v4_addrs);
        advertised_addrs.extend(v6_addrs);
        Ok(advertised_addrs)
    }

    async fn run_bound(
        self,
        role: NodeRole,
        udp_sockets: Vec<pulsebeam_udp::BoundUdpSocket>,
        advertised_addrs: Vec<SocketAddr>,
        shutdown: CancellationToken,
        ownership_mode: crate::control::controller::OwnershipMode,
        relay_node: Option<crate::log::RelayNode>,
    ) -> Result<()> {
        let data_threads = self.data_threads;
        let execution = self.execution_config()?;
        let local_addr = self
            .local_addr
            .unwrap_or_else(|| SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0));
        let mut control_tasks = JoinSet::new();
        let mut controller_task = JoinSet::new();
        let mut retired_shard_events = None;
        let mut controller_drain = Ok(());
        // The caller's token stops admission. Keep the existing workers and
        // their supporting I/O alive until the controller finishes retirement.
        let worker_shutdown = CancellationToken::new();
        let service_shutdown = CancellationToken::new();
        let tcp_shutdown = service_shutdown.child_token();
        let global_clock = crate::clock::reference::ClockService::start(self.time_source)
            .await
            .context("initializing the node media clock")?;
        // Initialised here so the global recorder is in place before anything
        // runs, but served after the shards exist — it needs their metrics lane.
        let internal_ctx = match self.internal_metrics {
            Some(source) => {
                let listener = match source {
                    ListenerSource::Bind(addr) => bind_tcp_listener(addr)
                        .await
                        .context("binding internal metrics")?,
                    ListenerSource::PreBound(l) => l,
                };
                Some(
                    internal::InternalContext::init(listener)
                        .context("failed to spawn internal server")?,
                )
            }
            None => None,
        };

        let spare_core = pulsebeam_runtime::rt::spare_core(data_threads);

        let shard_count = if role.has_edge() {
            debug_assert!(!udp_sockets.is_empty());
            udp_sockets.len()
        } else {
            data_threads
        };

        let quic_routes = crate::quic_routes::QuicRoutes::new();
        let (quic_authority, quic_tls) = if let Some(NativeQuic { host, tls }) = self.native_quic {
            anyhow::ensure!(
                !self.tcp_only && self.key_registry.is_some() && self.http_api.is_some(),
                "QUIC requires RTC UDP, native admission and a key registry"
            );
            anyhow::ensure!(
                pulsebeam_proto::valid_native_quic_host(&host),
                "invalid QUIC advertised DNS authority"
            );
            let port = advertised_addrs
                .first()
                .copied()
                .or_else(|| {
                    udp_sockets
                        .first()
                        .map(pulsebeam_udp::BoundUdpSocket::local_addr)
                })
                .map_or(0, |addr| addr.port());
            anyhow::ensure!(
                port != 0 && advertised_addrs.iter().all(|addr| addr.port() == port),
                "QUIC requires a common advertised RTC UDP port"
            );
            (Some((host, port)), Some(tls))
        } else {
            (None, None)
        };

        let steering = if role.has_edge() {
            self.steering
                .map(|attach| attach(&udp_sockets).context("attaching UDP steering"))
                .transpose()?
        } else {
            None
        };

        // This is the only owner of data-plane execution. The caller runtime
        // remains the control runtime for controller/API/metrics tasks.
        tracing::info!(workers = data_threads, "starting data workers");
        let mut shard_executor = DataExecutor::new(execution, worker_shutdown.clone()).await?;
        let occupancies = shard_executor.worker_occupancies();
        let workers = NonZeroUsize::new(shard_executor.worker_count())
            .context("missing dataplane workers")?;
        use pulsebeam_fabric::media::worker::{MediaIngress, MediaMesh, WorkerMedia};
        let (media_mesh, media_inboxes) =
            MediaMesh::new(workers, const { NonZeroUsize::new(256).unwrap() });
        let rtc_registrar = shard_executor.runnable_registrar();
        #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
        if let Some(control) = self.runtime_control
            && let Some(handle) = shard_executor.migration_handle()
        {
            let _ = control.try_send(handle);
        }

        let mut tcp_service = None;
        let mut link_results = Vec::new();
        let mut boot_results = Vec::new();
        #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
        let mut admission_placement = self.admission_placement;
        let result: Result<()> = async {
        let media_service_base = shard_count.checked_mul(3).context("media service identity exhausted")?;
        let bootstrap_service_base = media_service_base.checked_add(shard_executor.worker_count())
            .context("bootstrap service identity exhausted")?;
        for inbox in media_inboxes {
            let worker = inbox.worker();
            let id = media_service_base.checked_add(worker).context("media service identity exhausted")?;
            shard_executor.spawn_on(id, worker, move |startup| {
                let ingress = MediaIngress::attach(startup, inbox)?;
                Ok(pulsebeam_runtime::rt::ManagedService::new(ingress))
            }).await?;
        }
        let ice_aliases = role.has_edge().then(crate::ice_aliases::IceAliases::new);
        #[cfg(feature = "sim")]
        if let Some((socket, aliases)) = udp_sockets.first().zip(ice_aliases.as_ref()) {
            let aliases = aliases.clone();
            pulsebeam_runtime::net::install_ice_bootstrap_resolver(
                socket.local_addr(),
                move |packet, shard_count| {
                    let target = aliases.resolve(0, 0, packet).ok()??;
                    let owner = u16::try_from(target.address.shard().index()).ok()?;
                    (owner < shard_count).then_some(owner)
                },
            );
        }
        let tcp_config = self.ice_tcp.unwrap_or_else(|| {
            if self.udp_only || !role.has_edge() {
                IceTcpConfig::Disabled
            } else {
                IceTcpConfig::Passive {
                    bind: local_addr,
                    limits: IceTcpLimits::default(),
                }
            }
        });
        let mut candidates = sockets_to_candidates(&udp_sockets, &advertised_addrs);
        if self.tcp_only {
            candidates.clear();
        }
        tcp_service = match tcp_config {
            IceTcpConfig::Disabled => None,
            IceTcpConfig::Passive { bind, limits } => {
                limits.validate(shard_count)?;
                let (service, bound) = crate::ice_tcp::Service::start(
                    bind,
                    advertised_addrs.clone(),
                    crate::ice_tcp::Routing {
                        cluster_id: 0,
                        node_id: 0,
                        aliases: ice_aliases.clone().context("ICE-TCP requires a client edge")?,
                    },
                    limits,
                    shard_count,
                    spare_core,
                    shutdown.clone(),
                    tcp_shutdown.clone(),
                )
                .await
                .context("starting passive ICE-TCP")?;
                let tcp_addrs = if advertised_addrs.is_empty() {
                    vec![bound]
                } else {
                    advertised_addrs.clone()
                };
                candidates.extend(tcp_addrs.into_iter().map(LocalCandidate::TcpPassive));
                Some(service)
            }
        };


        let (shard_event_tx, mut shard_event_rx) = mailbox::bounded(
            const { core::num::NonZeroUsize::new(crate::shard::worker::SHARD_EVENT_CAPACITY).unwrap() },
        );
        let clock_origin = pulsebeam_runtime::time::Instant::now();
        let mut links = pulsebeam_link::LinkControl::new(move || {
            pulsebeam_link::LinkTime::from_nanos(u64::try_from(
                pulsebeam_runtime::time::Instant::now().saturating_duration_since(clock_origin).as_nanos(),
            ).unwrap_or(u64::MAX))
        }).map_err(|error| anyhow::anyhow!("creating Link owner: {error:?}"))?;
        let mut frame_rxs = Vec::with_capacity(shard_count);
        for _ in 0..shard_count {
            let (_, rx) = links.create_port().map_err(|error| anyhow::anyhow!("creating Link port: {error:?}"))?;
            frame_rxs.push(rx);
        }

        let mut rng = self.rng.ok_or_else(|| {
            anyhow::anyhow!(
                "NodeBuilder requires an RNG; call `.rng(...)` when constructing the node"
            )
        })?;

        // Ownership proofs must retain the full seed entropy, not a u64 child seed.
        let mut controller_rng = rand::Rng::from_rng(&mut rng);

        // One NTP<->Instant anchor for the whole node: read the wall clock once,
        // here, so every shard shares a timeline and nothing reads it again.
        let wall_anchor = WallAnchor::from(pulsebeam_runtime::net::ReceiveTime::now());
        let discovery_clock = self.enrolled_boot.as_ref().map(|_| global_clock.subscribe());

        let mut fabric_workers = Vec::with_capacity(shard_count);
        let mut quic_bootstraps = Vec::new();

        // Only built when something will scrape it, so a node without the
        // internal server never pays for a snapshot it would throw away.
        let stats_lane = if internal_ctx.is_some() {
            Some(mailbox::bounded::<
                Box<crate::shard::recorder::ShardStatsReport>,
            >(
                core::num::NonZeroUsize::new(
                    crate::shard::worker::STATS_CAPACITY.saturating_mul(shard_count.max(1)),
                )
                .ok_or_else(|| anyhow::anyhow!("stats queue capacity must be nonzero"))?,
            ))
        } else {
            None
        };
        let (stats_tx, stats_rx) = match stats_lane {
            Some((tx, rx)) => (Some(tx), Some(rx)),
            None => (None, None),
        };

        let mut view_writers = Vec::with_capacity(shard_count);
        let mut fabric_owners = Vec::with_capacity(shard_count);
        let mut rtc_installs = Vec::new();
        // Bounded control lane shared with HTTPS admission and other low-rate work.
        let (controller_command_tx, controller_command_rx) =
            mailbox::bounded(const { core::num::NonZeroUsize::new(16).unwrap() });

        struct ClientSocket {
            port: pulsebeam_runtime::rt::UdpPort,
            writer: pulsebeam_runtime::rt::UdpWritePort<crate::participant::batcher::Handoff>,
            #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
            service: usize,
        }
        let udp_sockets = udp_sockets.into_iter().map(Some).chain(std::iter::repeat_with(|| None));
        for (shard_idx, (udp_sock, frame_rx)) in udp_sockets.zip(frame_rxs).enumerate()
        {
            let shard_id = ShardId::new(shard_idx);
            let (update_writer, update_reader) = crate::shard_update::new_shard_update(shard_id);
            view_writers.push(update_writer);
            let (fabric_owner, fabric_owner_rx) = crate::shard::fabric_owner::channel();
            fabric_owners.push(fabric_owner);
            let shard_event_tx = shard_event_tx.clone();
            let shard_stats_tx = stats_tx.clone();
            let clock_rx = global_clock.subscribe();
            let rtc_clock = clock_rx.clone();
            let quic = if let Some(tls) = &quic_tls {
                let capacity = const { NonZeroUsize::new(crate::socket_ingress::UDP_INPUT_CAPACITY).unwrap() };
                let address = crate::socket_ingress::SocketAddress::prepare(capacity)?;
                let bootstrap = crate::native_quic::bootstrap::Bootstrap::new(tls, address.key(), quic_routes.clone())
                    .context("configuring QUIC bootstrap endpoint")?;
                Some((bootstrap, address))
            } else {
                None
            };
            let controller = controller_command_tx.clone();
            let worker = shard_idx
                .checked_rem(shard_executor.worker_count())
                .context("missing dataplane workers")?;
            let socket_output = if let Some(udp_sock) = udp_sock {
                use crate::socket_ingress::Classifier;
                use pulsebeam_runtime::rt::{ManagedService, UdpPump};

                let classifier = Classifier::new(
                    quic.as_ref().map(|_| quic_routes.clone()),
                    ice_aliases.clone().context("RTC socket requires a client edge")?,
                    shard_id,
                );
                let (announce, port) = pulsebeam_runtime::sync::oneshot::channel();
                let socket_id = shard_count.checked_add(shard_idx).context("socket service identity exhausted")?;
                let writer_id = socket_id.checked_add(shard_count).context("writer service identity exhausted")?;
                shard_executor.spawn_on(socket_id, worker, move |startup| {
                    let socket = udp_sock.activate()?;
                    let (pump, port, protected, writer) = UdpPump::attach_with_writer(startup, socket, classifier)?;
                    let _ = announce.send((port, protected, writer));
                    Ok(ManagedService::new(pump))
                }).await?;
                let (port, protected, writer) = port.await.context("socket pump did not publish its writer")?;
                shard_executor.spawn_on(writer_id, worker, move |_| Ok(ManagedService::new(writer))).await?;
                Some(ClientSocket {
                    port,
                    writer: protected,
                    #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
                    service: socket_id,
                })
            } else {
                None
            };
            let native = if let Some((bootstrap, address)) = quic {
                use crate::native_quic::bootstrap::{MAX_CONNECTIONS, Residents, SocketService};
                let socket = socket_output.as_ref().context("QUIC bootstrap requires UDP")?;
                let writer = socket.writer.clone();
                let id = bootstrap_service_base.checked_add(shard_idx)
                    .context("bootstrap service identity exhausted")?;
                let (fabric, work) = mailbox::bounded(
                    const { NonZeroUsize::new(MAX_CONNECTIONS).unwrap() },
                );
                let residents = Residents {
                    home: shard_id,
                    worker,
                    registrar: rtc_registrar.clone(),
                    writer,
                    controller,
                    fabric,
                };
                let (service, lifecycle) = SocketService::attach(
                    bootstrap, socket.port, &address, residents, shutdown.clone(),
                )?;
                shard_executor.spawn_on(id, worker, move |_| {
                    Ok(pulsebeam_runtime::rt::ManagedService::new(service))
                }).await?;
                quic_bootstraps.push(address);
                Some(crate::shard::quic::QuicShard::new(lifecycle, work))
            } else {
                None
            };
            let rtc_admission = socket_output.as_ref().map(|_| {
                let (port, installs) = crate::participant::rtc_install::rendezvous();
                let (residence, monitor) = crate::participant::lifetimes::channel();
                let stop = service_shutdown.child_token();
                let node_shutdown = shutdown.clone();
                control_tasks.spawn(async move {
                    if let Err(error) = monitor.run(stop).await {
                        tracing::error!(%error, "RTC owner lifecycle failed");
                        node_shutdown.cancel();
                    }
                });
                rtc_installs.push(port);
                (installs, residence)
            });
            let rtc_registrar = rtc_registrar.clone();
            let (publish_worker, attached_worker) = pulsebeam_runtime::sync::oneshot::channel();
            #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
            let (record, residence) = if admission_placement.is_some() {
                let (tx, rx) = pulsebeam_runtime::sync::oneshot::channel();
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };

            let launch =
                move |_: &mut pulsebeam_runtime::rt::WorkerStartup<'_>| -> std::io::Result<pulsebeam_runtime::rt::ManagedService<ShardWorker>> {
                    let worker = pulsebeam_runtime::rt::current_worker()
                        .ok_or_else(|| std::io::Error::other("missing worker startup scope"))?;
                    let media = WorkerMedia::current()?;
                    let mut shard = ShardWorker::new(
                        shard_id,
                        update_reader,
                        fabric_owner_rx,
                        shard_event_tx,
                        frame_rx,
                        clock_origin,
                        shard_stats_tx,
                        wall_anchor,
                        clock_rx,
                        media,
                    );
                    if let Some(native) = native {
                        shard.enable_quic(native);
                    }
                    #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
                    if let Some(record) = record {
                        let socket_service = socket_output.as_ref().map(|output| output.service);
                        let _ = record.send((shard_id.index(), worker, socket_service));
                    }
                    if let Some((output, (installs, residence))) = socket_output.zip(rtc_admission) {
                        shard.enable_rtc(installs, residence, output.writer, rtc_registrar, worker, rtc_clock);
                    }
                    let _ = publish_worker.send(worker);
                    Ok(pulsebeam_runtime::rt::ManagedService::new(shard))
                };

            shard_executor.spawn_on(shard_id.index(), worker, launch).await?;
            fabric_workers.push(attached_worker.await.context("Fabric consumer attachment")?);
            #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
            if let (Some(placement), Some(residence)) = (admission_placement.as_mut(), residence) {
                placement.services.push(residence.await.context("pinned service residence")?);
            }
        }

        control_tasks.spawn(global_clock.run(service_shutdown.child_token()));

        if let (Some(ctx), Some(stats_rx)) = (internal_ctx, stats_rx) {
            control_tasks.spawn(ignore(ctx.serve_internal_http(
                shard_count,
                occupancies,
                stats_rx,
                shutdown.child_token(),
            )));
        }

        // Lower control priority only after production data threads have been
        // created, so they do not inherit the control-plane scheduling policy.
        if shard_executor.should_tune_control_thread() {
            tune_current_control_thread();
        }

        let mut peer_io = crate::control::peer_io::PeerIo::new(view_writers);
        peer_io.set_links(links, clock_origin);
        peer_io.set_fabric_owners(fabric_owners);
        if let Some(node) = relay_node {
            peer_io.set_link_node(node);
        }
        let mut hosts = Vec::new();

        let mut network = if role.has_edge() {
            PeerNetwork::with_ownership_mode(ownership_mode, &mut controller_rng)
        } else {
            PeerNetwork::new()
        };
        #[cfg(feature = "sim")]
        if let Some(peer) = self.sim_ownership_peer.as_ref() {
            network.set_sim_ownership_peer(peer.clone());
        }
        let member = |(node, generation)| crate::cluster::mesh::Member { node, generation };
        if let Some(tree) = &self.region_tree {
            let identity = self.provisioned_peers.first().map(|local| (member(local.local), &local.receipt_key));
            let identity = identity.or_else(|| self.enrolled_boot.as_ref().and_then(|(boot, peers)| {
                Some((boot.member, &peers.first()?.receipt_key))
            }));
            let (local, key) = identity.context("region tree requires local identity")?;
            network.set_region_tree(role.has_edge(), local, tree.clone(), clock_origin, self.protected_base_stream_bps);
            if role.has_edge() {
                network.set_regional_media_key(key)?;
            }
        }
        #[cfg(feature = "sim")]
        let mut sim_enrolled_ports = self.sim_enrolled_ports;
        if let Some((boot, enrolled)) = self.enrolled_boot {
            use crate::cluster::admission::{DiscoveryBroker, MediaCredentials};
            #[cfg(not(feature = "sim"))]
            use crate::cluster::{mesh::LinkCost, regional::Adjacency};
            #[cfg(feature = "sim")]
            if let Some(report) = self.sim_regional_boot {
                let _ = report.send(SimRegionalBoot {
                    generation: boot.member.generation,
                    media_leaf: boot.media.fingerprint(),
                });
            }
            let tree = self.region_tree.as_ref().context("boot admission requires a region tree")?;
            let (candidates, candidate_rx) = pulsebeam_runtime::sync::mpsc::channel(enrolled.len());
            let (admitted, admission_rx) = pulsebeam_runtime::sync::mpsc::channel(enrolled.len());
            network.set_regional_boot_admissions(admission_rx)?;
            let (discovery, port) = DiscoveryBroker::channel(32);
            let first = enrolled.first().context("no enrolled control lanes")?;
            network.set_regional_discovery(
                first.authority_epoch, first.receipt_key.clone(), enrolled.iter().map(|peer| peer.remote.0).collect(),
                discovery_clock.context("missing regional discovery clock")?, port,
            )?;
            for mut peer in enrolled {
                let scope = tree.enrolled_adjacency(boot.member.node, peer.remote.0).context("missing enrolled adjacency")?;
                #[cfg(not(feature = "sim"))]
                let (cost, adjacency) = {
                    let config = peer.regional_control.take().context("enrolled adjacency requires regional TLS")?;
                    let cost = LinkCost::Fixed(config.link_cost);
                    let adjacency = Adjacency::open_boot(config, boot.member, peer.remote.0, peer.authority_epoch, boot.media.fingerprint(), tree)
                        .await.context("initializing enrolled regional control adjacency")?;
                    (cost, adjacency)
                };
                #[cfg(feature = "sim")]
                let (cost, sessions) = {
                    anyhow::ensure!(peer.regional_control.is_none(), "regional TLS sockets require native execution");
                    let (cost, sessions) = sim_enrolled_ports.remove(&peer.remote.0)
                        .context("missing enrolled simulated control port")?;
                    (crate::cluster::mesh::LinkCost::Sim(cost), sessions)
                };
                #[cfg(feature = "sim")]
                let remote = peer.remote.0;
                let (host, provisioner) = crate::link::wan_host::bind(peer.listen, clock_origin, peer.protected_egress_bps)
                    .await.context("binding enrolled Fabric WAN UDP")?;
                hosts.push(host);
                let credentials = MediaCredentials::new(peer.transport, boot.media.clone(), boot.member.node, peer.remote.0);
                if scope.is_border() {
                    network.add_enrolled_border(peer.remote.0, credentials, provisioner)?;
                } else {
                    peer.local.1 = boot.member.generation;
                    network.add_enrolled_ownership_peer(peer, provisioner, credentials, scope.roles, cost)?;
                }
                let (report, result) = pulsebeam_runtime::sync::oneshot::channel();
                boot_results.push(result);
                let sender = candidates.clone();
                let stop_admissions = shutdown.clone();
                #[cfg(not(feature = "sim"))]
                let stop_io = service_shutdown.child_token();
                let node_shutdown = shutdown.clone();
                control_tasks.spawn(async move {
                    #[cfg(not(feature = "sim"))]
                    let result = adjacency.run_boot(clock_origin, sender, stop_admissions, stop_io).await;
                    #[cfg(feature = "sim")]
                    let result = run_sim_enrolled_sessions(remote, sessions, sender, stop_admissions).await;
                    if result.is_err() { node_shutdown.cancel(); }
                    let _ = report.send(result);
                });
            }
            drop(candidates);
            let (report, result) = pulsebeam_runtime::sync::oneshot::channel();
            boot_results.push(result);
            let stop = shutdown.clone();
            let node_shutdown = shutdown.clone();
            control_tasks.spawn(async move {
                let result = boot.admit_sessions(candidate_rx, admitted, Some(discovery), stop).await;
                if result.is_err() { node_shutdown.cancel(); }
                let _ = report.send(result);
            });
        }
        #[cfg(feature = "sim")]
        let mut sim_regional_ports = self.sim_regional_ports;
        for peer in self.provisioned_peers {
            let scope = self.region_tree.as_ref().and_then(|tree| tree.adjacency(member(peer.local), member(peer.remote)));
            #[cfg(not(feature = "sim"))]
            let regional = if let Some(config) = peer.regional_control.clone() {
                let roles = (config.role, config.peer_role);
                let cost = crate::cluster::mesh::LinkCost::Fixed(config.link_cost);
                let adjacency = crate::cluster::regional::Adjacency::open(
                    config,
                    peer.local,
                    peer.remote,
                    self.region_tree.as_ref(),
                )
                .await
                .context("initializing regional control adjacency")?;
                let (sender, receiver) = pulsebeam_runtime::sync::mpsc::channel(1);
                let stop = service_shutdown.child_token();
                let node_shutdown = shutdown.clone();
                control_tasks.spawn(async move {
                    if let Err(error) = adjacency.run(clock_origin, sender, stop).await {
                        tracing::error!(%error, "regional control service failed");
                        node_shutdown.cancel();
                    }
                });
                Some(crate::cluster::mesh::Port { sessions: receiver, roles, cost })
            } else { None };
            #[cfg(feature = "sim")]
            let regional = {
                anyhow::ensure!(peer.regional_control.is_none(), "regional TLS sockets require native execution");
                let port = sim_regional_ports.remove(&peer.remote.0);
                if self.region_tree.is_some() {
                    anyhow::ensure!(
                        scope.zip(port.as_ref()).is_some_and(|(scope, port)| scope.roles == port.roles),
                        "simulated regional adjacency is not authorized by the configured region tree"
                    );
                }
                port
            };
            let (host, provisioner) = crate::link::wan_host::bind(
                peer.listen, clock_origin, peer.protected_egress_bps,
            ).await.context("binding nonfragmenting Fabric WAN UDP")?;
            hosts.push(host);
            if scope.is_some_and(|scope| scope.is_border()) {
                let remote = member(peer.remote);
                network.add_regional_border(remote, regional.context("region border requires regional control")?)?;
                network.attach_regional_border_media(&mut peer_io, remote, peer.transport, provisioner)?;
            } else {
                network.add_provisioned_peer(peer, provisioner, regional)?;
            }
        }
        #[cfg(feature = "sim")]
        anyhow::ensure!(sim_regional_ports.is_empty() && sim_enrolled_ports.is_empty(), "simulated regional port requires a provisioned adjacency");
        if let Some(store) = self.publisher_handoff_store {
            network.set_publisher_handoff_store(store)?;
        }
        for host in hosts {
            let cancellation = service_shutdown.child_token();
            let node_shutdown = shutdown.clone();
            let (report, result) = pulsebeam_runtime::sync::oneshot::channel();
            link_results.push(result);
            let task = async move {
                let result = host.run(cancellation).await;
                if result.is_err() { node_shutdown.cancel(); }
                let _ = report.send(result);
            };
            #[cfg(feature = "sim")]
            control_tasks.spawn_local(task);
            #[cfg(not(feature = "sim"))]
            control_tasks.spawn(task);
        }
        if let Some(ready) = self.link_control {
            let _ = ready.send(crate::link::Control::new(controller_command_tx.clone()));
        }
        #[cfg(feature = "sim")]
        if let Some(peer) = self.sim_ownership_peer {
            peer.attach(crate::control::controller::peer_ownership::Control::new(controller_command_tx.clone()));
        }
        #[cfg(feature = "sim")]
        if let Some(control) = self.sim_standby_control {
            let registry = self.key_registry.clone().context("simulated operator requires a key registry")?;
            let _ = control.try_send(crate::control::controller::SimStandbyControl::new(
                controller_command_tx.clone(), registry,
            ));
        }
        #[cfg(feature = "sim")]
        if let Some(notification) = self.sim_startup_notification {
            let _ = notification.try_send(());
        }

        let control_shutdown = shutdown.child_token();
        let mut fabric = FabricRuntime::new(network, peer_io);
        let max_connections = self.max_connections;
        let key_registry = self.key_registry.clone();
        let edge_media_mesh = media_mesh.clone();
        controller_task.spawn(async move {
            let drain = bound_controller_drain(&control_shutdown, async {
                if let Some(ice_aliases) = ice_aliases {
                    let mut controller = ControllerActor::for_edge(
                        controller_rng, candidates, &mut fabric,
                    );
                    controller.set_rtc_admissions(rtc_registrar, fabric_workers.clone(), rtc_installs);
                    #[cfg(any(feature = "sim", all(test, feature = "transport-conformance")))]
                    controller.set_admission_placement(admission_placement);
                    controller.set_ice_aliases(ice_aliases);
                    controller.set_max_connections(max_connections);
                    controller.set_quic_authority(quic_authority, quic_routes, quic_bootstraps);
                    controller.set_fabric_workers(edge_media_mesh, fabric_workers);
                    controller.set_steering(steering);
                    controller.set_key_registry(key_registry);
                    FabricRuntime::run_edge(
                        controller, controller_command_rx, &mut shard_event_rx, control_shutdown.clone(),
                    ).await;
                } else {
                    fabric.run(controller_command_rx, &mut shard_event_rx, control_shutdown.clone()).await;
                }
            }).await;
            (shard_event_rx, drain)
        });

        if let Some(listener) = self.operator_listener {
            let registry = self.key_registry.clone().context("operator socket requires a key registry")?;
            let sender = controller_command_tx.clone();
            let shutdown = shutdown.clone();
            control_tasks.spawn(async move {
                if let Err(error) = crate::control::controller::operator::serve(
                    listener, registry, sender, shutdown.child_token(),
                ).await {
                    tracing::error!(%error, "ownership socket failed");
                    shutdown.cancel();
                }
            });
        }

        if let Some(source) = self.http_api {
            // Resolve listener
            let listener = match source {
                ListenerSource::Bind(addr) => {
                    bind_tcp_listener(addr).await.context("binding http api")?
                }
                ListenerSource::PreBound(l) => l,
            };

            let local_addr = listener.local_addr().ok();
            tracing::info!("signaling api listening on {:?}", local_addr);

            let api_cfg = api::ApiConfig {
                base_path: "/api/v1".to_string(),
                // Best effort to guess host if bound randomly
                default_host: local_addr
                    .map(|a| a.to_string())
                    .unwrap_or_else(|| "[::]:0".to_string()),
            };

            let cors = api::cors();

            let key_registry = self
                .key_registry
                .context("HTTP signaling requires a key registry")?;
            let router = api::router(controller_command_tx, api_cfg, key_registry)
                .layer(CompressionLayer::new().zstd(true))
                .layer(RequestDecompressionLayer::new().zstd(true).gzip(true))
                .layer(cors);
            // https://github.com/tokio-rs/axum/issues/3112
            // missing graceful shutdown will cause task leaks
            let api_server =
                pulsebeam_runtime::net::tcp::serve_http(listener, router, shutdown.child_token().cancelled_owned());

            control_tasks.spawn(async move {
                if let Err(e) = api_server.await {
                    tracing::error!("http server error: {e}");
                }
            });
        }

        loop {
            pulsebeam_runtime::select! {
                biased;
                _ = shutdown.cancelled() => {
                    tracing::info!("node received shutdown");
                    break;
                }
                _ = worker_shutdown.cancelled() => break,
                _ = tcp_shutdown.cancelled() => break,
                result = controller_task.join_next() => {
                    let (events, drain) = result.context("missing node controller")?.context("node controller failed")?;
                    retired_shard_events = Some(events);
                    controller_drain = drain;
                    anyhow::ensure!(shutdown.is_cancelled(), "node controller exited before shutdown");
                    break;
                }
                Some(result) = control_tasks.join_next() => {
                    result.context("control service task failed")?;
                }
            }
        }

        Ok(())
        }.await;
        shutdown.cancel();
        let mut control_error = None;
        if let Some(result) = controller_task.join_next().await {
            match result {
                Ok((events, drain)) => {
                    retired_shard_events = Some(events);
                    controller_drain = drain;
                }
                Err(error) => control_error = Some(error),
            }
        }
        service_shutdown.cancel();
        worker_shutdown.cancel();
        while let Some(result) = control_tasks.join_next().await {
            if let Err(error) = result {
                control_error.get_or_insert(error);
            }
        }
        let tcp_result = if let Some(service) = tcp_service {
            service.finish().await
        } else {
            Ok(())
        };
        let data_result = shard_executor.finish().await;
        // Workers can still publish their last events after the controller retires.
        drop(retired_shard_events);
        drop(media_mesh);
        result?;
        tcp_result?;
        data_result?;
        for result in link_results {
            result
                .await
                .context("Link host task stopped without reporting")?
                .context("Link UDP host failed")?;
        }
        for result in boot_results {
            result
                .await
                .context("regional boot service stopped without reporting")?
                .context("regional boot service failed")?;
        }
        if let Some(error) = control_error {
            return Err(error.into());
        }
        controller_drain
    }
}

async fn bound_controller_drain(
    shutdown: &CancellationToken,
    controller: impl Future<Output = ()>,
) -> Result<()> {
    let deadline = async {
        shutdown.cancelled().await;
        pulsebeam_runtime::time::sleep(CONTROL_DRAIN_TIMEOUT).await;
    };
    pulsebeam_runtime::select! {
        biased;
        _ = deadline => anyhow::bail!("node shutdown cutoff did not drain before the deadline"),
        _ = controller => Ok(()),
    }
}

pub struct NodeContext {
    pub rng: pulsebeam_runtime::rand::Rng,
}

#[cfg(feature = "sim")]
async fn run_sim_enrolled_sessions(
    remote: pulsebeam_core::identity::NodeId,
    mut sessions: pulsebeam_runtime::sync::mpsc::Receiver<(
        SimRegionalBoot,
        pulsebeam_link::PeerControl,
    )>,
    sender: pulsebeam_runtime::sync::mpsc::Sender<crate::cluster::admission::BootSession>,
    shutdown: CancellationToken,
) -> Result<()> {
    use crate::cluster::{admission::BootSession, mesh::Member};

    loop {
        let (boot, control) = pulsebeam_runtime::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            session = sessions.recv() => match session {
                Some(session) => session,
                None => return Ok(()),
            }
        };
        let candidate = BootSession {
            peer: Member {
                node: remote,
                generation: boot.generation,
            },
            media_leaf: boot.media_leaf,
            control,
        };
        pulsebeam_runtime::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            result = sender.send(candidate) => {
                if result.is_err() && !shutdown.is_cancelled() {
                    anyhow::bail!("simulated regional admission closed");
                }
            }
        }
    }
}

async fn bind_udp_socket(
    local_addr: SocketAddr,
    mode: UdpMode,
    advertised_addr: Option<SocketAddr>,
    shard_index: u16,
) -> std::io::Result<pulsebeam_udp::BoundUdpSocket> {
    #[cfg(feature = "sim")]
    {
        pulsebeam_runtime::net::bind_udp_socket(local_addr, mode, advertised_addr, shard_index)
            .await
    }
    #[cfg(not(feature = "sim"))]
    {
        let _ = (advertised_addr, shard_index);
        let mut options = pulsebeam_udp::BindOptions::new(local_addr);
        options.reuse_port = true;
        options.max_datagram_bytes = pulsebeam_udp::MAX_DATAGRAM_BYTES;
        options.nonfragmenting_max_datagram_bytes =
            std::num::NonZeroU16::new(pulsebeam_core::fabric::MAX_UDP_PAYLOAD_BYTES);
        options.mode = match mode {
            UdpMode::Batch => pulsebeam_udp::Mode::Auto,
            UdpMode::Scalar => pulsebeam_udp::Mode::Scalar,
        };
        pulsebeam_udp::bind(options).await
    }
}

async fn bind_udp_sockets(
    mut local_addr: SocketAddr,
    advertised_addr: Option<SocketAddr>,
    shards: usize,
    mode: UdpMode,
    shared_port: bool,
) -> Result<Vec<pulsebeam_udp::BoundUdpSocket>> {
    let mut sockets = Vec::with_capacity(shards);

    for shard_index in 0..shards {
        let shard_index = u16::try_from(shard_index).unwrap_or(u16::MAX);
        let socket = match bind_udp_socket(local_addr, mode, advertised_addr, shard_index).await {
            Ok(s) => s,
            Err(e) if sockets.is_empty() => {
                return Err(anyhow::Error::new(e).context("failed to bind first udp socket"));
            }
            Err(e) => {
                // Shedding workers here is not a capacity trade-off: a
                // single-shard node never executes a cross-shard path at all.
                tracing::warn!(
                    requested = shards,
                    running = sockets.len(),
                    "SO_REUSEPORT unavailable or failed after the first bind; running fewer \
                     shards than requested: {e}"
                );
                break;
            }
        };
        if shared_port && local_addr.port() == 0 {
            local_addr.set_port(socket.local_addr().port());
        }
        sockets.push(socket);
    }
    Ok(sockets)
}

fn sockets_to_candidates(
    sockets: &[pulsebeam_udp::BoundUdpSocket],
    advertised_addrs: &[SocketAddr],
) -> Vec<LocalCandidate> {
    let candidate_addrs = if advertised_addrs.is_empty() {
        let mut unique = Vec::with_capacity(sockets.len());
        let mut seen = HashSet::with_capacity(sockets.len());
        for socket in sockets {
            let addr = socket.local_addr();
            if seen.insert(addr) {
                unique.push(addr);
            }
        }
        unique
    } else {
        advertised_addrs.to_vec()
    };

    let mut candidates = Vec::with_capacity(candidate_addrs.len());
    for addr in candidate_addrs {
        let candidate = LocalCandidate::Udp(addr);
        candidates.push(candidate);
    }

    candidates
}

pub async fn ignore<T>(fut: impl Future<Output = T>) {
    let _ = fut.await;
}

pub use pulsebeam_runtime::rt::{
    tune_control_thread as tune_current_control_thread,
    tune_data_thread as tune_current_data_thread,
};

mod internal {
    use super::*;
    use anyhow::Result;
    use axum::{
        Router,
        extract::Query,
        response::{Html, IntoResponse},
        routing::get,
    };
    use hyper::{
        StatusCode,
        header::{CONTENT_DISPOSITION, CONTENT_TYPE},
    };

    use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
    use pprof::ProfilerGuard;
    use pprof::protos::Message;
    use pulsebeam_runtime::sync::oneshot;
    use serde::Deserialize;

    #[derive(Deserialize)]
    pub struct ProfileParams {
        #[serde(default = "default_seconds")]
        seconds: u64,
        #[serde(default)]
        flamegraph: bool,
    }

    fn default_seconds() -> u64 {
        30
    }

    fn create_exponential_buckets(start: f64, factor: f64, count: usize) -> Vec<f64> {
        let mut buckets = Vec::with_capacity(count);
        let mut current = start;
        for _ in 0..count {
            buckets.push(current);
            current *= factor;
        }
        buckets
    }

    pub struct InternalContext {
        listener: TcpListener,
        prometheus: PrometheusHandle,
    }

    impl InternalContext {
        pub fn init(listener: TcpListener) -> anyhow::Result<Self> {
            #[allow(
                clippy::disallowed_methods,
                reason = "the one global recorder in the process, for control-plane, HTTP and runtime metrics. Shards never write to it — they install their own per tick and report by message. See clippy.toml."
            )]
            let prometheus = PrometheusBuilder::new()
                .set_buckets_for_metric(
                    Matcher::Suffix("_delay_us".to_string()),
                    &create_exponential_buckets(1.0, 4.0, 6), // 1us -> 4ms,
                )
                .context("metrics bucket configuration is invalid")?
                .install_recorder()?;

            Ok(Self {
                listener,
                prometheus,
            })
        }

        pub async fn serve_internal_http(
            self,
            shard_count: usize,
            occupancies: WorkerOccupancies,
            stats_rx: mailbox::Receiver<Box<crate::shard::recorder::ShardStatsReport>>,
            shutdown: CancellationToken,
        ) -> Result<()> {
            const INDEX_HTML: &str = r#"
<ul>
  <li><a href="/healthz">Healthcheck</a></li>
  <li><a href="/metrics">Metrics</a></li>
  <li><a href="/debug/pprof/profile?seconds=30">CPU Profile (pprof)</a></li>
  <li><a href="/debug/pprof/profile?seconds=30&flamegraph=true">CPU Flamegraph</a></li>
  <li><a href="/debug/pprof/allocs?seconds=30">Memory Profile (pprof)</a></li>
  <li><a href="/debug/pprof/allocs?seconds=30&flamegraph=true">Memory Flamegraph</a></li>
</ul>
"#;

            // One scrape at a time is plenty; a queue here would only serve
            // several callers the same numbers a moment apart.
            let (scrape_tx, scrape_rx) =
                mailbox::bounded(const { core::num::NonZeroUsize::new(1).unwrap() });
            let mut services = JoinSet::new();
            services.spawn(crate::control::stats_aggregator::run(
                shard_count,
                occupancies,
                stats_rx,
                scrape_rx,
                shutdown.child_token(),
            ));

            let router = {
                let prometheus = self.prometheus.clone();
                Router::new()
                    .route("/debug/pprof/profile", get(pprof_profile))
                    // .route("/debug/pprof/allocs", get(heap_profile))
                    .route("/healthz", get(healthcheck))
                    .route("/", get(async move || Html(INDEX_HTML)))
                    .route(
                        "/metrics",
                        get(async move || {
                            // The exporter still owns control-plane, HTTP and
                            // runtime metrics; the shards' own numbers arrive
                            // as values and are rendered separately.
                            let shards = scrape_shards(&scrape_tx).await;
                            format!("{}{shards}", prometheus.render())
                        }),
                    )
            };
            services.spawn(pulsebeam_runtime::rt::monitor(
                move || self.prometheus.run_upkeep(),
                shutdown.child_token(),
            ));

            tracing::info!(
                "internal metrics listening on {:?}",
                self.listener.local_addr().ok()
            );

            let stop = shutdown.child_token();
            services.spawn(async move {
                if let Err(error) = pulsebeam_runtime::net::tcp::serve_http(
                    self.listener,
                    router,
                    stop.cancelled_owned(),
                )
                .await
                {
                    tracing::error!(?error, "internal http server error");
                }
            });
            pulsebeam_runtime::select! {
                _ = services.join_next() => {},
                _ = shutdown.cancelled() => {},
            }
            shutdown.cancel();
            while let Some(result) = services.join_next().await {
                result.context("joining internal service")?;
            }
            Ok(())
        }
    }

    /// Ask the aggregator for the shards' exposition.
    ///
    /// A scrape must never be able to stall the node, so a wedged or departed
    /// aggregator yields an empty block: the exporter's own metrics still get
    /// served, and the missing shard series say plainly that something is wrong.
    async fn scrape_shards(scrape_tx: &mailbox::Sender<oneshot::Sender<String>>) -> String {
        let (tx, rx) = oneshot::channel();
        if scrape_tx.try_send(tx).is_err() {
            return String::new();
        }
        rx.await.unwrap_or_default()
    }

    // pub async fn heap_profile(
    //     Query(params): Query<ProfileParams>,
    // ) -> Result<Response, (StatusCode, String)> {
    //     // Safe access to jemalloc control
    //     let mut prof_ctl = match jemalloc_pprof::PROF_CTL.as_ref() {
    //         Some(ctl) => ctl.lock().await,
    //         None => {
    //             return Err((
    //                 StatusCode::NOT_IMPLEMENTED,
    //                 "Jemalloc not enabled or configured".to_string(),
    //             ));
    //         }
    //     };
    //
    //     require_profiling_activated(&prof_ctl)?;
    //
    //     let resp = if params.flamegraph {
    //         let svg = prof_ctl
    //             .dump_flamegraph()
    //             .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
    //
    //         (
    //             StatusCode::OK,
    //             [
    //                 (CONTENT_TYPE, "image/svg+xml"),
    //                 (CONTENT_DISPOSITION, "attachment; filename=allocs.svg"),
    //             ],
    //             svg,
    //         )
    //             .into_response()
    //     } else {
    //         let pprof = prof_ctl
    //             .dump_pprof()
    //             .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
    //
    //         (
    //             StatusCode::OK,
    //             [
    //                 (CONTENT_TYPE, "application/octet-stream"),
    //                 (CONTENT_DISPOSITION, "attachment; filename=allocs.pprof"),
    //             ],
    //             pprof,
    //         )
    //             .into_response()
    //     };
    //     Ok(resp)
    // }
    //
    // fn require_profiling_activated(
    //     prof_ctl: &jemalloc_pprof::JemallocProfCtl,
    // ) -> Result<(), (StatusCode, String)> {
    //     if prof_ctl.activated() {
    //         Ok(())
    //     } else {
    //         Err((StatusCode::FORBIDDEN, "heap profiling not activated".into()))
    //     }
    // }

    async fn pprof_profile(
        Query(params): Query<ProfileParams>,
    ) -> Result<impl IntoResponse, (StatusCode, String)> {
        let guard = ProfilerGuard::new(100).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to start profiler: {e}"),
            )
        })?;

        pulsebeam_runtime::time::sleep(Duration::from_secs(params.seconds)).await;

        let resp = match guard.report().build() {
            Ok(report) => {
                if params.flamegraph {
                    let mut body = Vec::new();
                    report
                        .flamegraph(&mut body)
                        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;

                    (
                        StatusCode::OK,
                        [
                            (CONTENT_TYPE, "image/svg+xml"),
                            (CONTENT_DISPOSITION, "attachment; filename=cpu.svg"),
                        ],
                        body,
                    )
                        .into_response()
                } else {
                    let profile = report
                        .pprof()
                        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;

                    let body = profile.encode_to_vec();
                    (
                        StatusCode::OK,
                        [
                            (CONTENT_TYPE, "application/octet-stream"),
                            (CONTENT_DISPOSITION, "attachment; filename=cpu.pprof"),
                        ],
                        body,
                    )
                        .into_response()
                }
            }
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to build pprof report: {e}"),
            )
                .into_response(),
        };

        Ok(resp)
    }

    async fn healthcheck() -> impl IntoResponse {
        StatusCode::OK
    }
}

#[cfg(all(test, feature = "transport-conformance"))]
#[path = "node/transport_conformance.rs"]
mod transport_conformance;

#[cfg(test)]
mod tests {
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::*;

    /// The defaults are the deployment nobody configures, so they are a contract.
    ///
    /// `run()` is orchestration the simulation covers end to end; what a unit test can hold is the
    /// configuration it starts from, where a silent change turns into a differently-shaped node
    /// with every test still green.
    #[test]
    fn the_defaults_describe_one_data_worker() {
        let builder = NodeBuilder::new();

        assert_eq!(builder.data_threads, 1);
        assert!(builder.local_addr.is_none());
        assert!(builder.external_addrs.is_empty());
        assert!(builder.http_api.is_none(), "no API is exposed unless asked");
        assert!(builder.internal_metrics.is_none());
        assert!(!builder.tcp_only, "UDP candidates are offered by default");
        assert!(!builder.udp_only, "TCP candidates are offered by default");
        assert!(matches!(builder.udp_mode, UdpMode::Batch));
        #[cfg(feature = "sim")]
        assert!(builder.steering.is_some());
        #[cfg(not(feature = "sim"))]
        assert!(builder.steering.is_none());
        assert!(!builder.current_runtime);
    }

    #[test]
    fn peer_only_accepts_boot_pins_but_not_local_origin_pins() {
        use crate::cluster::{Options, ProvisionedPeer, RegionTree, Topology, mesh::Member};
        use pulsebeam_core::auth::ApiSigningKey;
        use pulsebeam_link::{NetworkClass, NetworkPeer, PeerRole, SecretCredential};
        use serde_json::json;
        use std::num::NonZeroU64;

        let local = Member {
            node: pulsebeam_core::identity::NodeId::new(),
            generation: NonZeroU64::MIN,
        };
        let remote = Member {
            node: pulsebeam_core::identity::NodeId::new(),
            generation: NonZeroU64::MIN,
        };
        let key = ApiSigningKey::from_seed([8; 32]);
        let remote_key = ApiSigningKey::from_seed([9; 32]);
        let listen: SocketAddr = "[::1]:7400".parse().unwrap();
        let endpoint: SocketAddr = "[::1]:7401".parse().unwrap();
        let enrolled = ProvisionedPeer {
            listen,
            local: (local.node, local.generation),
            remote: (remote.node, remote.generation),
            transport: endpoint,
            regional_control: None,
            relay_from: None,
            protected_egress_bps: None,
            authority_epoch: [3; 16],
            receipt_key: key.clone(),
            peer_receipt_key: remote_key.public_key(),
        };
        let credential = SecretCredential::generate().unwrap();
        let fixed = ProvisionedPeer {
            listen: enrolled.listen,
            local: enrolled.local,
            remote: enrolled.remote,
            transport: NetworkPeer {
                endpoint,
                expected_peer: credential.fingerprint(),
                credential,
                role: PeerRole::Initiator,
                class: NetworkClass::Wan,
            },
            regional_control: enrolled.regional_control.clone(),
            relay_from: enrolled.relay_from,
            protected_egress_bps: enrolled.protected_egress_bps,
            authority_epoch: enrolled.authority_epoch,
            receipt_key: enrolled.receipt_key.clone(),
            peer_receipt_key: enrolled.peer_receipt_key,
        };
        for (ownership_peers, enrolled_peers) in [(vec![fixed], vec![]), (vec![], vec![enrolled])] {
            for local_origin in [false, true] {
                let tree: RegionTree = serde_json::from_value(json!({
                    "regions": [{"name":"region", "parent":null, "members":[
                        {"node":local.node, "generation":local.generation, "role":"router",
                         "boot_key":key.public_key(), "media_key":local_origin.then(|| key.public_key())},
                        {"node":remote.node, "generation":remote.generation, "role":"edge",
                         "boot_key":remote_key.public_key(), "media_key":remote_key.public_key()}
                    ]}],
                    "borders":[]
                })).unwrap();
                assert_eq!(tree.media_key(remote), Some(remote_key.public_key()));
                let node = NodeBuilder::new()
                    .with_role(NodeRole::PeerOnly)
                    .with_cluster(Options {
                        cluster_id: "role-test".into(),
                        topology: Topology::MultiNode,
                        listen,
                        advertise: listen,
                        seeds: Vec::new(),
                        data_dir: Default::default(),
                        ownership_peers: ownership_peers.clone(),
                        enrolled_peers: enrolled_peers.clone(),
                        region_tree: Some(tree),
                        protected_base_stream_bps: None,
                    });
                if local_origin {
                    assert!(
                        node.resolve_role()
                            .unwrap_err()
                            .to_string()
                            .contains("media-origin")
                    );
                } else {
                    assert_eq!(node.resolve_role().unwrap(), NodeRole::PeerOnly);
                }
            }
        }
    }

    #[cfg(feature = "sim")]
    #[test]
    fn disabled_media_tcp_does_not_bind_an_occupied_tcp_port() {
        let host = pulsebeam_runtime::testing::test_host_ip("192.168.250.102");
        pulsebeam_runtime::testing::run_local(host, async {
            let occupied = TcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap())
                .await
                .unwrap();
            let media = occupied.local_addr().unwrap();
            let (notification, mut ready) = pulsebeam_runtime::sync::mpsc::channel(1);
            let shutdown = CancellationToken::new();
            let builder = NodeBuilder::new()
                .with_current_runtime()
                .local_addr(media)
                .external_addrs(vec![media])
                .ice_tcp(IceTcpConfig::Disabled)
                .rng(rand::Rng::seed_from_u64(9))
                .with_sim_startup_notification(notification);
            let mut node = pulsebeam_runtime::task::spawn_local(builder.run(shutdown.clone()));
            pulsebeam_runtime::select! {
                notification = ready.recv() => assert!(notification.is_some()),
                result = &mut node => panic!("disabled node failed startup: {result:?}"),
            }
            shutdown.cancel();
            node.await.unwrap().unwrap();
            drop(occupied);
        });
    }

    #[pulsebeam_runtime::test(start_paused = true, crate = "pulsebeam_runtime::__harness")]
    async fn shutdown_deadline_retires_an_unresponsive_controller_without_closing_shard_events() {
        let shutdown = CancellationToken::new();
        let (tx, mut rx) = mailbox::bounded(NonZeroUsize::MIN);
        let mut controller = JoinSet::new();
        let stop = shutdown.clone();
        controller.spawn(async move {
            let drain = bound_controller_drain(&stop, async {
                rx.recv().await;
            })
            .await;
            (rx, drain)
        });
        let started = pulsebeam_runtime::time::Instant::now();
        shutdown.cancel();
        let (receiver, drain) = controller.join_next().await.unwrap().unwrap();
        assert!(drain.is_err());
        assert!(started.elapsed() >= CONTROL_DRAIN_TIMEOUT);
        assert!(controller.is_empty());
        assert!(tx.try_send(()).is_ok());
        drop(receiver);
        assert!(matches!(
            tx.try_send(()),
            Err(mailbox::TrySendError::Closed(()))
        ));
    }

    #[test]
    fn current_runtime_preserves_worker_count_and_independent_capacity() {
        let workers = NonZeroUsize::new(2).unwrap();
        let builder = NodeBuilder::new()
            .data_threads(workers.get())
            .with_current_runtime();
        assert_eq!(
            builder.execution_config().unwrap(),
            ExecutionConfig::on_current_runtime(workers, RESIDENT_CEILING)
        );
        let cap = NonZeroUsize::new(7).unwrap();
        let limited = builder.max_connections(Some(cap));
        assert_eq!(
            limited.execution_config().unwrap(),
            ExecutionConfig::on_current_runtime(workers, cap)
        );
    }

    #[test]
    fn the_builder_records_what_it_was_asked_for() {
        let addr: SocketAddr = "127.0.0.1:7070".parse().unwrap();
        let builder = NodeBuilder::new()
            .data_threads(4)
            .local_addr(addr)
            .external_addrs(vec![addr])
            .tcp_only();

        assert_eq!(builder.data_threads, 4);
        assert_eq!(builder.local_addr, Some(addr));
        assert_eq!(builder.external_addrs, vec![addr]);
        assert!(builder.tcp_only);
        assert!(!builder.udp_only);
        assert!(NodeBuilder::new().udp_only().udp_only);
        assert!(!NodeBuilder::new().udp_only().tcp_only);
    }

    #[test]
    #[should_panic(expected = "at least one data thread")]
    fn a_node_must_have_a_data_thread() {
        let _ = NodeBuilder::new().data_threads(0);
    }

    /// A zero-participant slot would divide by zero when placement asks which slot a room is on.
    /// Rejecting it at the builder is the difference between a misconfiguration and a crash on the
    /// first join.
    /// `Default` and `new` must not drift: one is what most callers get and the other is what the
    /// tests above pin down.
    #[test]
    fn default_is_new() {
        let (a, b) = (NodeBuilder::default(), NodeBuilder::new());
        assert_eq!(a.data_threads, b.data_threads);
        assert_eq!(a.current_runtime, b.current_runtime);
        assert_eq!(a.tcp_only, b.tcp_only);
        assert_eq!(a.udp_only, b.udp_only);
    }
}
