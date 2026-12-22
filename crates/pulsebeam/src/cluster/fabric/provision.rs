//! A single transit trust domain. Adjacencies are undirected provisioning
//! records, so both halves use the same path limits and liveness timers.

use super::{
    Budget,
    routing::{Routing, SessionLimits},
    session::{self, Neighbor, Policy},
    topology::{Attachment, Region, Roster},
};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use pulsebeam_core::identity::NodeId;
use pulsebeam_transport::dtls_srtp::wan::fabric::Egress;
use rustls::{
    pki_types::{CertificateDer, ServerName},
    server::ParsedCertificate,
};
use serde::{Deserialize, Deserializer, de::Error as _};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr},
    num::{NonZeroU16, NonZeroU32, NonZeroU64, NonZeroUsize},
    time::Duration,
};

mod credentials;
mod host;
pub use credentials::{Credentials, Loaded};
pub use host::{
    Endpoint, Event, Host, Ingress, InterestLease, LocalSubscription, MAX_AGE, MemberConfig,
    Operator, OriginAuthority, PathStatus, PreparedInterest, PreparedMember, Refusal, Registrar,
    Registration, Withdrawal, Worker,
};
#[cfg(test)]
pub(crate) mod tests;

/// TOML integers are signed. Use decimal strings to preserve the high bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(try_from = "String")]
pub struct Id(pub NonZeroU64);
impl TryFrom<String> for Id {
    type Error = anyhow::Error;
    fn try_from(s: String) -> Result<Self> {
        ensure!(
            s.bytes().all(|c| c.is_ascii_digit()),
            "invalid Fabric router ID"
        );
        Ok(Self(s.parse()?))
    }
}
fn leaf<'de, D: Deserializer<'de>>(input: D) -> Result<CertificateDer<'static>, D::Error> {
    let value = String::deserialize(input)?;
    URL_SAFE_NO_PAD
        .decode(value)
        .map(CertificateDer::from)
        .map_err(D::Error::custom)
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Router {
    pub id: Id,
    pub member: NodeId,
    /// Attach this member's application endpoints here, not to every
    /// regional forwarding table hosted by the same gateway.
    pub edge: bool,
    pub region: NonZeroU64,
    pub name: String,
    #[serde(deserialize_with = "leaf")]
    pub certificate_der: CertificateDer<'static>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct End {
    pub router: Id,
    pub tcp: SocketAddr,
    pub udp_port: NonZeroU16,
    #[serde(default)]
    pub cost: u16,
    pub qualified_payload: u16,
    /// Same ID for all directions sharing a physical egress on this member.
    pub egress: NonZeroU64,
    pub qualified_bps: NonZeroU64,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    pub ends: [End; 2],
    pub session_bps: NonZeroU64,
    pub feedback_ms: NonZeroU32,
    pub feedback_age_ms: NonZeroU32,
    pub reorder_ms: Option<NonZeroU32>,
    pub setup_ms: NonZeroU32,
    #[serde(default = "default_idle")]
    pub idle_ms: NonZeroU32,
    #[serde(default = "default_silence")]
    pub silence_ms: NonZeroU32,
    pub active_ssrcs: NonZeroUsize,
    pub epoch_ssrcs: NonZeroUsize,
}
impl Link {
    fn reporting(self) -> Result<pulsebeam_transport::dtls_srtp::wan::fabric::Reporting> {
        let reporting = pulsebeam_transport::dtls_srtp::wan::fabric::Reporting::new(
            self.session_bps,
            self.feedback_ms.get(),
            self.feedback_age_ms.get(),
        )
        .context("invalid Fabric feedback interval or age")?;
        match self.reorder_ms {
            Some(ms) => reporting
                .with_reorder(Duration::from_millis(ms.get().into()))
                .context("Fabric reordering interval must be shorter than feedback retention"),
            None => Ok(reporting),
        }
    }
}
fn default_idle() -> NonZeroU32 {
    NonZeroU32::new(1000).unwrap_or(NonZeroU32::MIN)
}
fn default_silence() -> NonZeroU32 {
    NonZeroU32::new(5000).unwrap_or(NonZeroU32::MIN)
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub ceiling: u16,
    pub namespaces: Vec<String>,
    pub routers: Vec<Router>,
    pub links: Vec<Link>,
    pub gateways: Vec<[Id; 2]>,
    /// Worst shared bottleneck load including feedback and repair.
    pub normal_bps: NonZeroU64,
    pub failover_bps: NonZeroU64,
    pub interests: NonZeroUsize,
    pub declarations: NonZeroUsize,
    pub repair: bool,
}

