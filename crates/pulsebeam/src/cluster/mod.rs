//! Optional trusted-network gossip. This service owns persistence and lifecycle,
//! independently of service execution and room authority.
pub(crate) mod admission;
pub(crate) mod boot_announcement;
mod config;
pub(crate) mod declarations;
pub mod fabric;
mod generation_floor;
mod generation_floor_transition;
pub(crate) mod handoff;
mod hierarchy;
mod identity;
pub(crate) mod mesh;
mod pinned_tls;
#[cfg(not(feature = "sim"))]
pub(crate) mod regional;
#[cfg(not(feature = "sim"))]
pub use regional::OwnershipChannel;
#[cfg(feature = "sim")]
pub type OwnershipChannel = OwnershipTls;

// One catalog entry plus its envelope. The datagram lane keeps its MTU bound.
pub(crate) const REGIONAL_FRAME_BYTES: usize =
    pulsebeam_proto::catalog::MAX_CATALOG_ENTRY_BYTES + 1024;

pub(crate) use config::MAX_PROVISIONED_PEERS;
pub use config::{
    Deployment, EnrolledPeer, Options, OwnershipConfig, OwnershipPeer, OwnershipTls,
    ProvisionedPeer, ReceiptPeer, RegionalControlConfig, ServerConfig, Topology,
};
#[cfg(not(all(test, feature = "cluster-tests")))]
pub(crate) use hierarchy::MAX_CATALOG_MEMBERS;
pub use hierarchy::RegionTree;
#[cfg(feature = "sim")]
pub use {declarations::Role as SimRegionalRole, mesh::SimLinkCost};

use anyhow::{Context, Result};
use chitchat::transport::Socket;
#[cfg(not(feature = "sim"))]
use chitchat::transport::UdpSocket;
use pulsebeam_membership::{Config, Incarnation, Membership, Metadata};
use pulsebeam_runtime::sync::CancellationToken;
use pulsebeam_runtime::task::JoinHandle;
use std::{net::SocketAddr, num::NonZeroU64, path::PathBuf};

type Slot = (pulsebeam_membership::NodeId, NonZeroU64);

#[derive(Clone)]
enum BootPolicy {
    Local,
    Transit(pulsebeam_membership::NodeId),
    Fixed(Slot),
    Enrolled {
        local: Slot,
        epoch: [u8; 16],
        direct: Vec<Slot>,
        discovered: Vec<Slot>,
    },
}

/// Membership owns the durable incarnation, not the transport or its credentials.
#[derive(Clone)]
pub struct MembershipOptions {
    pub cluster_id: String,
    pub listen: SocketAddr,
    pub advertise: SocketAddr,
    pub seeds: Vec<SocketAddr>,
    pub data_dir: PathBuf,
}

// Keep the identity lease with the socket, including cancelled startup. Field
// order ensures the socket closes before its lease can be released.
struct IdentitySocket {
    inner: Box<dyn Socket>,
    _identity: std::fs::File,
}

#[async_trait::async_trait]
impl Socket for IdentitySocket {
    fn local_addr(&self) -> Result<std::net::SocketAddr> {
        self.inner.local_addr()
    }

    async fn send(
        &mut self,
        to: std::net::SocketAddr,
        envelope: chitchat::ChitchatEnvelope,
    ) -> Result<chitchat::transport::SendOutcome> {
        self.inner.send(to, envelope).await
    }

    async fn recv(&mut self) -> Result<chitchat::transport::RecvOutcome> {
        self.inner.recv().await
    }
}

/// Reserve the identity of an isolated test node before provisioning the next
/// generation. The server still allocates and validates its own generation.
#[cfg(feature = "sim")]
pub fn prepare_provisioned_fixture(
    directory: &std::path::Path,
) -> Result<(pulsebeam_membership::NodeId, std::num::NonZeroU64)> {
    let identity = identity::Identity::allocate(directory)?;
    let next = identity
        .generation
        .checked_add(1)
        .and_then(std::num::NonZeroU64::new)
        .context("fixture membership generation exhausted")?;
    Ok((identity.node_id, next))
}

