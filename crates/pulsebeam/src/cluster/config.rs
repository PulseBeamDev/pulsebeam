use std::collections::BTreeSet;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use pulsebeam_core::auth::{ApiPublicKey, ApiSigningKey};
use pulsebeam_membership::NodeId;
use serde::Deserialize;

use super::MembershipOptions;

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

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub cluster: Option<ClusterConfig>,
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
        let options = Options {
            membership: MembershipOptions {
                cluster_id: cluster.id,
                listen,
                advertise,
                seeds: seeds.into_iter().collect(),
                data_dir,
            },
            topology: cluster.topology,
            deployment: cluster.deployment,
        };
        options.validate()?;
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
    deployment: Option<Deployment>,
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
#[derive(Clone)]
pub struct Options {
    pub membership: MembershipOptions,
    pub topology: Topology,
    pub deployment: Option<Deployment>,
}

impl Options {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.topology == Topology::SingleNode {
            let membership = &self.membership;
            ensure!(
                self.deployment.is_none() && membership.seeds.is_empty(),
                "single_node cannot have a deployment or seeds"
            );
            ensure!(
                membership.listen.ip().is_loopback() && membership.listen == membership.advertise,
                "single_node requires identical loopback listen and advertise endpoints"
            );
        }
        Ok(())
    }

    pub async fn enroll_regional_boots(self) -> Result<()> {
        self.validate()?;
        let prepared = self
            .deployment
            .context("missing [cluster.deployment] for ownership enrollment")?
            .prepare()
            .await?;
        prepared.enroll(self.membership.data_dir).await
    }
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

    #[test]
    fn legacy_media_and_boot_configuration_is_not_accepted() {
        for field in [
            "adjacency = []",
            "region_tree = {}",
            "protected_base_stream_bps = 2000000",
            "boot_admission = true",
            "[[cluster.adjacency]]\npeer_sha256='aa'",
        ] {
            let document = format!("[cluster]\nid='test'\nadvertise_host='::1'\n{field}");
            assert!(
                toml::from_str::<ServerConfig>(&document).is_err(),
                "{field}"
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
        let config = config.membership;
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
