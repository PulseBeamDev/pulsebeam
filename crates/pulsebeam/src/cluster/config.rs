use std::collections::BTreeSet;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::num::{NonZeroU16, NonZeroU64};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use pulsebeam_core::auth::{ApiPublicKey, ApiSigningKey};
use pulsebeam_link::{
    NetworkPeer,
    wan::{self, Fingerprint, LocalIdentity},
};
use pulsebeam_membership::NodeId;
use serde::Deserialize;

use super::{
    declarations::Role,
    hierarchy::{Adjacency, RegionTree, valid_region_name},
    mesh::Member,
};

pub(crate) const MAX_PROVISIONED_PEERS: usize = 16;

/// Static provisioning, independent of the membership lease and gossip.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deployment {
    pub fabric: super::fabric::provision::MemberConfig,
    pub ownership: Option<OwnershipConfig>,
    pub transit_member: Option<NodeId>,
    #[serde(default)]
    pub boot_admission: bool,
}

/// A single receipt issuer and its directly authenticated peers. Membership
/// generations are exact for fixed deployments and minima for enrolled ones.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnershipConfig {
    pub local_node: NodeId,
    pub local_generation: NonZeroU64,
    #[serde(deserialize_with = "receipt_epoch")]
    pub authority_epoch: [u8; 16],
    pub receipt_key_file: PathBuf,
    pub peers: Vec<OwnershipPeer>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnershipPeer {
    pub node: NodeId,
    pub generation: NonZeroU64,
    pub receipt_key: ApiPublicKey,
    pub tls: OwnershipTls,
}

fn receipt_epoch<'de, D: serde::Deserializer<'de>>(input: D) -> Result<[u8; 16], D::Error> {
    parse_hex(&String::deserialize(input)?)
        .ok_or_else(|| serde::de::Error::custom("expected 32 hexadecimal ownership epoch digits"))
}