/// A committed local boot, transferred once to the member's routing host.
/// This lease fences concurrent boots. It does not authorize any peer.
pub struct MemberBoot(identity::Identity);
impl MemberBoot {
    pub fn node_id(&self) -> pulsebeam_membership::NodeId {
        self.0.node_id
    }
    pub fn generation(&self) -> u64 {
        self.0.generation
    }
}

pub struct Service {
    pub(crate) incarnation: Incarnation,
    shutdown: CancellationToken,
    task: Option<JoinHandle<Result<()>>>,
    #[cfg(all(test, feature = "cluster-tests"))]
    observations: pulsebeam_membership::Handle,
    pub(crate) boot: Option<admission::LocalBoot>,
    pub(crate) handoffs: Option<handoff::Store>,
}

/// Preflight must finish before allocating the next durable incarnation.
pub struct PreparedDeployment<C = OwnershipChannel> {
    boot: BootPolicy,
    fabric: fabric::provision::PreparedMember,
    peers: Vec<(ReceiptPeer, C)>,
}

pub struct ActiveDeployment<C = OwnershipChannel> {
    pub membership: Service,
    pub host: fabric::provision::Host,
    pub peers: Vec<(ReceiptPeer, C)>,
}

impl<C> PreparedDeployment<C> {
    #[cfg(feature = "sim")]
    pub(crate) async fn simulated_edge(
        config: fabric::provision::MemberConfig,
        peers: Vec<(ReceiptPeer, C)>,
        enrolled: bool,
    ) -> Result<Self> {
        ReceiptPeer::validate(&peers, &config.roster)?;
        let (member, boot) = BootPolicy::edge(&peers, enrolled)?;
        let fabric = config.prepare(member).await?;
        Ok(Self {
            boot,
            fabric,
            peers,
        })
    }

    pub async fn enroll(&self, data_dir: PathBuf) -> Result<()> {
        self.boot.clone().enroll(data_dir).await
    }

    pub async fn start(self, options: MembershipOptions) -> Result<ActiveDeployment<C>> {
        self.fabric.check_gossip(options.listen)?;
        let (membership, boot) = options.start(self.boot).await?;
        Ok(ActiveDeployment {
            membership,
            host: self.fabric.activate(boot)?,
            peers: self.peers,
        })
    }
}

impl Deployment {
    pub async fn prepare(self) -> Result<PreparedDeployment> {
        pulsebeam_runtime::task::spawn_blocking(move || self.preflight())
            .await
            .context("deployment provisioning worker failed")?
    }

    fn preflight(self) -> Result<PreparedDeployment> {
        let (member, boot, peers) = match (self.ownership, self.transit_member) {
            (Some(owner), None) => {
                let peers = owner.load(&self.fabric.roster)?;
                let (member, boot) = BootPolicy::edge(&peers, self.boot_admission)?;
                (member, boot, peers)
            }
            (None, Some(member)) => {
                anyhow::ensure!(
                    !self.boot_admission
                        && !self
                            .fabric
                            .roster
                            .routers
                            .iter()
                            .any(|r| r.member == member && r.edge),
                    "transit member cannot have application or receipt authority"
                );
                (member, BootPolicy::Transit(member), Vec::new())
            }
            _ => anyhow::bail!("Fabric requires either ownership or a transit member"),
        };
        let fabric = self.fabric.preflight(member)?;
        #[cfg(not(feature = "sim"))]
        let peers = peers
            .into_iter()
            .map(|(peer, config)| {
                Ok((
                    peer,
                    OwnershipChannel::load(config).context("preparing ownership control")?,
                ))
            })
            .collect::<Result<_>>()?;
        Ok(PreparedDeployment {
            boot,
            fabric,
            peers,
        })
    }
}

impl Options {
    fn discovered_slots(
        &self,
        local: pulsebeam_membership::NodeId,
    ) -> Vec<(pulsebeam_membership::NodeId, std::num::NonZeroU64)> {
        self.region_tree
            .iter()
            .flat_map(RegionTree::discovery_slots)
            .filter(|member| {
                member.node != local
                    && !self
                        .enrolled_peers
                        .iter()
                        .any(|peer| peer.remote.0 == member.node)
            })
            .map(|member| (member.node, member.generation))
            .collect()
    }

