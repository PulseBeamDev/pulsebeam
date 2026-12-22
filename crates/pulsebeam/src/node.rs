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

use pulsebeam_rtc::LocalCandidate;
use pulsebeam_runtime::sync::CancellationToken;
use pulsebeam_runtime::task::JoinSet;
use tower_http::compression::CompressionLayer;
use tower_http::decompression::RequestDecompressionLayer;

use crate::SocketId;
use crate::cluster::ProvisionedPeer;
use crate::control::api;
use crate::control::controller::ControllerActor;
#[cfg(feature = "sim")]
pub use crate::control::controller::SimStandbyControl;
use crate::socket::driver::SocketService;

#[cfg(not(feature = "sim"))]
type OwnershipPort = crate::cluster::OwnershipChannel;
#[cfg(feature = "sim")]
pub enum OwnershipPort {
    Exact(pulsebeam_runtime::sync::mpsc::Receiver<pulsebeam_link::PeerControl>),
    Enrolled(
        pulsebeam_runtime::sync::mpsc::Receiver<(SimRegionalBoot, pulsebeam_link::PeerControl)>,
    ),
}

struct ClientUdp {
    sockets: Vec<pulsebeam_udp::BoundUdpSocket>,
    advertised: Vec<SocketAddr>,
}

type Application<'a> = (
    &'a crate::cluster::fabric::provision::Host,
    Vec<(crate::cluster::ReceiptPeer, OwnershipPort)>,
);

struct Authority<'a> {
    mode: crate::control::controller::OwnershipMode,
    relay: Option<crate::log::RelayNode>,
    member: Option<BoundMember<'a>>,
    handoffs: Option<crate::cluster::handoff::Store>,
}

impl Authority<'_> {
    fn standalone() -> Self {
        Self {
            mode: crate::control::controller::OwnershipMode::Standalone,
            relay: None,
            member: None,
            handoffs: None,
        }
    }
}

struct BoundMember<'a> {
    host: &'a crate::cluster::fabric::provision::Host,
    peers: Vec<(crate::cluster::ReceiptPeer, OwnershipPort)>,
    enrollment: Option<crate::cluster::admission::LocalBoot>,
}

impl BoundMember<'_> {
    fn validate(&mut self) -> Result<()> {
        #[cfg(not(feature = "sim"))]
        crate::cluster::OwnershipTls::validate_ports(
            self.peers.iter().map(|(_, port)| &port.config),
        )?;
        let boot = self.host.boot();
        if let Some(enrollment) = &self.enrollment {
            anyhow::ensure!(
                enrollment.member.node == boot.node_id()
                    && enrollment.member.generation.get() == boot.generation(),
                "ownership enrollment does not match the committed Fabric boot"
            );
            enrollment.bind_ownership(&mut self.peers)?;
        }
        anyhow::ensure!(
            self.peers.len() <= crate::cluster::MAX_PROVISIONED_PEERS
                && self
                    .peers
                    .iter()
                    .all(|(spec, _)| spec.local.0 == boot.node_id()
                        && spec.local.1.get() == boot.generation()),
            "ownership roster does not match the committed Fabric boot"
        );
        Ok(())
    }

    async fn start_ownership(
        self,
        controller: &mut ControllerActor,
        tasks: &mut JoinSet<Result<()>>,
        origin: pulsebeam_runtime::time::Instant,
        shutdown: &CancellationToken,
        #[cfg(feature = "sim")] report: &mut Option<
            pulsebeam_runtime::sync::oneshot::Sender<SimRegionalBoot>,
        >,
    ) -> Result<()> {
        use pulsebeam_runtime::sync::mpsc;
        #[cfg(feature = "sim")]
        let _ = origin;
        let admissions = if let Some(boot) = self.enrollment {
            let (tx, rx) = mpsc::channel(self.peers.len());
            Some((boot, tx, rx))
        } else {
            None
        };
        // An earlier neighbor must not authenticate while a later pin or
        // receipt authority can still invalidate the roster.
        let mut drivers = Vec::with_capacity(self.peers.len());
        for (spec, port) in self.peers {
            #[cfg(not(feature = "sim"))]
            let sessions = {
                let adjacency = crate::cluster::regional::Adjacency::open_ownership(
                    port,
                    &spec,
                    admissions.as_ref().map(|(boot, _, _)| boot),
                )
                .await
                .context("initializing ownership control")?;
                use crate::cluster::regional::Sessions;
                let (delivery, sessions) = if let Some((_, tx, _)) = &admissions {
                    (Sessions::Boot(tx.clone()), None)
                } else {
                    let (tx, rx) = mpsc::channel(1);
                    (Sessions::Exact(tx), Some(rx))
                };
                drivers.push(adjacency.run_adjacency(origin, delivery, shutdown.child_token()));
                sessions
            };
            #[cfg(feature = "sim")]
            let sessions = match (port, &admissions) {
                (OwnershipPort::Exact(sessions), None) => Some(sessions),
                (OwnershipPort::Enrolled(sessions), Some((_, tx, _))) => {
                    drivers.push(run_sim_enrolled_sessions(
                        spec.remote.0,
                        sessions,
                        tx.clone(),
                        shutdown.child_token(),
                    ));
                    None
                }
                _ => anyhow::bail!("simulated ownership port does not match enrollment"),
            };
            controller.add_ownership_peer(spec, sessions)?;
        }
        if let Some((boot, tx, rx)) = admissions {
            drop(tx);
            let (admitted, results) = mpsc::channel(rx.max_capacity());
            controller.set_regional_boot_admissions(results)?;
            #[cfg(feature = "sim")]
            if let Some(report) = report.take() {
                let _ = report.send(SimRegionalBoot {
                    generation: boot.member.generation,
                    boot_id: boot.boot_id,
                });
            }
            tasks.spawn(boot.admit_sessions(rx, admitted, None, shutdown.child_token()));
        }
        for driver in drivers {
            tasks.spawn(driver);
        }
        Ok(())
    }
}