#[derive(Clone)]
pub(super) struct Transit(BTreeSet<String>);
impl Transit {
    pub(super) fn new(names: Vec<String>) -> Result<Self> {
        ensure!(!names.is_empty(), "empty Fabric transit domain");
        let mut allowed = BTreeSet::new();
        for name in names {
            ensure!(
                super::valid_namespace(&name) && allowed.insert(name),
                "invalid or duplicate transit namespace"
            );
        }
        Ok(Self(allowed))
    }
    pub(super) fn namespaces(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }
    pub(super) fn permits(&self, namespace: &str) -> bool {
        self.0.contains(namespace)
    }
}

#[derive(Default)]
struct Regional {
    members: Vec<u64>,
    edges: Vec<(u64, u64)>,
    pairs: Vec<Attachment>,
}
impl Regional {
    fn roster(&self) -> Result<Roster> {
        Roster::new(&self.members, &self.edges, &self.pairs)
            .map_err(|e| anyhow::anyhow!("invalid Fabric roster: {e:?}"))
    }
}

pub struct Plan {
    ordered_limit: NonZeroU16,
    routers: BTreeMap<Id, Router>,
    edges: BTreeMap<NodeId, Id>,
    regions: BTreeMap<NonZeroU64, Regional>,
    links: BTreeMap<(Id, Id), Link>,
    budget: Budget,
    transit: Transit,
    interests: NonZeroUsize,
    declarations: NonZeroUsize,
    repair: bool,
}

fn valid_endpoint(addr: SocketAddr) -> bool {
    !matches!(addr,SocketAddr::V6(v6) if v6.scope_id()!=0 || v6.flowinfo()!=0)
        && addr.port() != 0
        && !addr.ip().is_unspecified()
        && !addr.ip().is_multicast()
        && match addr.ip() {
            IpAddr::V4(ip) => !ip.is_broadcast(),
            IpAddr::V6(ip) => ip.to_ipv4_mapped().is_none() && !ip.is_unicast_link_local(),
        }
}

impl Router {
    fn neighbor(
        &self,
        peer: &Self,
        policy: Policy,
        identity: session::Identity,
    ) -> Result<Neighbor> {
        ensure!(
            policy.local.id == self.id.0
                && policy.peer.id == peer.id.0
                && identity.chain.first() == Some(&self.certificate_der)
                && identity.peer_leaf == peer.certificate_der,
            "certificate does not match Fabric roster"
        );
        Neighbor::new(policy, identity, ServerName::try_from(peer.name.clone())?)
    }

    fn verify_leaf(&self) -> Result<()> {
        let name =
            ServerName::try_from(self.name.as_str()).context("invalid router certificate name")?;
        let leaf =
            ParsedCertificate::try_from(&self.certificate_der).context("invalid router leaf")?;
        rustls::client::verify_server_name(&leaf, &name)
            .context("router name does not match certificate")?;
        Ok(())
    }
}

