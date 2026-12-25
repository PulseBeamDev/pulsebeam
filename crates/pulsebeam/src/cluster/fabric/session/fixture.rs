//! The same roster, leaf issuance and file-based credentials on loopback and simulated hosts.
use super::{Context, NonZeroU16, NonZeroU64, Result, SocketAddr};
#[cfg(not(feature = "sim"))]
use super::{Identity, RootCertStore};
use crate::cluster::fabric::provision::{
    Credentials, End, Id, Link, Manifest, Router as Provisioned,
};
use pulsebeam_core::identity::NodeId;
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
#[cfg(not(feature = "sim"))]
use rustls::pki_types::PrivatePkcs8KeyDer;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::Path;

#[cfg(not(feature = "sim"))]
pub(super) fn identities(wrong_client: bool, wrong_server: bool) -> Result<(Identity, Identity)> {
    issue_identities(wrong_client, wrong_server, None)
}

#[cfg(not(feature = "sim"))]
pub(super) fn issue_identities(
    wrong_client: bool,
    wrong_server: bool,
    client_expiry: Option<std::time::SystemTime>,
) -> Result<(Identity, Identity)> {
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate()?;
    let mut roots = RootCertStore::empty();
    let root = ca.self_signed(&key)?;
    roots.add(root.der().clone())?;
    let issuer = Issuer::from_params(&ca, key);
    let issue = |usage| -> Result<_> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec!["neighbor.test".into()])?;
        if matches!(usage, ExtendedKeyUsagePurpose::ClientAuth)
            && let Some(expiry) = client_expiry
        {
            params.not_after = expiry.into();
        }
        params.extended_key_usages.push(usage);
        let cert = params.signed_by(&key, &issuer)?;
        Ok((
            cert.der().clone(),
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        ))
    };
    let (a, ak) = issue(ExtendedKeyUsagePurpose::ClientAuth)?;
    let (b, bk) = issue(ExtendedKeyUsagePurpose::ServerAuth)?;
    let dial = Identity {
        chain: vec![a.clone()],
        key: ak,
        roots: roots.clone(),
        peer_leaf: if wrong_server {
            issue(ExtendedKeyUsagePurpose::ServerAuth)?.0
        } else {
            b.clone()
        },
    };
    let listen = Identity {
        chain: vec![b],
        key: bk,
        roots,
        peer_leaf: if wrong_client {
            issue(ExtendedKeyUsagePurpose::ClientAuth)?.0
        } else {
            a
        },
    };
    Ok((dial, listen))
}

pub(super) fn link(
    [low, high]: [Id; 2],
    [a, b]: [SocketAddr; 2],
    [left, right]: [u16; 2],
) -> Result<Link> {
    let rate = NonZeroU64::new(100_000_000).context("nonzero fixture value")?;
    let end = |router, tcp, udp: u16| -> Result<End> {
        Ok(End {
            router,
            tcp,
            udp_port: NonZeroU16::new(udp).context("nonzero fixture value")?,
            cost: 1,
            qualified_payload: 1232,
            egress: NonZeroU64::new(u64::from(udp)).context("egress")?,
            qualified_bps: rate,
        })
    };
    Ok(Link {
        ends: [end(low, a, left)?, end(high, b, right)?],
        session_bps: rate,
        reorder_ms: None,
        feedback_ms: NonZeroU32::new(40).context("nonzero fixture value")?,
        feedback_age_ms: NonZeroU32::new(1000).context("nonzero fixture value")?,
        setup_ms: NonZeroU32::new(3000).context("nonzero fixture value")?,
        idle_ms: NonZeroU32::new(1000).context("nonzero fixture value")?,
        silence_ms: NonZeroU32::new(5000).context("nonzero fixture value")?,
        active_ssrcs: NonZeroUsize::new(2).context("nonzero fixture value")?,
        epoch_ssrcs: NonZeroUsize::new(4).context("nonzero fixture value")?,
    })
}