/// Defines how a service listener is acquired.
enum ListenerSource {
    /// Bind to this address internally.
    Bind(SocketAddr),
    /// Use this pre-bound listener.
    PreBound(TcpListener),
}

pub(crate) use pulsebeam_runtime::net::tcp::bind as bind_tcp_listener;
use pulsebeam_runtime::rt::DataExecutor;

pub use crate::ice_tcp::Limits as IceTcpLimits;

/// Media TCP is independent of HTTP signaling and metrics listeners.
#[derive(Clone, Debug)]
pub enum IceTcpConfig {
    Disabled,
    Passive {
        bind: SocketAddr,
        limits: IceTcpLimits,
    },
}

/// The generation and media pin of an enrolled node on a simulated authenticated lane.
#[cfg(feature = "sim")]
#[derive(Clone, Copy)]
pub struct SimRegionalBoot {
    pub generation: std::num::NonZeroU64,
    pub boot_id: [u8; 32],
}

#[cfg(feature = "sim")]
type SimEnrolledPort = (
    crate::cluster::SimLinkCost,
    pulsebeam_runtime::sync::mpsc::Receiver<(SimRegionalBoot, pulsebeam_link::PeerControl)>,
);

pub struct NodeBuilder {
    #[cfg(all(test, feature = "transport-conformance"))]
    runtime_control:
        Option<pulsebeam_runtime::sync::oneshot::Sender<pulsebeam_runtime::rt::MigrationHandle>>,
    #[cfg(feature = "sim")]
    sim_startup_notification: Option<pulsebeam_runtime::sync::mpsc::Sender<()>>,
    #[cfg(feature = "sim")]
    sim_regional_ports: BTreeMap<pulsebeam_core::identity::NodeId, crate::cluster::mesh::Port>,
    #[cfg(feature = "sim")]
    sim_enrolled_ports: BTreeMap<pulsebeam_core::identity::NodeId, SimEnrolledPort>,
    #[cfg(feature = "sim")]
    sim_regional_boot: Option<pulsebeam_runtime::sync::oneshot::Sender<SimRegionalBoot>>,
    #[cfg(feature = "sim")]
    sim_standby_control: Option<pulsebeam_runtime::sync::mpsc::Sender<SimStandbyControl>>,
    workers: usize,

    // Configuration
    local_addr: Option<SocketAddr>,
    external_addrs: Vec<SocketAddr>,
    advertise_bound_udp: bool,

    // Dependencies (Transport / Logic)
    rng: Option<rand::Rng>,
    udp_mode: UdpMode,
    time_source: crate::clock::reference::Source,

    // Services
    cluster: Option<crate::cluster::Options>,
    region_tree: Option<crate::cluster::RegionTree>,
    protected_base_stream_bps: Option<std::num::NonZeroU64>,
    operator_socket: bool,
    provisioned_peers: Vec<ProvisionedPeer>,
    enrolled_boot: Option<(
        crate::cluster::admission::LocalBoot,
        Vec<crate::cluster::EnrolledPeer>,
    )>,
    link_control: Option<pulsebeam_runtime::sync::oneshot::Sender<crate::link::Control>>,
    http_api: Option<ListenerSource>,
    key_registry: Option<KeyRegistry>,
    internal_metrics: Option<ListenerSource>,

    /// When `true`, UDP candidates are suppressed so that clients are forced
    /// to use the TCP path. Used in simulation tests that exercise TCP-only
    /// connectivity.
    tcp_only: bool,