    fn startup(self) -> Result<(MembershipOptions, BootPolicy)> {
        self.validate_topology()?;
        #[cfg(feature = "sim")]
        anyhow::ensure!(
            self.topology == Topology::SingleNode
                || ((!self.ownership_peers.is_empty() || !self.enrolled_peers.is_empty())
                    && self.seeds.is_empty()),
            "multi-node simulation requires provisioned ownership and no gossip seeds"
        );
        let boot = if let Some(first) = self.enrolled_peers.first() {
            BootPolicy::Enrolled {
                local: first.local,
                epoch: first.authority_epoch,
                direct: self.enrolled_peers.iter().map(|peer| peer.remote).collect(),
                discovered: self.discovered_slots(first.local.0),
            }
        } else {
            self.ownership_peers
                .first()
                .map_or(BootPolicy::Local, |first| BootPolicy::Fixed(first.local))
        };
        Ok((
            MembershipOptions {
                cluster_id: self.cluster_id,
                listen: self.listen,
                advertise: self.advertise,
                seeds: self.seeds,
                data_dir: self.data_dir,
            },
            boot,
        ))
    }

    /// Create initial admission floors while offline. Never replaces existing floors.
    pub async fn enroll_regional_boots(self) -> Result<()> {
        let (membership, boot) = self.startup()?;
        boot.enroll(membership.data_dir).await
    }
}

impl BootPolicy {
    fn edge<C>(
        peers: &[(ReceiptPeer, C)],
        enrolled: bool,
    ) -> Result<(pulsebeam_membership::NodeId, Self)> {
        let (first, _) = peers.first().context("missing ownership peer")?;
        let boot = if enrolled {
            Self::Enrolled {
                local: first.local,
                epoch: first.authority_epoch,
                direct: peers.iter().map(|(peer, _)| peer.remote).collect(),
                discovered: Vec::new(),
            }
        } else {
            Self::Fixed(first.local)
        };
        Ok((first.local.0, boot))
    }

    async fn enroll(self, data_dir: PathBuf) -> Result<()> {
        anyhow::ensure!(
            !data_dir.as_os_str().is_empty(),
            "missing membership data directory"
        );
        let BootPolicy::Enrolled {
            local,
            epoch,
            direct,
            discovered,
        } = self
        else {
            anyhow::bail!("enrollment requires cluster.boot_admission = true");
        };
        pulsebeam_runtime::task::spawn_blocking(move || {
            let identity = identity::Identity::lock_enrolled(&data_dir, local.0)?;
            generation_floor::Store::enroll(&data_dir, &identity, epoch, direct, discovered)?;
            Ok(())
        })
        .await
        .context("regional enrollment worker failed")?
    }
}

impl MembershipOptions {
    async fn start(self, policy: BootPolicy) -> Result<(Service, MemberBoot)> {
        anyhow::ensure!(
            !self.data_dir.as_os_str().is_empty(),
            "missing membership data directory"
        );
        #[cfg(feature = "sim")]
        anyhow::ensure!(
            self.seeds.is_empty(),
            "simulated membership cannot contact gossip seeds"
        );
        Config::validate_network(&self.cluster_id, self.listen, self.advertise, &self.seeds)?;
        // A bind refusal must not burn an exact, already provisioned generation.
        #[cfg(not(feature = "sim"))]
        let socket: Box<dyn Socket> = Box::new(
            UdpSocket::open(self.listen)
                .await
                .context("binding gossip UDP")?,
        );
        #[cfg(feature = "sim")]
        let socket = chitchat::transport::Transport::open(
            &chitchat::transport::ChannelTransport::default(),
            self.listen,
        )
        .await?;

        let (identity, boot, handoffs) =
            pulsebeam_runtime::task::spawn_blocking(move || -> Result<_> {
                // Refuse an unavailable or corrupt authority checkpoint before
                // advancing the incarnation, not after starting membership.
                let handoffs = match policy {
                    BootPolicy::Local | BootPolicy::Transit(_) => None,
                    BootPolicy::Fixed(_) | BootPolicy::Enrolled { .. } => {
                        Some(handoff::Store::open(&self.data_dir)?)
                    }
                };
                let identity = match policy {
                    BootPolicy::Local => identity::Identity::allocate(&self.data_dir)?,
                    BootPolicy::Transit(member) => {
                        identity::Identity::allocate_enrolled(&self.data_dir, member)?
                    }
                    BootPolicy::Fixed(expected) => {
                        identity::Identity::allocate_provisioned(&self.data_dir, expected)?
                    }
                    BootPolicy::Enrolled {
                        local,
                        epoch,
                        direct,
                        discovered,
                    } => {
                        let identity =
                            identity::Identity::allocate_enrolled(&self.data_dir, local.0)?;
                        let generation = NonZeroU64::new(identity.generation)
                            .context("empty committed boot generation")?;
                        anyhow::ensure!(
                            generation >= local.1,
                            "committed identity is below regional enrollment"
                        );
                        let store =
                            generation_floor::Store::open(&self.data_dir, &identity, epoch)?;
                        store.check_slots(direct, discovered)?;
                        let boot = admission::LocalBoot::new(
                            mesh::Member {
                                node: local.0,
                                generation,
                            },
                            store,
                        )?;
                        return Ok((identity, Some(boot), handoffs));
                    }
                };
                Ok((identity, None, handoffs))
            })
            .await
            .context("membership identity worker failed")??;
        let config = Config {
            cluster_id: self.cluster_id,
            incarnation: Incarnation {
                node_id: identity.node_id,
                generation_id: identity.generation,
                gossip_advertise_addr: self.advertise,
            },
            listen_addr: self.listen,
            seeds: self.seeds,
            metadata: Metadata::new(),
        };
        Service::start_bound(config, identity, boot, handoffs, socket).await
    }
}