impl Manifest {
    pub fn validate(self) -> Result<Plan> {
        let budget =
            Budget::new(self.ceiling).map_err(|_| anyhow::anyhow!("invalid Fabric ceiling"))?;
        let transit = Transit::new(self.namespaces)?;
        ensure!(!self.routers.is_empty(), "empty Fabric");
        let mut routers = BTreeMap::new();
        let mut regions = BTreeMap::<_, Regional>::new();
        let mut edges = BTreeMap::new();
        let mut slots = BTreeSet::new();
        let mut certificates = BTreeSet::new();
        for router in self.routers {
            router.verify_leaf()?;
            ensure!(
                !router.edge || edges.insert(router.member, router.id).is_none(),
                "duplicate Fabric application edge for one member"
            );
            ensure!(
                certificates.insert(router.certificate_der.as_ref().to_vec())
                    && slots.insert((router.region, router.member)),
                "duplicate Fabric certificate or regional member"
            );
            regions
                .entry(router.region)
                .or_default()
                .members
                .push(router.id.0.get());
            ensure!(
                routers.insert(router.id, router).is_none(),
                "duplicate Fabric router ID"
            );
        }
        let mut links = BTreeMap::new();
        let mut capacities = BTreeMap::new();
        let mut tcp = BTreeSet::new();
        let mut udp = BTreeSet::new();
        let required = self.normal_bps.max(self.failover_bps);
        for link in self.links {
            ensure!(
                link.reporting()?.supports_duplex(
                    link.active_ssrcs.get(),
                    link.epoch_ssrcs.get(),
                    usize::from(self.ceiling)
                ),
                "insufficient Fabric reporter bandwidth or feedback retention"
            );
            let [a, b] = link.ends;
            let left = routers.get(&a.router).context("unconfigured router")?;
            let right = routers.get(&b.router).context("unconfigured router")?;
            ensure!(
                left.region == right.region && left.id != right.id,
                "Fabric session must join distinct routers of one region"
            );
            ensure!(
                a.tcp.is_ipv4() == b.tcp.is_ipv4() && link.idle_ms < link.silence_ms,
                "incompatible address family or liveness limits"
            );
            ensure!(
                link.active_ssrcs <= link.epoch_ssrcs
                    && link.epoch_ssrcs.get() <= 0x7fff_fffe
                    && (!self.repair || link.active_ssrcs.get() >= 2),
                "invalid Fabric SSRC limits"
            );
            ensure!(
                link.session_bps >= required,
                "insufficient normal or failover bandwidth"
            );
            for (member, end) in [(left.member, a), (right.member, b)] {
                let (capacity, remaining) = capacities
                    .entry((member, end.egress))
                    .or_insert_with(|| (end.qualified_bps, end.qualified_bps.get()));
                ensure!(
                    *capacity == end.qualified_bps,
                    "conflicting Fabric egress capacity"
                );
                *remaining = remaining
                    .checked_sub(link.session_bps.get())
                    .context("oversubscribed Fabric egress")?;
                ensure!(
                    valid_endpoint(end.tcp)
                        && tcp.insert(end.tcp)
                        && udp.insert((end.tcp.ip(), end.udp_port)),
                    "invalid or duplicate Fabric endpoint"
                );
                ensure!(
                    end.qualified_payload >= self.ceiling && end.qualified_bps >= link.session_bps,
                    "unqualified Fabric direction"
                );
            }
            regions
                .get_mut(&left.region)
                .context("missing region")?
                .edges
                .push((left.id.0.get(), right.id.0.get()));
            for (a, b) in [(a, b), (b, a)] {
                ensure!(
                    links
                        .insert(
                            (a.router, b.router),
                            Link {
                                ends: [a, b],
                                ..link
                            }
                        )
                        .is_none(),
                    "duplicate Fabric adjacency"
                );
            }
        }
        let mut boundaries = BTreeSet::new();
        for [a, b] in self.gateways {
            let left = routers.get(&a).context("unknown gateway")?;
            let right = routers.get(&b).context("unknown gateway")?;
            ensure!(
                left.region != right.region && left.member == right.member,
                "gateway halves must be co-located in distinct regions"
            );
            boundaries.insert((left.region.min(right.region), left.region.max(right.region)));
            for (local, remote) in [(left, right), (right, left)] {
                regions
                    .get_mut(&local.region)
                    .context("missing gateway region")?
                    .pairs
                    .push(Attachment {
                        local: local.id.0.get(),
                        remote: remote.id.0.get(),
                        boundary: remote.region,
                    });
            }
        }
        ensure!(
            boundaries.len().checked_add(1) == Some(regions.len()),
            "Fabric regions must form a tree"
        );
        let mut visited = BTreeSet::new();
        let mut pending = vec![*regions.keys().next().context("empty Fabric")?];
        while let Some(region) = pending.pop() {
            if visited.insert(region) {
                let spec = regions.get(&region).context("unknown region")?;
                spec.roster()?;
                pending.extend(spec.pairs.iter().map(|p| p.boundary));
            }
        }
        ensure!(
            visited.len() == regions.len(),
            "disconnected Fabric regions"
        );
        // Activation must enqueue the regional Links database and all
        // projected interests and declarations before the writer can run.
        // A new peer cannot receive Demand until it has sent a Declare.
        let members = regions
            .values()
            .map(|region| region.members.len())
            .max()
            .context("empty Fabric")?;
        let replay = members
            .saturating_add(self.interests.get())
            .saturating_add(self.declarations.get());
        let ordered_limit = NonZeroU16::try_from(
            u16::try_from(replay).context("Fabric replay exceeds ordered queue")?,
        )?;
        Ok(Plan {
            ordered_limit,
            routers,
            edges,
            regions,
            links,
            budget,
            transit,
            interests: self.interests,
            declarations: self.declarations,
            repair: self.repair,
        })
    }
}