    /// When `true`, TCP candidates are suppressed. This lets tests that model
    /// UDP datagram loss select exactly the transport their shaper controls.
    udp_only: bool,
    ice_tcp: Option<IceTcpConfig>,
}

impl Default for NodeBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl NodeBuilder {
    pub fn new() -> Self {
        Self {
            #[cfg(all(test, feature = "transport-conformance"))]
            runtime_control: None,
            #[cfg(feature = "sim")]
            sim_startup_notification: None,
            #[cfg(feature = "sim")]
            sim_regional_ports: BTreeMap::new(),
            #[cfg(feature = "sim")]
            sim_enrolled_ports: BTreeMap::new(),
            #[cfg(feature = "sim")]
            sim_regional_boot: None,
            #[cfg(feature = "sim")]
            sim_standby_control: None,
            workers: 1,
            local_addr: None,
            external_addrs: Vec::new(),
            advertise_bound_udp: false,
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
            provisioned_peers: Vec::new(),
            enrolled_boot: None,
            link_control: None,
            http_api: None,
            key_registry: None,
            internal_metrics: None,
            tcp_only: false,
            udp_only: false,
            ice_tcp: None,
        }
    }

    #[cfg(all(test, feature = "transport-conformance"))]
    pub(crate) fn with_runtime_control(
        mut self,
        control: pulsebeam_runtime::sync::oneshot::Sender<pulsebeam_runtime::rt::MigrationHandle>,
    ) -> Self {
        self.runtime_control = Some(control);
        self
    }

    /// Notify when the controller mailbox exists, before controller spawn and HTTP binding.
    #[cfg(feature = "sim")]
    pub fn with_sim_startup_notification(
        mut self,
        notification: pulsebeam_runtime::sync::mpsc::Sender<()>,
    ) -> Self {
        self.sim_startup_notification = Some(notification);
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
        control: pulsebeam_runtime::sync::mpsc::Sender<SimStandbyControl>,
    ) -> Self {
        self.sim_standby_control = Some(control);
        self
    }