impl Service {
    pub(crate) async fn start(options: Options) -> Result<(Self, MemberBoot)> {
        let (membership, boot) = options.startup()?;
        membership.start(boot).await
    }

    async fn start_bound(
        config: Config,
        identity: identity::Identity,
        boot: Option<admission::LocalBoot>,
        handoffs: Option<handoff::Store>,
        socket: Box<dyn Socket>,
    ) -> Result<(Self, MemberBoot)> {
        let incarnation = config.incarnation.clone();
        let socket = Box::new(IdentitySocket {
            inner: socket,
            _identity: identity.retain_lock()?,
        });
        let (membership, observations) = Membership::start(config, socket).await?;
        let shutdown = CancellationToken::new();
        let cancellation = shutdown.clone();
        #[cfg(not(all(test, feature = "cluster-tests")))]
        drop(observations);
        let task = pulsebeam_runtime::task::spawn(membership.run(cancellation));
        tracing::info!(node_id = %incarnation.node_id, generation = incarnation.generation_id, gossip = %incarnation.gossip_advertise_addr, "cluster membership started (trusted network only)");
        Ok((
            Self {
                incarnation,
                shutdown,
                task: Some(task),
                #[cfg(all(test, feature = "cluster-tests"))]
                observations,
                boot,
                handoffs,
            },
            MemberBoot(identity),
        ))
    }

    pub(crate) fn check_member(&self, host: &fabric::provision::Host) -> Result<()> {
        let boot = host.boot();
        anyhow::ensure!(
            boot.node_id() == self.incarnation.node_id
                && boot.generation() == self.incarnation.generation_id,
            "Fabric member does not match the committed membership boot"
        );
        Ok(())
    }

    /// Transit members have no client services, controller or receipt authority.
    pub async fn run_transit(
        self,
        host: &fabric::provision::Host,
        shutdown: CancellationToken,
        emit: impl FnMut(u64, fabric::provision::Event<'_>),
    ) -> Result<()> {
        self.check_member(host)?;
        anyhow::ensure!(
            self.handoffs.is_none()
                && self.boot.is_none()
                && matches!(
                    host.registrar(),
                    Err(fabric::routing::Error::PublisherDenied)
                ),
            "an application edge cannot run as a transit member"
        );
        self.supervise(host.run(shutdown.child_token(), emit), shutdown)
            .await
    }

    pub async fn supervise(
        self,
        node: impl std::future::Future<Output = Result<()>>,
        shutdown: CancellationToken,
    ) -> Result<()> {
        let mut service = self;
        pulsebeam_runtime::pin!(node);
        let result = pulsebeam_runtime::select! {
            result = &mut node => result,
            result = service.wait() => {
                shutdown.cancel();
                let _ = (&mut node).await;
                match result {
                    Ok(()) => Err(anyhow::anyhow!("membership stopped unexpectedly")),
                    Err(error) => Err(error).context("membership failed; node shut down"),
                }
            }
        };
        shutdown.cancel();
        result.and(service.finish().await)
    }

    async fn wait(&mut self) -> Result<()> {
        let result = self
            .task
            .as_mut()
            .context("membership task already joined")?
            .await;
        self.task.take();
        result.context("membership supervisor task failed")?
    }

    pub(crate) async fn finish(mut self) -> Result<()> {
        self.shutdown.cancel();
        if let Some(task) = self.task.take() {
            task.await.context("membership supervisor task failed")??;
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "cluster-tests"))]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use chitchat::ChitchatEnvelope;
    use chitchat::transport::{RecvOutcome, SendOutcome};
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::time::Duration;