pub struct Adjacency {
    pub(super) local: SocketAddr,
    pub(super) neighbor: Neighbor,
    limits: SessionLimits,
}

impl Adjacency {
    pub(super) async fn maintain(
        &self,
        mut serve: impl AsyncFnMut(session::Session, SessionLimits) -> Result<()>,
    ) -> Result<()> {
        self.neighbor
            .maintain(self.local, async |session| {
                serve(session, self.limits.clone()).await
            })
            .await
    }
}

impl Plan {
    pub(super) fn start(
        &self,
        local: Id,
        member: NodeId,
        incarnation: NonZeroU64,
    ) -> Result<Routing> {
        let router = self.routers.get(&local).context("unconfigured router")?;
        ensure!(member == router.member, "wrong Fabric member");
        let roster = self
            .regions
            .get(&router.region)
            .context("unconfigured region")?
            .roster()?;
        let region = Region::new(roster, local.0.get(), incarnation)
            .map_err(|e| anyhow::anyhow!("invalid regional startup: {e:?}"))?;
        Ok(Routing::new(
            region,
            self.interests,
            self.declarations,
            self.budget,
            self.repair,
            self.transit.clone(),
        ))
    }
    fn adjacency(
        &self,
        local: Id,
        remote: Id,
        identity: session::Identity,
    ) -> Result<PreparedLink> {
        let link = self
            .links
            .get(&(local, remote))
            .context("unprovisioned adjacency")?;
        let [a, b] = link.ends;
        let peer = self.routers.get(&remote).context("unconfigured peer")?;
        let own = self.routers.get(&local).context("unconfigured router")?;
        let half = |end: End| session::Router {
            id: end.router.0,
            udp_port: end.udp_port,
        };
        let duration = |ms: NonZeroU32| Duration::from_millis(ms.get().into());
        let policy = Policy {
            local: half(a),
            peer: half(b),
            remote: b.tcp,
            ceiling: self.budget,
            setup: duration(link.setup_ms),
            idle: duration(link.idle_ms),
            silence: duration(link.silence_ms),
        };
        Ok(PreparedLink {
            link: *link,
            neighbor: own.neighbor(peer, policy, identity)?,
        })
    }
}

/// Only immutable configuration and authenticated TLS inputs cross into
/// the reactor. The physical egress timeline belongs to one running member.
pub(super) struct PreparedLink {
    link: Link,
    neighbor: Neighbor,
}

impl PreparedLink {
    pub(super) fn activate(self, paths: &mut BTreeMap<NonZeroU64, Egress>) -> Result<Adjacency> {
        let link = self.link;
        let a = link.ends[0];
        let budget = self.neighbor.policy().ceiling;
        Ok(Adjacency {
            local: a.tcp,
            neighbor: self.neighbor,
            limits: SessionLimits {
                egress: paths
                    .entry(a.egress)
                    .or_insert_with(|| Egress::new(a.qualified_bps, budget))
                    .clone(),
                cost: a.cost,
                active_ssrcs: link.active_ssrcs.get(),
                epoch_ssrcs: link.epoch_ssrcs.get(),
                reporting: link.reporting()?,
            },
        })
    }
}