fn region(
    members: &[(Id, NodeId, &Path)],
    links: Vec<Link>,
    restart: bool,
) -> Result<(Manifest, Vec<Credentials>)> {
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate()?;
    let root = ca.self_signed(&key)?.pem();
    let issuer = Issuer::from_params(&ca, key);
    let rate = links.first().context("missing fixture link")?.session_bps;
    let mut routers = Vec::new();
    let mut files = Vec::new();
    let mut leaves = Vec::new();
    for &(id, member, dir) in members {
        let name = "neighbor.test".to_owned();
        let mut params = CertificateParams::new(vec![name.clone()])?;
        // A branch can accept one session and dial another.
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let key = KeyPair::generate()?;
        let cert = params.signed_by(&key, &issuer)?;
        routers.push(Provisioned {
            id,
            member,
            edge: true,
            region: NonZeroU64::MIN,
            name,
            certificate_der: cert.der().clone(),
        });
        files.push(Credentials {
            router: id,
            certificate_pem: dir.join("chain.pem"),
            private_key_pem: dir.join("key.pem"),
            peer_ca_pem: dir.join("roots.pem"),
        });
        leaves.push((cert, key));
    }
    let manifest = Manifest {
        ceiling: 1232,
        namespaces: vec!["a".into()],
        routers,
        links,
        gateways: vec![],
        normal_bps: rate,
        failover_bps: rate,
        interests: NonZeroUsize::new(3).context("nonzero fixture value")?,
        declarations: NonZeroUsize::MIN,
        repair: true,
    };
    if restart {
        let plan = manifest.clone().validate()?;
        for ((_, member, _), input) in members.iter().zip(&files) {
            assert!(plan.prepare(*member, std::slice::from_ref(input)).is_err());
        }
    }
    for (input, (cert, key)) in files.iter().zip(leaves) {
        std::fs::write(&input.certificate_pem, cert.pem())?;
        std::fs::write(&input.private_key_pem, key.serialize_pem())?;
        std::fs::write(&input.peer_ca_pem, &root)?;
    }
    Ok((manifest, files))
}

#[cfg(not(feature = "sim"))]
pub(super) fn manifest(
    link: Link,
    dirs: [&Path; 2],
    members: [NodeId; 2],
    restart: bool,
) -> Result<(Manifest, [Credentials; 2])> {
    let entries = [
        (link.ends[0].router, members[0], dirs[0]),
        (link.ends[1].router, members[1], dirs[1]),
    ];
    let (roster, files) = region(&entries, vec![link], restart)?;
    Ok((roster, files.try_into().ok().context("pair credentials")?))
}

#[cfg(all(test, not(feature = "sim")))]
use pulsebeam_runtime::net::tcp::{self, TcpListener};

#[cfg(all(test, not(feature = "sim")))]
pub(super) async fn reserve_link(
    low: Id,
    high: Id,
) -> Result<(Link, [TcpListener; 2], [std::net::UdpSocket; 2])> {
    use std::net::UdpSocket;
    let listener = tcp::bind("[::1]:0".parse()?).await?;
    let left = UdpSocket::bind("[::1]:0")?;
    let right = UdpSocket::bind("[::1]:0")?;

    let local = tcp::bind("[::1]:0".parse()?).await?;
    let link = link(
        [low, high],
        [local.local_addr()?, listener.local_addr()?],
        [left.local_addr()?.port(), right.local_addr()?.port()],
    )?;
    Ok((link, [local, listener], [left, right]))
}

#[cfg(all(test, not(any(feature = "sim", feature = "cluster-tests"))))]
pub(crate) async fn loopback_pair(
    dirs: [&std::path::Path; 2],
    namespace: String,
    interests: NonZeroUsize,
    gateway_origin: bool,
) -> Result<[crate::cluster::fabric::provision::Host; 2]> {
    let [(a, first), (b, second)] =
        loopback_config(dirs, namespace, interests, gateway_origin).await?;
    Ok([a.start(first).await?, b.start(second).await?])
}

#[cfg(all(test, not(any(feature = "sim", feature = "cluster-tests"))))]
pub(crate) async fn loopback_config(
    dirs: [&Path; 2],
    namespace: String,
    interests: NonZeroUsize,
    gateway_origin: bool,
) -> Result<[Configured; 2]> {
    let (path, _listeners, _sockets) = reserve_link(
        Id(NonZeroU64::MIN),
        Id(NonZeroU64::new(2).context("second router")?),
    )
    .await?;
    let [(mut a, first), (mut b, second)] = configured(
        dirs,
        vec![path],
        vec![(0, NonZeroU64::MIN), (1, NonZeroU64::MIN)],
    )?;
    a.roster.namespaces = vec![namespace];
    if gateway_origin {
        let name = "application.test".to_owned();
        let cert = rcgen::generate_simple_self_signed(vec![name.clone()])?;
        let edge = Id(NonZeroU64::MAX);
        let backbone = a.roster.routers.first_mut().context("missing origin")?;
        backbone.edge = false;
        a.roster.gateways.push([backbone.id, edge]);
        a.roster.routers.push(Provisioned {
            id: edge,
            member: first.node_id(),
            edge: true,
            region: edge.0,
            name,
            certificate_der: cert.cert.der().clone(),
        });
    }
    a.roster.interests = interests;
    b.roster = a.roster.clone();
    Ok([(a, first), (b, second)])
}