    struct ProbeSocket {
        inner: UdpSocket,
        state: PathBuf,
        generation: u64,
        failure: &'static str,
    }

    impl Drop for ProbeSocket {
        fn drop(&mut self) {
            assert!(
                self.state
                    .parent()
                    .is_some_and(|directory| identity::Identity::allocate(directory).is_err()),
                "identity lease released before socket closed"
            );
        }
    }

    #[async_trait]
    impl Socket for ProbeSocket {
        fn local_addr(&self) -> Result<SocketAddr> {
            self.inner.local_addr()
        }
        async fn send(
            &mut self,
            to: SocketAddr,
            envelope: ChitchatEnvelope,
        ) -> Result<SendOutcome> {
            let state: serde_json::Value = serde_json::from_slice(&std::fs::read(&self.state)?)?;
            anyhow::ensure!(
                state.get("generation").and_then(serde_json::Value::as_u64)
                    == Some(self.generation),
                "first packet preceded durable generation commit"
            );
            if self.failure == "send" {
                anyhow::bail!("injected fatal send");
            }
            self.inner.send(to, envelope).await
        }
        async fn recv(&mut self) -> Result<RecvOutcome> {
            if self.failure == "recv" {
                anyhow::bail!("injected fatal receive");
            }
            self.inner.recv().await
        }
    }

    #[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
    async fn enrolled_startup_rotates_boot_identity_without_reprovisioning() {
        use declarations::Role;
        use pulsebeam_core::auth::ApiSigningKey;
        use pulsebeam_membership::NodeId;
        use std::num::{NonZeroU16, NonZeroU64};

        let dir = tempfile::tempdir().unwrap();
        let identity = identity::Identity::allocate(dir.path()).unwrap();
        let local = identity.node_id;
        drop(identity);
        let remote = NodeId::new();
        let local_key = ApiSigningKey::from_seed([17; 32]);
        let remote_key = ApiSigningKey::from_seed([18; 32]).public_key();
        let ports = UdpSocket::open("[::1]:0".parse().unwrap()).await.unwrap();
        let listen = ports.local_addr().unwrap();
        drop(ports);
        let min = NonZeroU64::MIN;
        let options = Options {
            cluster_id: "enrolled-startup".into(),
            topology: Topology::MultiNode,
            listen,
            advertise: listen,
            seeds: vec![],
            data_dir: dir.path().to_owned(),
            ownership_peers: vec![],
            enrolled_peers: vec![EnrolledPeer {
                listen: "[::1]:9010".parse().unwrap(),
                local: (local, min),
                remote: (remote, min),
                transport: "[::1]:9011".parse().unwrap(),
                regional_control: Some(RegionalControlConfig {
                    region: "test".into(),
                    role: Role::Edge,
                    peer_role: Role::Router,
                    link_cost: NonZeroU16::MIN,
                    tls: OwnershipTls {
                    listen: "[::1]:9020".parse().unwrap(),
                    endpoint: "[::1]:9021".parse().unwrap(),
                    peer_name: "neighbor.test".into(),
                    certificate_pem: "/unused".into(),
                    private_key_pem: "/unused".into(),
                    peer_ca_pem: "/unused".into(),
                    peer_certificate_der: "/unused".into(),
                    },
                }),
                relay_from: None,
                protected_egress_bps: None,
                authority_epoch: [7; 16],
                receipt_key: local_key.clone(),
                peer_receipt_key: remote_key,
            }],
            region_tree: Some(
                serde_json::from_value(serde_json::json!({
                    "regions": [{"name":"test", "members":[
                        {"node":local, "generation":1, "role":"edge", "boot_key": local_key.public_key()},
                        {"node":remote, "generation":1, "role":"router", "boot_key": remote_key}
                    ]}],
                    "borders": []
                }))
                .unwrap(),
            ),
            protected_base_stream_bps: None,
        };
        let rejected = Service::start(options.clone()).await.err().unwrap();
        assert!(format!("{rejected:#}").contains("opening enrolled regional generation floors"));
        options.clone().enroll_regional_boots().await.unwrap();
        assert!(options.clone().enroll_regional_boots().await.is_err());

        let (first, member) = Service::start(options.clone()).await.unwrap();
        assert!(first.handoffs.is_some());
        let first_boot = first.boot.as_ref().unwrap();
        let prior = first_boot.member;
        let old_id = first_boot.boot_id;
        assert_eq!(prior.node, local);
        assert!(options.clone().enroll_regional_boots().await.is_err());
        assert_eq!(member.node_id(), prior.node);
        assert_eq!(member.generation(), prior.generation.get());
        first.finish().await.unwrap();
        assert!(identity::Identity::allocate(dir.path()).is_err());
        drop(member);
        let (restarted, _member) = Service::start(options).await.unwrap();
        let current = restarted.boot.as_ref().unwrap();
        assert_eq!(current.member.node, local);
        assert_eq!(current.member.generation.get(), prior.generation.get() + 1);
        assert_ne!(current.boot_id, old_id);
        restarted.finish().await.unwrap();
    }