    /// Start one UDP socket owner on each data worker.
    pub fn workers(mut self, workers: usize) -> Self {
        assert!(workers > 0, "a node needs at least one worker");
        self.workers = workers;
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

    /// Expose protection and drain operations to the trusted process owner.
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
    pub fn with_http_api_listener(mut self, listener: TcpListener) -> Self {
        self.http_api = Some(ListenerSource::PreBound(listener));
        self
    }

    /// Configure the Internal Metrics server to bind to the specified address.
    pub fn with_internal_metrics(mut self, addr: SocketAddr) -> Self {
        self.internal_metrics = Some(ListenerSource::Bind(addr));
        self
    }

    /// Configure the Internal Metrics server to use a pre-bound listener.
    pub fn with_internal_metrics_listener(mut self, listener: TcpListener) -> Self {
        self.internal_metrics = Some(ListenerSource::PreBound(listener));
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
    /// TCP listener, executor, tasks, socket inboxes or candidates.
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

    /// Inject the simulator's Unix clock, using the same authority and endpoint handoff.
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
    pub async fn run(mut self, shutdown: CancellationToken) -> Result<()> {
        let Some(options) = self.cluster.take() else {
            anyhow::ensure!(
                !self.operator_socket,
                "operator socket requires provisioned cluster configuration"
            );
            let udp = self.bind_client_udp().await?;
            return self.run_bound(udp, shutdown, Authority::standalone()).await;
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
        let udp = self.bind_client_udp().await?;
        let topology = options.topology;
        let enrolled = options.enrolled_peers.clone();
        let (mut membership, _member) = crate::cluster::Service::start(options).await?;
        if let Some(boot) = membership.boot.take() {
            self.region_tree
                .as_mut()
                .context("boot admission requires a region tree")?
                .begin_boot_admission(boot.member)?;
            self.enrolled_boot = Some((boot, enrolled));
        }
        self.run_joined(udp, shutdown, membership, topology, None)
            .await
    }

    /// Only the authenticated ownership carrier is supplied by the simulator.
    /// The member binds its own TCP, TLS, SRTP and client sockets.
    #[cfg(feature = "sim")]
    pub async fn run_sim_edge(
        self,
        membership: crate::cluster::MembershipOptions,
        config: crate::cluster::fabric::provision::MemberConfig,
        peers: Vec<(crate::cluster::ReceiptPeer, OwnershipPort)>,
        shutdown: CancellationToken,
    ) -> Result<()> {
        use crate::cluster::{PreparedDeployment, Topology};
        anyhow::ensure!(
            self.cluster.is_none()
                && self.sim_regional_ports.is_empty()
                && self.sim_enrolled_ports.is_empty(),
            "conflicting simulated cluster authorities"
        );
        let enrolled = peers
            .iter()
            .all(|(_, port)| matches!(port, OwnershipPort::Enrolled(_)));
        anyhow::ensure!(
            peers
                .iter()
                .all(|(_, port)| matches!(port, OwnershipPort::Enrolled(_)) == enrolled),
            "mixed ownership boot policies"
        );
        let deployment = PreparedDeployment::simulated_edge(config, peers, enrolled).await?;
        let udp = self.bind_client_udp().await?;
        let active = deployment.start(membership).await?;
        self.run_joined(
            udp,
            shutdown,
            active.membership,
            Topology::MultiNode,
            Some((&active.host, active.peers)),
        )
        .await
    }

    async fn run_joined(
        self,
        udp: ClientUdp,
        shutdown: CancellationToken,
        mut membership: crate::cluster::Service,
        topology: crate::cluster::Topology,
        application: Option<Application<'_>>,
    ) -> Result<()> {
        use crate::{cluster::Topology, control::controller::OwnershipMode};
        let ownership_mode = match topology {
            Topology::SingleNode => OwnershipMode::Standalone,
            Topology::MultiNode => OwnershipMode::Unavailable,
        };
        let relay_node = crate::log::RelayNode {
            node: membership.incarnation.node_id,
            incarnation: membership.incarnation.generation_id,
        };
        let member = if let Some((host, peers)) = application {
            membership.check_member(host)?;
            anyhow::ensure!(
                topology == Topology::MultiNode
                    && !peers.is_empty()
                    && membership.handoffs.is_some(),
                "Fabric edge requires matching membership and receipt authority"
            );
            Some(BoundMember {
                host,
                peers,
                enrollment: membership.boot.take(),
            })
        } else {
            None
        };
        let authority = Authority {
            mode: ownership_mode,
            relay: Some(relay_node),
            member,
            handoffs: membership.handoffs.take(),
        };
        let node = Box::pin(self.run_bound(udp, shutdown.clone(), authority));
        membership.supervise(node, shutdown).await
    }

    async fn bind_client_udp(&self) -> Result<ClientUdp> {
        // Default to an IPv6-any listener and disable v6-only mode so one socket can serve
        // both IPv6 and IPv4 peers.
        let local_addr = self
            .local_addr
            .unwrap_or_else(|| SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0));
        let advertised_addrs = self.advertised_udp_addrs()?;
        let udp_sockets = bind_udp_sockets(
            local_addr,
            advertised_addrs.first().copied(),
            u16::try_from(self.workers).context("too many UDP socket owners")?,
            self.udp_mode,
        )
        .await?;
        Ok(ClientUdp {
            sockets: udp_sockets,
            advertised: advertised_addrs,
        })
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
        udp: ClientUdp,
        shutdown: CancellationToken,
        authority: Authority<'_>,
    ) -> Result<()> {
        let Authority {
            mode: ownership_mode,
            relay: relay_node,
            mut member,
            handoffs,
        } = authority;
        let ClientUdp {
            sockets: udp_sockets,
            advertised: advertised_addrs,
        } = udp;
        let member_host = member.as_ref().map(|member| member.host);
        if let Some(bound) = &mut member {
            bound.validate()?;
        }
        let publishers = member_host
            .map(|host| {
                anyhow::ensure!(
                    self.provisioned_peers.is_empty()
                        && self.enrolled_boot.is_none()
                        && self.region_tree.is_none(),
                    "a Fabric member cannot also use WAN media links"
                );
                host.registrar()
                    .map_err(|error| anyhow::anyhow!("Fabric application edge: {error:?}"))
            })
            .transpose()?;
        let operator_listener = if self.operator_socket {
            let directory = handoffs
                .as_ref()
                .context("operator socket requires publisher handoffs")?
                .directory()
                .to_owned();
            Some(
                pulsebeam_runtime::task::spawn_blocking(move || {
                    crate::control::controller::operator::bind(&directory)
                })
                .await
                .context("ownership operator initialization worker failed")??,
            )
        } else {
            None
        };
        let workers = udp_sockets.len();
        anyhow::ensure!(
            workers == self.workers,
            "one UDP socket is required per data worker"
        );
        let local_addr = self
            .local_addr
            .unwrap_or_else(|| SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0));
        let mut control_tasks = JoinSet::new();
        let global_clock = crate::clock::reference::ClockService::start(self.time_source)
            .await
            .context("initializing the node media clock")?;
        // Register before launching services so they can cache their own metric handles.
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

        let spare_core = pulsebeam_runtime::rt::spare_core(workers);

        // This is the only owner of data-plane execution. The caller runtime
        // remains the control runtime for controller/API/metrics tasks.
        tracing::info!(workers, "starting node runtime");
        const ADDITIONAL_SERVICES: usize = 1024;
        let mut executor =
            DataExecutor::new(workers, ADDITIONAL_SERVICES, shutdown.clone()).await?;
        let fabric = crate::fabric::Control::with_launchers(
            (0..workers)
                .map(|worker| executor.service_launcher(worker))
                .collect::<std::io::Result<_>>()?,
        );
        #[cfg(all(test, feature = "transport-conformance"))]
        if let Some(control) = self.runtime_control
            && let Some(handle) = executor.migration_handle()
        {
            let _ = control.send(handle);
        }

        let mut tcp_service = None;
        let result: Result<()> = async {
        let mut tcp_rxs = Vec::with_capacity(workers);
        let mut tcp_txs = Vec::new();
        let tcp_config = self.ice_tcp.unwrap_or_else(|| {
            if self.udp_only {
                IceTcpConfig::Disabled
            } else {
                IceTcpConfig::Passive {
                    bind: local_addr,
                    limits: IceTcpLimits::default(),
                }
            }
        });
        let mut candidates: Vec<_> = udp_advertisement(&udp_sockets, &advertised_addrs)
            .into_iter()
            .map(LocalCandidate::Udp)
            .collect();
        if self.tcp_only {
            candidates.clear();
        }
        tcp_service = match tcp_config {
            IceTcpConfig::Disabled => {
                tcp_rxs.resize_with(workers, || None);
                None
            }
            IceTcpConfig::Passive { bind, limits } => {
                limits.validate(workers)?;
                for _ in 0..workers {
                    let (tx, rx) =
                        crate::ice_tcp::inbox(limits.inbox_capacity, limits.max_frame_bytes)?;
                    tcp_txs.push(tx);
                    tcp_rxs.push(Some(rx));
                }
                let (service, bound) = crate::ice_tcp::Service::start(
                    bind,
                    advertised_addrs.clone(),
                    crate::ice_tcp::Routing {
                        cluster_id: 0,
                        node_id: 0,
                        workers,
                    },
                    limits,
                    tcp_txs,
                    spare_core,
                    shutdown.clone(),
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


        let (endpoint_event_tx, endpoint_event_rx) = mailbox::bounded(
            const { core::num::NonZeroUsize::new(crate::socket::events::ENDPOINT_EVENT_CAPACITY).unwrap() },
        );
        let clock_origin = pulsebeam_runtime::time::Instant::now();
        let links = pulsebeam_link::LinkControl::new().map_err(|error| anyhow::anyhow!("creating Link owner: {error:?}"))?;
        let mut rng = self.rng.ok_or_else(|| {
            anyhow::anyhow!(
                "NodeBuilder requires an RNG; call `.rng(...)` when constructing the node"
            )
        })?;

        // Ownership proofs must retain the full seed entropy, not a u64 child seed.
        let controller_rng = rand::Rng::from_rng(&mut rng);

        let (clock_updates, clock) = pulsebeam_runtime::sync::watch::channel(global_clock.snapshot());

        let mut socket_commands = Vec::with_capacity(workers);

        // Bounded control lane shared with HTTPS admission and other low-rate work.
        let (controller_command_tx, controller_command_rx) =
            mailbox::bounded(const { core::num::NonZeroUsize::new(16).unwrap() });

        for (socket_index, ((udp_sock, tcp_rx), redirects)) in udp_sockets
            .into_iter()
            .zip(tcp_rxs)
            .zip(crate::socket::driver::Redirects::for_sockets(workers))
            .enumerate()
        {
            let socket_id = SocketId::try_from(socket_index)?;
            let (socket_command_tx, socket_command_rx) = mailbox::bounded(
                const {
                    core::num::NonZeroUsize::new(crate::socket::driver::SOCKET_COMMAND_CAPACITY)
                        .unwrap()
                },
            );
            let endpoint_event_tx = endpoint_event_tx.clone();
            let clock = clock.clone();
            let worker = socket_index;
            let fabric = fabric.on_worker(worker);
            let launcher = fabric.launcher().context("missing endpoint worker")?;

            let launch =
                move || -> std::io::Result<pulsebeam_runtime::rt::ManagedService<SocketService>> {
                    let udp_sock = udp_sock.activate()?;
                    let socket = SocketService::new(
                        socket_id,
                        udp_sock.capabilities().max_gso_segments,
                        tcp_rx,
                        socket_command_rx,
                        crate::socket::endpoint::Host {
                            events: endpoint_event_tx,
                            launcher,
                            fabric,
                            clock,
                        },
                        redirects,
                    )?;
                    Ok(pulsebeam_runtime::rt::ManagedService::new(socket, udp_sock))
                };

            executor.spawn_on(socket_id.index(), worker, launch).await?;

            socket_commands.push(socket_command_tx);
        }

        control_tasks.spawn(ignore(global_clock.run(clock_updates, shutdown.child_token())));

        if let Some(ctx) = internal_ctx {
            control_tasks.spawn(ignore(ctx.serve_internal_http(shutdown.child_token())));
        }

        // Lower control priority only after production data threads have been
        // created, so they do not inherit the control-plane scheduling policy.
        #[cfg(not(feature = "sim"))]
        pulsebeam_runtime::rt::tune_control_thread();

        let mut controller = ControllerActor::new(
            controller_rng,
            socket_commands,
            candidates,
            publishers,
        );
        controller.set_ownership_mode(ownership_mode);
        if let Some(store) = handoffs {
            controller.set_publisher_handoff_store(store)?;
        }
        controller.set_links(links, clock_origin);
        if let Some(node) = relay_node {
            controller.set_link_node(node);
        }
        #[cfg(feature = "sim")]
        let mut sim_regional_boot = self.sim_regional_boot;
        if let Some(bound) = member {
            bound.start_ownership(
                &mut controller, &mut control_tasks, clock_origin, &shutdown,
                #[cfg(feature = "sim")]
                &mut sim_regional_boot,
            ).await?;
        }
        let mut link_ids = workers..usize::MAX;
        let member = |(node, generation)| crate::cluster::mesh::Member { node, generation };
        if let Some(tree) = &self.region_tree {
            let identity = self.provisioned_peers.first().map(|local| (member(local.local), &local.receipt_key));
            let identity = identity.or_else(|| self.enrolled_boot.as_ref().and_then(|(boot, peers)| {
                Some((boot.member, &peers.first()?.receipt_key))
            }));
            let (local, key) = identity.context("region tree requires local identity")?;
            controller.set_region_tree(local, tree.clone(), clock_origin, self.protected_base_stream_bps);
            controller.set_regional_media_key(key)?;
        }
        #[cfg(feature = "sim")]
        let mut sim_enrolled_ports = self.sim_enrolled_ports;
        if let Some((boot, enrolled)) = self.enrolled_boot {
            use crate::cluster::admission::{DiscoveryBroker, MediaCredentials};
            let media = pulsebeam_link::wan::LocalIdentity::generate()
                .map_err(|error| anyhow::anyhow!("generating regional DTLS credential: {error:?}"))?;
            #[cfg(not(feature = "sim"))]
            use crate::cluster::{mesh::LinkCost, regional::Adjacency};
            #[cfg(feature = "sim")]
            if let Some(report) = sim_regional_boot {
                let _ = report.send(SimRegionalBoot {
                    generation: boot.member.generation,
                    boot_id: media.fingerprint().to_bytes(),
                });
            }
            let tree = self.region_tree.as_ref().context("boot admission requires a region tree")?;
            let (candidates, candidate_rx) = pulsebeam_runtime::sync::mpsc::channel(enrolled.len());
            let (admitted, admission_rx) = pulsebeam_runtime::sync::mpsc::channel(enrolled.len());
            controller.set_regional_boot_admissions(admission_rx)?;
            let (discovery, port) = DiscoveryBroker::channel(32);
            let first = enrolled.first().context("no enrolled control lanes")?;
            controller.set_regional_discovery(
                first.authority_epoch, first.receipt_key.clone(), enrolled.iter().map(|peer| peer.remote.0).collect(),
                clock, port,
            )?;
            for mut peer in enrolled {
                let scope = tree.enrolled_adjacency(boot.member.node, peer.remote.0).context("missing enrolled adjacency")?;
                #[cfg(not(feature = "sim"))]
                let (cost, adjacency) = {
                    let config = peer.regional_control.take().context("enrolled adjacency requires regional TLS")?;
                    let cost = LinkCost::Fixed(config.link_cost);
                    let adjacency = Adjacency::open_boot(config, boot.member, peer.remote.0, peer.authority_epoch, media.fingerprint().to_bytes(), tree)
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
                let provisioner = crate::link::wan_host::Service::launch(
                    &mut executor, link_ids.next().context("Link identity exhausted")?, &fabric,
                    peer.listen, clock_origin, peer.protected_egress_bps, shutdown.child_token(),
                ).await.context("starting enrolled Fabric WAN UDP")?;
                let credentials = MediaCredentials::new(peer.transport, media.clone(), boot.member.node, peer.remote.0);
                if scope.is_border() {
                    controller.add_enrolled_border(peer.remote.0, credentials, provisioner)?;
                } else {
                    peer.local.1 = boot.member.generation;
                    controller.add_enrolled_ownership_peer(peer, provisioner, credentials, scope.roles, cost)?;
                }
                #[cfg(not(feature = "sim"))]
                control_tasks.spawn(adjacency.run_boot(clock_origin, candidates.clone(), shutdown.child_token()));
                #[cfg(feature = "sim")]
                control_tasks.spawn(run_sim_enrolled_sessions(
                    remote, sessions, candidates.clone(), shutdown.child_token(),
                ));
            }
            drop(candidates);
            control_tasks.spawn(boot.admit_sessions(candidate_rx, admitted, Some(discovery), shutdown.child_token()));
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
                control_tasks.spawn(adjacency.run(clock_origin, sender, shutdown.child_token()));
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
            let provisioner = crate::link::wan_host::Service::launch(
                &mut executor, link_ids.next().context("Link identity exhausted")?, &fabric,
                peer.listen, clock_origin, peer.protected_egress_bps, shutdown.child_token(),
            ).await.context("starting provisioned Fabric WAN UDP")?;
            if scope.is_some_and(|scope| scope.is_border()) {
                let remote = member(peer.remote);
                controller.add_regional_border(remote, regional.context("region border requires regional control")?)?;
                controller.attach_regional_border_media(remote, peer.transport, provisioner)?;
            } else {
                controller.add_provisioned_peer(peer, provisioner, regional)?;
            }
        }
        #[cfg(feature = "sim")]
        anyhow::ensure!(sim_regional_ports.is_empty() && sim_enrolled_ports.is_empty(), "simulated regional port requires a provisioned adjacency");
        controller.set_execution(executor.migration_handle());
        if let Some(ready) = self.link_control {
            let _ = ready.send(crate::link::Control::new(controller_command_tx.clone(), member_host.map(crate::cluster::fabric::provision::Host::operator)));
        }
        #[cfg(feature = "sim")]
        if let Some(control) = self.sim_standby_control {
            let registry = self.key_registry.clone().context("simulated operator requires a key registry")?;
            let _ = control.try_send(SimStandbyControl::new(
                controller_command_tx.clone(), registry,
            ));
        }
        #[cfg(feature = "sim")]
        if let Some(notification) = self.sim_startup_notification {
            let _ = notification.try_send(());
        }

        control_tasks.spawn(ignore(controller.run(
            controller_command_rx,
            endpoint_event_rx,
            shutdown.child_token(),
        )));

        if let Some(listener) = operator_listener {
            let registry = self.key_registry.clone().context("operator socket requires a key registry")?;
            let sender = controller_command_tx.clone();
            control_tasks.spawn(crate::control::controller::operator::serve(
                listener, registry, sender, shutdown.child_token(),
            ));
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
                Ok(())
            });
        }

        // The routing state and session drivers stay on the control thread.
        // Dropping this future fences endpoint registrations before worker drain.
        let member_driver = async {
            match member_host {
                Some(host) => host.run(shutdown.child_token(), fabric_event).await,
                None => std::future::pending().await,
            }
        };
        pulsebeam_runtime::pin!(member_driver);
        loop {
            pulsebeam_runtime::select! {
                result = &mut member_driver => {
                    result.context("Fabric member stopped")?;
                    anyhow::ensure!(shutdown.is_cancelled(), "Fabric member stopped unexpectedly");
                    break;
                }
                result = control_tasks.join_next() => match result {
                    Some(result) => { result.context("control service task failed")??; }
                    None => break,
                },
                _ = shutdown.cancelled() => {
                    tracing::info!("node received shutdown");
                    break;
                }
            }
        }

        Ok(())
        }.await;
        shutdown.cancel();
        let mut control_error = None;
        while let Some(result) = control_tasks.join_next().await {
            if let Err(error) = result
                .context("draining control task")
                .and_then(|result| result)
            {
                control_error.get_or_insert(error);
            }
        }
        let tcp_result = if let Some(service) = tcp_service {
            service.finish().await
        } else {
            Ok(())
        };
        let data_result = executor.finish().await;
        result?;
        tcp_result?;
        data_result?;
        control_error.map_or(Ok(()), Err)
    }
}

fn fabric_event(local: u64, event: crate::cluster::fabric::provision::Event<'_>) {
    use crate::cluster::fabric::{provision::Event, routing::Output};
    match event {
        Event::Stopped { remote, error, .. } => {
            tracing::error!(local, remote, %error, "Fabric adjacency stopped");
        }
        Event::Failure(error) => tracing::warn!(local, ?error, "Fabric operation failed"),
        Event::InterestRefused { error, .. } => {
            tracing::warn!(local, ?error, "Fabric interest refused");
        }
        Event::Control(Output::Fence(error)) => {
            tracing::warn!(local, ?error, "Fabric association fenced");
        }
        Event::Control(Output::Overflow(key)) => tracing::warn!(
            local,
            remote = key.peer(),
            "Fabric ordered output exhausted"
        ),
        Event::Control(Output::Stopped(key, _, _, reason)) => tracing::warn!(
            local,
            remote = key.peer(),
            ?reason,
            "Fabric transmission stopped"
        ),
        Event::Control(_) | Event::Delivery(..) => {}
    }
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
            boot_id: boot.boot_id,
            control,
        };
        pulsebeam_runtime::select! {
            _ = shutdown.cancelled() => return Ok(()),
            result = sender.send(candidate) => result.context("simulated regional admission closed")?,
        }
    }
}

async fn bind_udp_socket(
    local_addr: SocketAddr,
    mode: UdpMode,
    advertised_addr: Option<SocketAddr>,
    socket_index: u16,
) -> std::io::Result<pulsebeam_udp::BoundUdpSocket> {
    #[cfg(feature = "sim")]
    {
        pulsebeam_runtime::net::bind_udp_socket(local_addr, mode, advertised_addr, socket_index)
            .await
    }
    #[cfg(not(feature = "sim"))]
    {
        let _ = (advertised_addr, socket_index);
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
    workers: u16,
    mode: UdpMode,
) -> Result<Vec<pulsebeam_udp::BoundUdpSocket>> {
    let mut sockets = Vec::with_capacity(usize::from(workers));
    for index in 0..workers {
        let socket = bind_udp_socket(local_addr, mode, advertised_addr, index)
            .await
            .with_context(|| format!("binding UDP socket {index}"))?;
        if local_addr.port() == 0 {
            local_addr.set_port(socket.local_addr().port());
        }
        sockets.push(socket);
    }
    Ok(sockets)
}

fn udp_advertisement(
    sockets: &[pulsebeam_udp::BoundUdpSocket],
    advertised_addrs: &[SocketAddr],
) -> Vec<SocketAddr> {
    if advertised_addrs.is_empty() {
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
    }
}

async fn ignore<T>(fut: impl Future<Output = T>) -> Result<()> {
    let _ = fut.await;
    Ok(())
}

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
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct ProfileParams {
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
                reason = "single process exporter for HTTP, runtime and service metrics"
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

        pub async fn serve_internal_http(self, shutdown: CancellationToken) -> Result<()> {
            const INDEX_HTML: &str = r#"
<ul>
  <li><a href="/healthz">Healthcheck</a></li>
  <li><a href="/metrics">Metrics</a></li>
  <li><a href="/debug/pprof/profile?seconds=30">CPU Profile (pprof)</a></li>
  <li><a href="/debug/pprof/profile?seconds=30&flamegraph=true">CPU Flamegraph</a></li>
</ul>
"#;

            let mut services = JoinSet::new();

            let router = {
                let prometheus = self.prometheus.clone();
                Router::new()
                    .route("/debug/pprof/profile", get(pprof_profile))
                    .route("/healthz", get(healthcheck))
                    .route("/", get(async move || Html(INDEX_HTML)))
                    .route("/metrics", get(async move || prometheus.render()))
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
    use super::*;

    #[test]
    fn the_default_node_has_one_socket_owner() {
        let builder = NodeBuilder::new();

        assert_eq!(builder.workers, 1);
        assert!(builder.local_addr.is_none());
        assert!(builder.external_addrs.is_empty());
        assert!(builder.http_api.is_none(), "no API is exposed unless asked");
        assert!(builder.internal_metrics.is_none());
        assert!(!builder.tcp_only, "UDP candidates are offered by default");
        assert!(!builder.udp_only, "TCP candidates are offered by default");
        assert!(matches!(builder.udp_mode, UdpMode::Batch));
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

    #[test]
    fn the_builder_records_what_it_was_asked_for() {
        let addr: SocketAddr = "127.0.0.1:7070".parse().unwrap();
        let builder = NodeBuilder::new()
            .workers(4)
            .local_addr(addr)
            .external_addrs(vec![addr])
            .tcp_only();

        assert_eq!(builder.workers, 4);
        assert_eq!(builder.local_addr, Some(addr));
        assert_eq!(builder.external_addrs, vec![addr]);
        assert!(builder.tcp_only);
        assert!(!builder.udp_only);
        assert!(NodeBuilder::new().udp_only().udp_only);
        assert!(!NodeBuilder::new().udp_only().tcp_only);
    }

    #[test]
    #[should_panic(expected = "at least one worker")]
    fn a_node_must_have_a_worker() {
        let _ = NodeBuilder::new().workers(0);
    }
    /// `Default` and `new` must not drift: one is what most callers get and the other is what the
    /// tests above pin down.
    #[test]
    fn default_is_new() {
        let (a, b) = (NodeBuilder::default(), NodeBuilder::new());
        assert_eq!(a.workers, b.workers);
        assert_eq!(a.tcp_only, b.tcp_only);
        assert_eq!(a.udp_only, b.udp_only);
    }
}