#[cfg(any(feature = "sim", not(feature = "cluster-tests")))]
type Configured = (
    crate::cluster::fabric::provision::MemberConfig,
    crate::cluster::MemberBoot,
);

#[cfg(any(feature = "sim", not(feature = "cluster-tests")))]
fn fixture_id(index: usize) -> Result<Id> {
    Ok(Id(NonZeroU64::try_from(u64::try_from(
        index.checked_add(1).context("fixture router ID")?,
    )?)?))
}

#[cfg(feature = "sim")]
pub fn simulated_region<const N: usize>(
    dirs: [&Path; N],
    ips: [std::net::IpAddr; N],
    edges: &[(usize, usize)],
) -> Result<[Configured; N]> {
    simulated_regions(dirs, ips, edges, &[])
}

/// Each link belongs to one region. A member incident to links from two
/// regions hosts distinct routers, with one boot and two TLS identities.
#[cfg(feature = "sim")]
pub fn simulated_regions<const N: usize>(
    dirs: [&Path; N],
    ips: [std::net::IpAddr; N],
    edges: &[(usize, usize)],
    regions: &[NonZeroU64],
) -> Result<[Configured; N]> {
    anyhow::ensure!(
        regions.is_empty() || regions.len() == edges.len(),
        "region per link"
    );
    let mut slots = (0..N).map(|i| (i, None)).collect::<Vec<_>>();
    let mut links = Vec::new();
    let mut ports = (7443..u16::MAX).step_by(2);
    for &(a, b) in edges {
        let port = ports.next().context("fixture TCP port")?;
        let endpoint = |index: usize| -> Result<_> {
            Ok(SocketAddr::new(
                *ips.get(index).context("fixture node")?,
                port,
            ))
        };
        anyhow::ensure!(a < N && b < N, "fixture member");
        let area = regions.get(links.len()).copied().unwrap_or(NonZeroU64::MIN);
        let mut slot = |index: usize| {
            if let Some(router) = slots
                .iter()
                .position(|&(owner, region)| owner == index && region.is_none_or(|r| r == area))
            {
                slots.get_mut(router).context("logical router")?.1 = Some(area);
                fixture_id(router)
            } else {
                let router = slots.len();
                slots.push((index, Some(area)));
                fixture_id(router)
            }
        };
        links.push(link(
            [slot(a)?, slot(b)?],
            [endpoint(a)?, endpoint(b)?],
            [port.checked_add(1).context("UDP port")?; 2],
        )?);
    }
    configured(
        dirs,
        links,
        slots
            .into_iter()
            .map(|(i, area)| (i, area.unwrap_or(NonZeroU64::MIN)))
            .collect(),
    )
}

#[cfg(any(feature = "sim", not(feature = "cluster-tests")))]
fn configured<const N: usize>(
    dirs: [&Path; N],
    links: Vec<Link>,
    slots: Vec<(usize, NonZeroU64)>,
) -> Result<[Configured; N]> {
    use crate::cluster::{MemberBoot, fabric::provision::MemberConfig, identity::Identity as Boot};
    let mut boots = Vec::new();
    for dir in dirs {
        boots.push(MemberBoot(Boot::allocate(dir)?));
    }
    let paths = slots
        .iter()
        .enumerate()
        .map(|(router, &(index, _))| {
            let dir = dirs.get(index).context("fixture member")?;
            if index == router {
                return Ok(dir.to_path_buf());
            }
            let path = dir.join(format!("router-{router}"));
            std::fs::create_dir_all(&path)?;
            Ok(path)
        })
        .collect::<Result<Vec<_>>>()?;
    let members = slots
        .iter()
        .zip(&paths)
        .enumerate()
        .map(|(router, (&(index, _), path))| {
            Ok((
                fixture_id(router)?,
                boots.get(index).context("fixture member")?.node_id(),
                path.as_path(),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let (mut roster, files) = region(&members, links, false)?;
    roster.declarations = NonZeroUsize::new(2).context("duplex publications")?;
    let mut credentials = std::array::from_fn::<_, N, _>(|_| Vec::new());
    for ((router, (index, area)), input) in roster.routers.iter_mut().zip(slots).zip(files) {
        router.region = area;
        router.edge = router.id == fixture_id(index)?;
        if !router.edge {
            roster.gateways.push([fixture_id(index)?, router.id]);
        }
        credentials
            .get_mut(index)
            .context("fixture member")?
            .push(input);
    }
    boots
        .into_iter()
        .zip(credentials)
        .map(|(boot, credentials)| {
            (
                MemberConfig {
                    roster: roster.clone(),
                    credentials,
                },
                boot,
            )
        })
        .collect::<Vec<_>>()
        .try_into()
        .ok()
        .context("member credentials")
}