    #[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
    async fn real_udp_commit_precedes_packets_and_shutdown_releases_socket_and_lock() {
        let dir = tempfile::tempdir().unwrap();
        let mut peer = UdpSocket::open("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let seed = peer.local_addr().unwrap();
        for (generation, failure) in [(1, ""), (2, "recv"), (3, "send")] {
            let socket = UdpSocket::open("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let listen = socket.local_addr().unwrap();
            let identity = identity::Identity::allocate(dir.path()).unwrap();
            let id = identity.node_id;
            assert_eq!(identity.generation, generation);
            let config = Config {
                cluster_id: "udp-smoke".into(),
                incarnation: Incarnation {
                    node_id: id,
                    generation_id: generation,
                    gossip_advertise_addr: listen,
                },
                listen_addr: listen,
                seeds: vec![seed],
                metadata: Metadata::new(),
            };
            let socket = ProbeSocket {
                inner: socket,
                state: dir.path().join("membership-state.json"),
                generation,
                failure,
            };
            let (service, member) =
                Service::start_bound(config, identity, None, None, Box::new(socket))
                    .await
                    .unwrap();
            assert_eq!(service.incarnation.node_id, member.node_id());
            assert_eq!(service.incarnation.generation_id, member.generation());
            drop(member);
            assert!(identity::Identity::allocate(dir.path()).is_err());
            assert_eq!(
                service.observations.snapshot().highest_generations[&id],
                generation
            );
            if failure.is_empty() {
                let packet = pulsebeam_runtime::time::timeout(Duration::from_secs(2), peer.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    matches!(packet.envelope.message, chitchat::ChitchatMessage::Syn { cluster_id, .. } if cluster_id == "udp-smoke")
                );
                service.finish().await.unwrap();
            } else {
                let shutdown = CancellationToken::new();
                let stopped = std::cell::Cell::new(false);
                let node = async {
                    shutdown.cancelled().await;
                    stopped.set(true);
                    Ok(())
                };
                assert!(
                    pulsebeam_runtime::time::timeout(
                        Duration::from_secs(2),
                        service.supervise(node, shutdown.clone())
                    )
                    .await
                    .unwrap()
                    .is_err()
                );
                assert!(shutdown.is_cancelled() && stopped.get());
            }
            let rebound = UdpSocket::open(listen).await.unwrap();
            drop(rebound);
        }
        assert_eq!(
            identity::Identity::allocate(dir.path()).unwrap().generation,
            4
        );
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        // The socket retains the identity lease until detached cleanup closes it.
        self.shutdown.cancel();
    }
}