impl OwnershipConfig {
    /// Read on the provisioning worker before reserving a membership generation.
    pub fn load(
        self,
        roster: &super::fabric::provision::Manifest,
    ) -> Result<Vec<(ReceiptPeer, OwnershipTls)>> {
        ensure!(
            (1..=MAX_PROVISIONED_PEERS).contains(&self.peers.len()),
            "invalid ownership peer count"
        );
        OwnershipTls::validate_ports(self.peers.iter().map(|peer| &peer.tls))?;
        let local_routers: BTreeSet<_> = roster
            .routers
            .iter()
            .filter(|r| r.member == self.local_node)
            .map(|r| r.id)
            .collect();
        let receipt_key = read_receipt_key(&self.receipt_key_file)?;
        let peers = self
            .peers
            .into_iter()
            .map(|peer| {
                ensure!(
                    !roster
                        .links
                        .iter()
                        .flat_map(|link| link.ends)
                        .any(|end| end.tcp == peer.tls.endpoint
                            || end.tcp == peer.tls.listen
                            || (local_routers.contains(&end.router)
                                && listeners_overlap(end.tcp, peer.tls.listen))),
                    "ownership and Fabric TCP endpoints must be distinct"
                );
                Ok((
                    ReceiptPeer {
                        local: (self.local_node, self.local_generation),
                        remote: (peer.node, peer.generation),
                        authority_epoch: self.authority_epoch,
                        receipt_key: receipt_key.clone(),
                        peer_receipt_key: peer.receipt_key,
                    },
                    peer.tls,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        ReceiptPeer::validate(&peers, roster)?;
        Ok(peers)
    }
}

impl ReceiptPeer {
    pub(super) fn validate<T>(
        peers: &[(Self, T)],
        roster: &super::fabric::provision::Manifest,
    ) -> Result<()> {
        let (first, _) = peers.first().context("missing ownership peer")?;
        ensure!(
            peers.len() <= MAX_PROVISIONED_PEERS,
            "too many ownership peers"
        );
        ensure!(
            first.authority_epoch != [0; 16],
            "empty ownership authority epoch"
        );
        let mut edges: BTreeSet<_> = roster
            .routers
            .iter()
            .filter(|r| r.edge)
            .map(|r| r.member)
            .collect();
        ensure!(
            edges.remove(&first.local.0),
            "ownership issuer requires a local application edge"
        );
        let issuer = first.receipt_key.public_key();
        let mut keys = BTreeSet::from([*issuer.as_bytes()]);
        for (peer, _) in peers {
            ensure!(
                peer.local == first.local
                    && peer.authority_epoch == first.authority_epoch
                    && peer.receipt_key.public_key() == issuer,
                "inconsistent local ownership issuer"
            );
            ensure!(
                edges.remove(&peer.remote.0),
                "missing or repeated ownership application edge"
            );
            ensure!(
                keys.insert(*peer.peer_receipt_key.as_bytes()),
                "ownership receipt keys must be distinct"
            );
        }
        Ok(())
    }
}

fn read_receipt_key(path: &Path) -> Result<ApiSigningKey> {
    let signing_key =
        zeroize::Zeroizing::new(read_identity_file(path).context("reading receipt signing key")?);
    std::str::from_utf8(&signing_key)
        .ok()
        .and_then(|key| key.trim().parse().ok())
        .context("receipt signing key must be base64url PKCS#8")
}

/// Receipt authority is pinned to the committed boot, not to a media session.
#[derive(Clone)]
pub struct ReceiptPeer {
    pub local: (NodeId, NonZeroU64),
    pub remote: (NodeId, NonZeroU64),
    pub authority_epoch: [u8; 16],
    pub receipt_key: ApiSigningKey,
    pub peer_receipt_key: ApiPublicKey,
}

impl<T> From<ProvisionedPeer<T>> for ReceiptPeer {
    fn from(peer: ProvisionedPeer<T>) -> Self {
        Self {
            local: peer.local,
            remote: peer.remote,
            authority_epoch: peer.authority_epoch,
            receipt_key: peer.receipt_key,
            peer_receipt_key: peer.peer_receipt_key,
        }
    }
}

/// Identities pinned for one ownership Link. Never reuse a DTLS
/// private key across committed incarnations or between nodes.
#[derive(Clone)]
pub struct ProvisionedPeer<T = NetworkPeer> {
    pub listen: SocketAddr,
    pub local: (NodeId, NonZeroU64),
    pub remote: (NodeId, NonZeroU64),
    pub transport: T,
    /// Explicit programmatic selection of the WAN carrier, with no fallback.
    pub regional_control: Option<RegionalControlConfig>,
    /// Explicitly allow WAN sources from this pinned upstream on this outgoing edge.
    pub relay_from: Option<NodeId>,
    /// Wire-rate budget provisioned for protected live sends on this directed hop.
    pub protected_egress_bps: Option<NonZeroU64>,
    pub authority_epoch: [u8; 16],
    pub receipt_key: ApiSigningKey,
    pub peer_receipt_key: ApiPublicKey,
}

/// Provisioned policy without a DTLS pin. The peer pin is supplied by an admitted boot.
pub type EnrolledPeer = ProvisionedPeer<SocketAddr>;

impl<T> std::fmt::Debug for ProvisionedPeer<T> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("ProvisionedPeer")
            .field("listen", &self.listen)
            .field("local", &self.local)
            .field("remote", &self.remote)
            .finish_non_exhaustive()
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub cluster: Option<ClusterConfig>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegionalControlConfig {
    pub(crate) region: String,
    pub(crate) role: Role,
    pub(crate) peer_role: Role,
    #[serde(default = "super::mesh::default_link_cost")]
    #[cfg_attr(
        feature = "sim",
        expect(
            dead_code,
            reason = "part of the shared config schema; simulation injects its own regional link settings"
        )
    )]
    pub(crate) link_cost: NonZeroU16,
    #[serde(flatten)]
    pub(crate) tls: OwnershipTls,
}

/// Pinned ownership channel. Neither its credentials nor its addresses
/// authorize a Fabric session.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnershipTls {
    pub listen: SocketAddr,
    pub endpoint: SocketAddr,
    pub peer_name: String,
    pub certificate_pem: PathBuf,
    pub private_key_pem: PathBuf,
    pub peer_ca_pem: PathBuf,
    pub peer_certificate_der: PathBuf,
}

impl RegionalControlConfig {
    pub(super) fn scoped<'a>(
        &self,
        tree: &'a RegionTree,
        local: (NodeId, NonZeroU64),
        peer: (NodeId, NonZeroU64),
    ) -> Result<Adjacency<'a>> {
        let scope = tree
            .adjacency(peer_member(local), peer_member(peer))
            .context("regional adjacency is not authorized by the configured region tree")?;
        ensure!(
            scope.local_region == self.region && scope.roles == (self.role, self.peer_role),
            "regional adjacency identity or roles do not agree with the region tree"
        );
        Ok(scope)
    }
}

pub(super) fn listeners_overlap(a: SocketAddr, b: SocketAddr) -> bool {
    a.port() == b.port() && (a.ip() == b.ip() || a.ip().is_unspecified() || b.ip().is_unspecified())
}

impl OwnershipTls {
    pub(crate) fn validate_ports<'a>(ports: impl Iterator<Item = &'a Self>) -> Result<()> {
        let mut listeners = BTreeSet::new();
        let mut endpoints = BTreeSet::new();
        for port in ports {
            Self::ipv6(port.listen, true).context("ownership listener")?;
            Self::ipv6(port.endpoint, false).context("ownership endpoint")?;
            ensure!(
                rustls::pki_types::DnsName::try_from(port.peer_name.as_str()).is_ok(),
                "invalid ownership peer DNS name"
            );
            ensure!(
                !listeners
                    .iter()
                    .any(|&other| listeners_overlap(other, port.listen))
                    && endpoints.insert(port.endpoint),
                "ownership channels require distinct listeners and endpoints"
            );
            listeners.insert(port.listen);
        }
        ensure!(
            listeners.is_disjoint(&endpoints),
            "ownership listeners cannot also be peer endpoints"
        );
        Ok(())
    }

    pub(crate) fn ipv6(addr: SocketAddr, listen: bool) -> Result<std::net::SocketAddrV6> {
        let SocketAddr::V6(addr) = addr else {
            anyhow::bail!("regional cluster requires IPv6 endpoints");
        };
        ensure!(
            addr.port() != 0
                && addr.scope_id() == 0
                && addr.ip().to_ipv4_mapped().is_none()
                && !addr.ip().is_multicast()
                && !addr.ip().is_unicast_link_local()
                && (listen || !addr.ip().is_unspecified()),
            "invalid regional IPv6 endpoint"
        );
        Ok(addr)
    }
}

impl ServerConfig {
    pub fn read(path: Option<&Path>) -> Result<Self> {
        match path {
            None => Ok(Self::default()),
            Some(path) => {
                let bytes = std::fs::read_to_string(path)
                    .with_context(|| format!("reading server config {}", path.display()))?;
                toml::from_str(&bytes)
                    .with_context(|| format!("invalid server config {}", path.display()))
            }
        }
    }

    pub async fn resolve(self, data_dir: Option<PathBuf>) -> Result<Option<Options>> {
        let Some(cluster) = self.cluster else {
            return Ok(None);
        };
        let data_dir = data_dir.context("[cluster] requires an explicit --data-dir")?;
        ensure!(
            !data_dir.as_os_str().is_empty(),
            "--data-dir must not be empty"
        );
        ensure!(
            !cluster.id.trim().is_empty()
                && cluster.id.len() <= 128
                && !cluster.id.chars().any(char::is_control),
            "cluster.id must contain 1..128 bytes without control characters"
        );
        ensure!(
            !cluster.advertise_host.trim().is_empty(),
            "cluster.advertise_host is required and must be peer reachable"
        );
        let listen = cluster.gossip.listen;
        ensure!(
            listen.port() != 0 && !listen.ip().is_multicast(),
            "cluster.gossip.listen must have a nonzero port and a unicast or wildcard bind address"
        );
        ensure!(
            !matches!(listen.ip(), IpAddr::V4(ip) if ip.is_broadcast()),
            "cluster.gossip.listen cannot be a broadcast address"
        );
        let advertise = resolve_host(&cluster.advertise_host, listen.port())
            .await
            .context("resolving cluster.advertise_host")?;
        ensure!(
            advertise.is_ipv4() == listen.is_ipv4(),
            "cluster.advertise_host and gossip.listen must use the same IP family"
        );
        let mut seeds = BTreeSet::new();
        for seed in cluster.seeds {
            let resolved = unique_endpoint(
                pulsebeam_runtime::net::lookup_host(&seed)
                    .await
                    .with_context(|| format!("resolving cluster seed {seed}"))?,
            )
            .with_context(|| format!("invalid cluster seed {seed}"))?;
            ensure!(
                resolved.is_ipv4() == listen.is_ipv4(),
                "cluster seed {seed} has a different IP family from gossip.listen"
            );
            seeds.insert(resolved);
        }
        let (ownership_peers, enrolled_peers) = if cluster.adjacency.is_empty() {
            ensure!(
                !cluster.boot_admission,
                "boot admission requires regional adjacencies"
            );
            (Vec::new(), Vec::new())
        } else {
            ensure!(
                cluster.topology == Topology::MultiNode,
                "[[cluster.adjacency]] requires multi_node topology"
            );
            ensure!(
                cluster.adjacency.len() <= MAX_PROVISIONED_PEERS,
                "too many provisioned adjacencies"
            );
            let peers = cluster.adjacency;
            let enrolled = cluster.boot_admission;
            pulsebeam_runtime::task::spawn_blocking(move || -> Result<_> {
                if enrolled {
                    Ok((
                        vec![],
                        peers
                            .into_iter()
                            .map(PeerConfig::resolve_enrolled)
                            .collect::<Result<_>>()?,
                    ))
                } else {
                    Ok((
                        peers
                            .into_iter()
                            .map(PeerConfig::resolve)
                            .collect::<Result<_>>()?,
                        vec![],
                    ))
                }
            })
            .await
            .context("regional adjacency credential worker failed")??
        };
        let options = Options {
            cluster_id: cluster.id,
            topology: cluster.topology,
            listen,
            advertise,
            seeds: seeds.into_iter().collect(),
            data_dir,
            ownership_peers,
            enrolled_peers,
            region_tree: cluster.region_tree,
            protected_base_stream_bps: cluster.protected_base_stream_bps,
        };
        options.validate_topology()?;
        Ok(Some(options))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClusterConfig {
    id: String,
    advertise_host: String,
    #[serde(default)]
    topology: Topology,
    #[serde(default)]
    seeds: Vec<String>,
    #[serde(default)]
    gossip: GossipConfig,
    #[serde(default)]
    adjacency: Vec<PeerConfig>,
    #[serde(default)]
    boot_admission: bool,
    region_tree: Option<RegionTree>,
    protected_base_stream_bps: Option<NonZeroU64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerConfig {
    listen: SocketAddr,
    local_node: NodeId,
    local_generation: NonZeroU64,
    certificate_der: Option<PathBuf>,
    key_pkcs8_der: Option<PathBuf>,
    peer_node: NodeId,
    peer_generation: NonZeroU64,
    peer_endpoint: SocketAddr,
    peer_sha256: Option<String>,
    authority_epoch: String,
    receipt_key_file: PathBuf,
    peer_receipt_key: ApiPublicKey,
    protected_egress_bps: Option<NonZeroU64>,
    regional_control: RegionalControlConfig,
}

impl PeerConfig {
    fn resolve(self) -> Result<ProvisionedPeer> {
        let expected_peer = self
            .peer_sha256
            .as_deref()
            .and_then(parse_hex)
            .map(Fingerprint::from_bytes)
            .context("cluster.adjacency.peer_sha256 must be 64 hexadecimal digits")?;
        let certificate = read_identity_file(
            self.certificate_der
                .as_deref()
                .context("missing Link certificate path")?,
        )
        .context("reading Link certificate")?;
        let key = read_identity_file(
            self.key_pkcs8_der
                .as_deref()
                .context("missing Link private key path")?,
        )
        .context("reading Link private key")?;
        let credential = LocalIdentity::from_der(certificate, key)
            .map_err(|_| anyhow::anyhow!("invalid Link certificate or PKCS#8 key"))?;
        let transport = NetworkPeer {
            endpoint: self.peer_endpoint,
            credential,
            expected_peer,
            role: if self.local_node < self.peer_node {
                wan::Role::Client
            } else {
                wan::Role::Server
            },
        };
        self.with_transport(transport)
    }

    fn resolve_enrolled(self) -> Result<EnrolledPeer> {
        ensure!(
            self.certificate_der.is_none()
                && self.key_pkcs8_der.is_none()
                && self.peer_sha256.is_none(),
            "boot admission derives DTLS credentials and pins; remove the fixed Link certificate, key and peer pin"
        );
        let endpoint = self.peer_endpoint;
        self.with_transport(endpoint)
    }

    fn with_transport<T>(self, transport: T) -> Result<ProvisionedPeer<T>> {
        let authority_epoch = parse_hex(&self.authority_epoch)
            .context("cluster.adjacency.authority_epoch must be 32 hexadecimal digits")?;
        let receipt_key = read_receipt_key(&self.receipt_key_file)?;
        Ok(ProvisionedPeer {
            listen: self.listen,
            local: (self.local_node, self.local_generation),
            remote: (self.peer_node, self.peer_generation),
            authority_epoch,
            receipt_key,
            peer_receipt_key: self.peer_receipt_key,
            regional_control: Some(self.regional_control),
            relay_from: None,
            protected_egress_bps: self.protected_egress_bps,
            transport,
        })
    }
}

fn parse_hex<const N: usize>(input: &str) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    if input.len() != bytes.len().saturating_mul(2) {
        return None;
    }
    for (byte, hex) in bytes.iter_mut().zip(input.as_bytes().as_chunks::<2>().0) {
        let hex = std::str::from_utf8(hex).ok()?;
        if !hex.bytes().all(|part| part.is_ascii_hexdigit()) {
            return None;
        }
        *byte = u8::from_str_radix(hex, 16).ok()?;
    }
    Some(bytes)
}

pub(super) const MAX_DER_BYTES: u64 = 16 * 1024;

pub(super) fn read_identity_file(path: &Path) -> Result<Vec<u8>> {
    ensure!(
        path.is_absolute(),
        "Link identity files require absolute paths"
    );
    ensure!(
        std::fs::metadata(path)?.is_file(),
        "Link identity must be a regular file"
    );
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_DER_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    ensure!(
        u64::try_from(bytes.len())? <= MAX_DER_BYTES,
        "Link identity exceeds the DER size limit"
    );
    Ok(bytes)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GossipConfig {
    #[serde(default = "default_listen")]
    listen: SocketAddr,
}

fn default_listen() -> SocketAddr {
    ([0, 0, 0, 0], 7946).into()
}
impl Default for GossipConfig {
    fn default() -> Self {
        Self {
            listen: default_listen(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Topology {
    #[default]
    MultiNode,
    SingleNode,
}

/// Resolved host-owned configuration. The membership engine never reads paths or DNS.
#[derive(Clone, Debug)]
pub struct Options {
    pub cluster_id: String,
    pub topology: Topology,
    pub listen: SocketAddr,
    pub advertise: SocketAddr,
    pub seeds: Vec<SocketAddr>,
    pub data_dir: PathBuf,
    pub ownership_peers: Vec<ProvisionedPeer>,
    pub enrolled_peers: Vec<EnrolledPeer>,
    pub region_tree: Option<RegionTree>,
    /// Opt in to staging two warm base legs for eligible regional receives.
    /// The configured worst-case wire rate is reserved on each directed hop.
    pub protected_base_stream_bps: Option<NonZeroU64>,
}

impl Options {
    pub(super) fn validate_topology(&self) -> Result<()> {
        ensure!(
            self.protected_base_stream_bps.is_none() || self.region_tree.is_some(),
            "protected base streams require a region tree"
        );
        if self.topology == Topology::SingleNode {
            ensure!(
                self.seeds.is_empty(),
                "cluster.topology = 'single_node' does not allow seeds"
            );
            ensure!(
                self.listen.ip().is_loopback() && self.listen == self.advertise,
                "cluster.topology = 'single_node' requires identical loopback listen and advertise endpoints"
            );
        }
        if !self.enrolled_peers.is_empty() {
            ensure!(
                self.ownership_peers.is_empty(),
                "cannot mix fixed and enrolled regional adjacencies"
            );
            let tree = self
                .region_tree
                .as_ref()
                .context("enrolled adjacencies require a region tree")?;
            ensure!(
                tree.has_discovery_keys(),
                "enrolled regional discovery requires a boot_key for every roster member"
            );
            ensure!(
                self.enrolled_peers.iter().all(|peer| {
                    tree.discovery_key(peer_member(peer.local))
                        == Some(peer.receipt_key.public_key())
                        && tree.discovery_key(peer_member(peer.remote))
                            == Some(peer.peer_receipt_key)
                }),
                "regional boot keys must match the enrolled node receipt keys"
            );
            #[cfg(not(feature = "sim"))]
            ensure!(
                self.enrolled_peers
                    .iter()
                    .all(|peer| peer.regional_control.is_some()),
                "enrolled adjacencies require pinned regional control"
            );
            return self.validate_peers(&self.enrolled_peers, |endpoint| *endpoint);
        }
        for peer in &self.ownership_peers {
            ensure!(
                peer.transport.expected_peer != peer.transport.credential.fingerprint(),
                "peer and local DTLS pins must differ"
            );
        }
        self.validate_peers(&self.ownership_peers, |transport| transport.endpoint)
    }

    fn validate_peers<T>(
        &self,
        peers: &[ProvisionedPeer<T>],
        endpoint: impl Fn(&T) -> SocketAddr,
    ) -> Result<()> {
        ensure!(
            peers.len() <= MAX_PROVISIONED_PEERS,
            "too many provisioned ownership peers"
        );
        let mut listeners = BTreeSet::new();
        let mut endpoints = BTreeSet::new();
        let mut nodes = BTreeSet::new();
        let first = peers.first();
        let regional = peers.iter().any(|peer| peer.regional_control.is_some());
        if let Some(tree) = &self.region_tree {
            let first =
                first.context("region tree requires configured node identity and adjacencies")?;
            ensure!(
                tree.region(peer_member(first.local)).is_some(),
                "local node is not in the configured region tree"
            );
            #[cfg(not(feature = "sim"))]
            ensure!(
                regional,
                "region tree requires regional control adjacencies"
            );
        }
        let mut local_region = None;
        let mut control_listeners = BTreeSet::new();
        let mut control_endpoints = BTreeSet::new();
        if regional {
            OwnershipTls::ipv6(self.listen, true).context("cluster.gossip.listen")?;
            OwnershipTls::ipv6(self.advertise, false).context("cluster.advertise_host")?;
            for &seed in &self.seeds {
                OwnershipTls::ipv6(seed, false).context("cluster.seeds")?;
            }
        }
        for peer in peers {
            let peer_endpoint = endpoint(&peer.transport);
            if let Some(tree) = &self.region_tree {
                ensure!(
                    peer.relay_from.is_none()
                        && tree
                            .adjacency(peer_member(peer.local), peer_member(peer.remote))
                            .is_some(),
                    "hierarchical adjacencies must follow the configured region tree"
                );
            }
            if regional {
                let control = peer
                    .regional_control
                    .as_ref()
                    .context("all regional adjacencies require regional control")?;
                ensure!(
                    valid_region_name(&control.region),
                    "invalid regional control region name"
                );
                if let Some(tree) = &self.region_tree {
                    control.scoped(tree, peer.local, peer.remote)?;
                } else {
                    ensure!(
                        control.role.adjacent(control.peer_role),
                        "invalid regional adjacency roles"
                    );
                }
                let scope = (control.region.as_str(), control.role);
                ensure!(
                    local_region.get_or_insert(scope) == &scope,
                    "all regional adjacencies must share a local region and role"
                );
                OwnershipTls::ipv6(peer.listen, false).context("cluster.adjacency.listen")?;
                OwnershipTls::ipv6(peer_endpoint, false)
                    .context("cluster.adjacency.peer_endpoint")?;
                OwnershipTls::ipv6(control.tls.listen, true)
                    .context("cluster.adjacency.regional_control.listen")?;
                OwnershipTls::ipv6(control.tls.endpoint, false)
                    .context("cluster.adjacency.regional_control.endpoint")?;
                ensure!(
                    control_listeners.insert(control.tls.listen)
                        && control_endpoints.insert(control.tls.endpoint),
                    "regional control adjacencies require distinct listeners and endpoints"
                );
                ensure!(
                    !control.tls.peer_name.is_empty() && control.tls.peer_name.len() <= 253,
                    "regional control requires a provisioned peer certificate name"
                );
            }
            if let Some(upstream) = peer.relay_from {
                ensure!(
                    upstream != peer.remote.0
                        && peers.iter().any(|candidate| {
                            candidate.remote.0 == upstream && candidate.relay_from.is_none()
                        }),
                    "WAN transit requires a distinct pinned upstream without an export policy"
                );
            }
            if let Some(first) = first {
                ensure!(
                    first.local == peer.local
                        && first.authority_epoch == peer.authority_epoch
                        && first.receipt_key.public_key() == peer.receipt_key.public_key(),
                    "ownership peers must share the local identity and authority epoch"
                );
            }
            if peers.len() > 1 {
                ensure!(
                    listeners.insert(peer.listen)
                        && endpoints.insert(peer_endpoint)
                        && nodes.insert(peer.remote.0),
                    "multiple ownership peers require distinct WAN listeners, endpoints and nodes"
                );
            }
            ensure!(
                self.topology == Topology::MultiNode,
                "provisioned peers require multi_node topology"
            );
            ensure!(
                peer.local.0 != peer.remote.0,
                "peer node must be different from the local node"
            );
            ensure!(
                peer.listen.port() != 0
                    && !peer.listen.ip().is_multicast()
                    && !peer.listen.ip().is_unspecified()
                    && !matches!(peer.listen.ip(), IpAddr::V4(ip) if ip.is_broadcast()),
                "Fabric WAN must listen on a fixed unicast address"
            );
            let remote = unique_endpoint(std::iter::once(peer_endpoint))
                .context("invalid ownership peer endpoint")?;
            ensure!(
                remote.is_ipv4() == peer.listen.is_ipv4(),
                "ownership Link endpoints must use the same address family"
            );
            ensure!(
                remote != peer.listen,
                "ownership peer endpoint must differ from the local listener"
            );
            ensure!(
                peer.authority_epoch != [0; 16],
                "ownership authority epoch must be nonzero"
            );
            ensure!(
                peer.receipt_key.public_key() != peer.peer_receipt_key,
                "peer and local receipt keys must differ"
            );
        }
        ensure!(
            listeners.is_disjoint(&endpoints),
            "ownership listeners cannot also be peer endpoints"
        );
        ensure!(
            control_listeners.is_disjoint(&control_endpoints),
            "control listeners cannot also be peer endpoints"
        );
        Ok(())
    }
}

fn peer_member((node, generation): (NodeId, NonZeroU64)) -> Member {
    Member { node, generation }
}

async fn resolve_host(host: &str, port: u16) -> Result<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return unique_endpoint(std::iter::once(SocketAddr::new(ip, port)));
    }
    ensure!(
        !host.contains(':') && !host.contains('/') && !host.contains('['),
        "advertise_host must be a host without a port or brackets"
    );
    unique_endpoint(pulsebeam_runtime::net::lookup_host((host, port)).await?)
}

fn unique_endpoint(endpoints: impl Iterator<Item = SocketAddr>) -> Result<SocketAddr> {
    let endpoints: BTreeSet<_> = endpoints.collect();
    ensure!(
        endpoints.len() == 1,
        "endpoint must resolve to exactly one address; configure an explicit IP for ambiguous DNS"
    );
    let addr = endpoints
        .into_iter()
        .next()
        .context("endpoint has no address")?;
    ensure!(
        addr.port() != 0 && !addr.ip().is_unspecified() && !addr.ip().is_multicast(),
        "endpoint must be a peer-reachable unicast address with a nonzero port"
    );
    match addr.ip() {
        IpAddr::V4(ip) => ensure!(!ip.is_broadcast(), "broadcast endpoints are unsupported"),
        IpAddr::V6(ip) => ensure!(
            !ip.is_unicast_link_local(),
            "link-local endpoints without a scope are unsupported"
        ),
    }
    Ok(addr)
}

#[cfg(all(test, feature = "cluster-tests"))]
mod tests {
    use super::*;

    #[cfg(not(feature = "sim"))]
    #[test]
    fn ownership_tls_has_no_media_or_routing_authority() {
        let text = r#"
            listen = "[::1]:9400"
            endpoint = "[::1]:9401"
            peer_name = "owner.example"
            certificate_pem = "/tls/owner.pem"
            private_key_pem = "/tls/owner-key.pem"
            peer_ca_pem = "/tls/ca.pem"
            peer_certificate_der = "/tls/peer.der"
        "#;
        let port: OwnershipTls = toml::from_str(text).unwrap();
        for field in [
            "role = 'edge'",
            "region = 'test'",
            "link_cost = 2",
            "peer_sha256 = 'ab'",
            "peer_endpoint = '[::1]:9001'",
        ] {
            assert!(toml::from_str::<OwnershipTls>(&format!("{text}{field}")).is_err());
        }
        OwnershipTls::validate_ports([&port].into_iter()).unwrap();
        let mut other = port.clone();
        other.listen.set_port(9402);
        other.endpoint.set_port(9403);
        let check =
            |second: &OwnershipTls| OwnershipTls::validate_ports([&port, second].into_iter());
        check(&other).unwrap();
        for (listen, endpoint) in [
            ("[::1]:9400", "[::1]:9403"),
            ("[::]:9400", "[::1]:9403"),
            ("[::1]:9402", "[::1]:9401"),
            ("[::1]:9401", "[::1]:9403"),
            ("[::1]:9402", "[::1]:9400"),
            ("[::1]:9402", "[::ffff:127.0.0.1]:9403"),
            ("[::1]:9402", "[::]:9403"),
        ] {
            let mut invalid = other.clone();
            invalid.listen = listen.parse().unwrap();
            invalid.endpoint = endpoint.parse().unwrap();
            assert!(check(&invalid).is_err());
        }
        other.peer_name = "bad name".into();
        assert!(check(&other).is_err());
    }

    #[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
    async fn omitted_cluster_is_standalone_and_does_not_touch_data_directory() {
        let dir = tempfile::tempdir().unwrap();
        let unused = dir.path().join("unused");
        assert!(
            ServerConfig::read(None)
                .unwrap()
                .resolve(Some(unused.clone()))
                .await
                .unwrap()
                .is_none()
        );
        let empty: ServerConfig = toml::from_str("").unwrap();
        assert!(empty.resolve(None).await.unwrap().is_none());
        assert!(!unused.exists());
    }

    #[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
    async fn single_node_requires_an_explicit_isolated_endpoint() {
        let base = "[cluster]\nid='test'\ntopology='single_node'\nadvertise_host='127.0.0.1'\n";
        let resolve = |suffix: &str| {
            toml::from_str::<ServerConfig>(&format!("{base}{suffix}"))
                .unwrap()
                .resolve(Some("state".into()))
        };
        let listen = "[cluster.gossip]\nlisten='127.0.0.1:7946'";
        assert_eq!(
            resolve(listen).await.unwrap().unwrap().topology,
            Topology::SingleNode
        );
        assert!(resolve("").await.is_err());
        assert!(
            resolve("[cluster.gossip]\nlisten='127.0.0.2:7946'")
                .await
                .is_err()
        );
        assert!(
            resolve(&format!("seeds=['127.0.0.2:7946']\n{listen}"))
                .await
                .is_err()
        );
    }

    #[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
    async fn regional_adjacencies_require_exact_pins_and_bounded_multi_node_configuration() {
        let local = NodeId::new();
        let remote = NodeId::new();
        let receipt_public = ApiSigningKey::from_seed([27; 32]).public_key();
        let config = |topology: &str, fingerprint: &str, count: usize| {
            let mut body = format!(
                "[cluster]\nid='test'\ntopology='{topology}'\nadvertise_host='::1'\n[cluster.gossip]\nlisten='[::1]:7946'\n"
            );
            let peer = format!(
                "[[cluster.adjacency]]\nlisten='[::1]:9000'\n\
                 local_node='{local}'\nlocal_generation=2\npeer_node='{remote}'\npeer_generation=2\n\
                 peer_endpoint='[::1]:9001'\npeer_sha256='{fingerprint}'\n\
                 certificate_der='unused'\nkey_pkcs8_der='unused'\n\
                 authority_epoch='0123456789abcdef0123456789abcdef'\n\
                 receipt_key_file='unused'\npeer_receipt_key='{receipt_public}'\n\
                 [cluster.adjacency.regional_control]\nregion='test'\nrole='edge'\npeer_role='router'\n\
                 listen='[::1]:9002'\nendpoint='[::1]:9003'\npeer_name='router.example'\n\
                 certificate_pem='unused'\nprivate_key_pem='unused'\npeer_ca_pem='unused'\npeer_certificate_der='unused'\n"
            );
            body.push_str(&peer.repeat(count));
            let config = toml::from_str::<ServerConfig>(&body).unwrap();
            assert_eq!(config.cluster.as_ref().unwrap().adjacency.len(), count);
            config.resolve(Some("state".into()))
        };
        let valid = "aB".repeat(32);
        assert_eq!(parse_hex::<32>(&valid).unwrap(), [0xab; 32]);
        assert!(parse_hex::<32>(&"+a".repeat(32)).is_none());
        let err = config("multi_node", "invalid", 2).await.unwrap_err();
        assert!(format!("{err:#}").contains("peer_sha256"));
        let err = config("single_node", &valid, 1).await.unwrap_err();
        assert!(format!("{err:#}").contains("requires multi_node"));
        let err = config(
            "multi_node",
            &valid,
            MAX_PROVISIONED_PEERS.saturating_add(1),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("too many provisioned adjacencies"));
        assert!(
            toml::from_str::<ServerConfig>(
                "[cluster]\nid='test'\nadvertise_host='::1'\n[cluster.ownership_peer]"
            )
            .is_err()
        );
    }

    #[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
    async fn regional_inter_node_addresses_reject_non_native_ipv6() {
        let dir = tempfile::tempdir().unwrap();
        let cert_path = dir.path().join("cert.der");
        let key_path = dir.path().join("key.der");
        let receipt_path = dir.path().join("receipt.key");
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = rcgen::CertificateParams::default()
            .self_signed(&key)
            .unwrap();
        std::fs::write(&cert_path, cert.der().as_ref()).unwrap();
        std::fs::write(&key_path, key.serialize_der()).unwrap();
        std::fs::write(
            &receipt_path,
            ApiSigningKey::from_seed([1; 32]).to_secret_string(),
        )
        .unwrap();
        let local = NodeId::new();
        let peer = NodeId::new();
        let peer_key = ApiSigningKey::from_seed([2; 32]).public_key();
        let pin = "ab".repeat(32);
        let valid = format!(
            "[cluster]\nid='regional'\nadvertise_host='fd00::1'\nseeds=['[fd00::2]:7946']\n\
             [cluster.gossip]\nlisten='[::]:7946'\n\
             [[cluster.adjacency]]\nlisten='[::1]:9000'\n\
             local_node='{local}'\nlocal_generation=1\npeer_node='{peer}'\npeer_generation=1\n\
             peer_endpoint='[::1]:9001'\npeer_sha256='{pin}'\n\
             certificate_der={cert_path:?}\nkey_pkcs8_der={key_path:?}\n\
             authority_epoch='0123456789abcdef0123456789abcdef'\n\
             receipt_key_file={receipt_path:?}\npeer_receipt_key='{peer_key}'\n\
             [cluster.adjacency.regional_control]\nregion='test'\nrole='edge'\npeer_role='router'\n\
             listen='[::]:9002'\nendpoint='[::1]:9003'\npeer_name='neighbor.test'\n\
             certificate_pem='server.pem'\nprivate_key_pem='server-key.pem'\npeer_ca_pem='peer-ca.pem'\npeer_certificate_der='peer.der'\n"
        );
        async fn resolve(text: &str) -> Result<Options> {
            Ok(toml::from_str::<ServerConfig>(text)
                .unwrap()
                .resolve(Some("state".into()))
                .await?
                .unwrap())
        }
        let options = resolve(&valid).await.unwrap();
        assert_eq!(options.advertise, "[fd00::1]:7946".parse().unwrap());
        assert_eq!(options.seeds, ["[fd00::2]:7946".parse().unwrap()]);
        assert_eq!(options.ownership_peers.len(), 1);
        #[cfg(not(feature = "sim"))]
        {
            let regional = options.ownership_peers[0]
                .regional_control
                .as_ref()
                .unwrap();
            assert_eq!(regional.link_cost, super::super::mesh::default_link_cost());
            assert_eq!(regional.tls.certificate_pem, Path::new("server.pem"));
            assert_eq!(regional.tls.private_key_pem, Path::new("server-key.pem"));
            assert_eq!(regional.tls.peer_ca_pem, Path::new("peer-ca.pem"));
            assert_eq!(regional.tls.peer_certificate_der, Path::new("peer.der"));
        }

        // V4-mapped addresses are SocketAddr::V6, so the family checks alone
        // cannot reject them. Each configured role must enforce the policy.
        for (field, good, mapped) in [
            (
                "cluster.gossip.listen",
                "[::]:7946",
                "[::ffff:127.0.0.1]:7946",
            ),
            ("cluster.advertise_host", "fd00::1", "::ffff:127.0.0.1"),
            ("cluster.seeds", "[fd00::2]:7946", "[::ffff:127.0.0.2]:7946"),
            (
                "cluster.adjacency.listen",
                "[::1]:9000",
                "[::ffff:127.0.0.1]:9000",
            ),
            (
                "cluster.adjacency.peer_endpoint",
                "[::1]:9001",
                "[::ffff:127.0.0.1]:9001",
            ),
            (
                "cluster.adjacency.regional_control.listen",
                "[::]:9002",
                "[::ffff:127.0.0.1]:9002",
            ),
            (
                "cluster.adjacency.regional_control.endpoint",
                "[::1]:9003",
                "[::ffff:127.0.0.1]:9003",
            ),
        ] {
            let error = resolve(&valid.replace(good, mapped)).await.unwrap_err();
            assert_eq!(error.to_string(), field);
            assert!(format!("{error:#}").contains("IPv6"));
        }
        let ipv4_gossip = valid
            .replace("[::]:7946", "0.0.0.0:7946")
            .replace("fd00::1", "127.0.0.1")
            .replace("[fd00::2]:7946", "127.0.0.2:7946");
        assert_eq!(
            resolve(&ipv4_gossip).await.unwrap_err().to_string(),
            "cluster.gossip.listen"
        );
        for (concrete, rejected) in [
            ("[::1]:9000", "[::]:9000"),
            ("[::1]:9001", "127.0.0.1:9001"),
            ("[::]:9002", "[fe80::1%1]:9002"),
            ("[::1]:9003", "[::]:9003"),
            ("[::1]:9003", "[ff02::1]:9003"),
            ("[::1]:9003", "[fe80::1]:9003"),
            ("[::1]:9003", "[::1]:0"),
        ] {
            let error = resolve(&valid.replace(concrete, rejected))
                .await
                .unwrap_err();
            assert!(
                format!("{error:#}").contains("IPv6"),
                "{rejected}: {error:#}"
            );
        }
    }

    #[pulsebeam_runtime::test(crate = "pulsebeam_runtime::__harness")]
    async fn defaults_explicit_advertise_and_required_data_directory() {
        let text = "[cluster]\nid = 'test'\nadvertise_host = '127.0.0.1'\n";
        assert!(
            toml::from_str::<ServerConfig>(text)
                .unwrap()
                .resolve(None)
                .await
                .is_err()
        );
        let config = toml::from_str::<ServerConfig>(text)
            .unwrap()
            .resolve(Some("state".into()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(config.topology, Topology::MultiNode);
        assert_eq!(config.listen, "0.0.0.0:7946".parse().unwrap());
        assert_eq!(config.advertise, "127.0.0.1:7946".parse().unwrap());
        assert!(config.seeds.is_empty());
        for bad in [
            "[cluster]\nid='test'",
            "[cluster]\nid='test'\nadvertise_host='127.0.0.1'\ngeneration=1",
        ] {
            assert!(toml::from_str::<ServerConfig>(bad).is_err());
        }
        for (id, host, port) in [
            ("", "127.0.0.1", 7946),
            ("test", "0.0.0.0", 7946),
            ("test", "239.1.1.1", 7946),
            ("test", "127.0.0.1:7946", 7946),
            ("test", "127.0.0.1", 0),
        ] {
            let text = format!(
                "[cluster]\nid='{id}'\nadvertise_host='{host}'\n[cluster.gossip]\nlisten='0.0.0.0:{port}'"
            );
            assert!(
                toml::from_str::<ServerConfig>(&text)
                    .unwrap()
                    .resolve(Some("state".into()))
                    .await
                    .is_err()
            );
        }
        assert!(
            unique_endpoint(
                [
                    "127.0.0.1:7946".parse().unwrap(),
                    "127.0.0.2:7946".parse().unwrap()
                ]
                .into_iter()
            )
            .is_err()
        );
    }
}
